import * as cp from 'child_process';
import * as path from 'path';
import * as readline from 'readline';
import {
	Disposable,
	LogOutputChannel,
	Uri,
	ViewColumn,
	WebviewPanel,
	window as Window,
} from 'vscode';

import { InlineValueOverlayManager } from './inline_decorations';
import { SignalInlineValue } from './inline_values';
import { buildWaveWebviewHtml } from './wave_webview_html';

interface RpcPending {
	resolve: (val: Record<string, unknown>) => void;
	reject: (err: Error) => void;
}

/**
 * Interactive live simulation controller spawning `neo sim <file.neo> --interactive`
 * and pairing a split Webview (typed input controls + growing `.neowave` timeline + time-travel)
 * with live inline value decorations in the `.neo` editor.
 */
export class LiveSimSession implements Disposable {
	private readonly panel: WebviewPanel;
	private proc: cp.ChildProcessWithoutNullStreams | undefined;
	private readonly pending: RpcPending[] = [];
	private readonly disposables: Disposable[] = [];
	private topName = 'sim';
	private disposed = false;

	constructor(
		private readonly neoBinary: string,
		private readonly targetFile: Uri,
		private readonly overlays: InlineValueOverlayManager,
		private readonly log: LogOutputChannel,
	) {
		const base = path.basename(targetFile.fsPath);
		this.panel = Window.createWebviewPanel(
			'neoTooling.liveSim',
			`Neo Sim: ${base}`,
			ViewColumn.Beside,
			{ enableScripts: true, retainContextWhenHidden: true },
		);
		this.panel.webview.html = buildWaveWebviewHtml('live', base);

		this.disposables.push(
			this.panel.webview.onDidReceiveMessage((msg: Record<string, unknown>) => {
				void this.handleWebviewMessage(msg);
			}),
			this.panel.onDidDispose(() => {
				this.dispose();
			}),
		);
	}

	private startProcess(): void {
		if (this.proc) {
			return;
		}
		const cwd = path.dirname(this.targetFile.fsPath);
		this.log.info(
			`Starting interactive neo-sim: ${this.neoBinary} sim "${this.targetFile.fsPath}" --interactive`,
		);
		const child = cp.spawn(this.neoBinary, ['sim', this.targetFile.fsPath, '--interactive'], {
			cwd,
			stdio: ['pipe', 'pipe', 'pipe'],
		});
		this.proc = child;

		const rl = readline.createInterface({ input: child.stdout });
		rl.on('line', (line) => {
			const trimmed = line.trim();
			if (!trimmed) {
				return;
			}
			const waiter = this.pending.shift();
			if (!waiter) {
				return;
			}
			try {
				waiter.resolve(JSON.parse(trimmed) as Record<string, unknown>);
			} catch (err) {
				waiter.reject(new Error(`Invalid JSON from neo sim: ${String(err)} (${trimmed})`));
			}
		});

		let stderrBuf = '';
		child.stderr.on('data', (chunk: Buffer) => {
			const text = chunk.toString('utf8');
			stderrBuf += text;
			this.log.warn(`[neo-sim stderr] ${text.trimEnd()}`);
		});

		child.on('error', (err) => {
			this.failAllPending(new Error(`Failed to launch "${this.neoBinary}": ${err.message}`));
			void this.panel.webview.postMessage({
				type: 'error',
				message: `Failed to launch "${this.neoBinary}": ${err.message}. Check "neoTooling.binaryPath" in Settings.`,
			});
		});

		child.on('exit', (code) => {
			if (!this.disposed && code !== 0) {
				const detail = stderrBuf.trim() || `Process exited with code ${String(code)}`;
				this.failAllPending(new Error(detail));
				void this.panel.webview.postMessage({ type: 'error', message: detail });
			}
		});
	}

	private failAllPending(err: Error): void {
		while (this.pending.length > 0) {
			const w = this.pending.shift();
			w?.reject(err);
		}
	}

	private sendRpc(payload: Record<string, unknown>): Promise<Record<string, unknown>> {
		this.startProcess();
		const child = this.proc;
		if (!child || !child.stdin.writable) {
			return Promise.reject(new Error('Interactive simulator is not running'));
		}
		return new Promise((resolve, reject) => {
			this.pending.push({ resolve, reject });
			child.stdin.write(JSON.stringify(payload) + '\n');
		});
	}

	private async handleWebviewMessage(msg: Record<string, unknown>): Promise<void> {
		try {
			switch (msg.type) {
				case 'ready': {
					const resp = await this.sendRpc({ cmd: 'info' });
					if (!resp.ok) {
						throw new Error(String(resp.error ?? 'info failed'));
					}
					const hdr = resp.header as { top?: string } | undefined;
					this.topName = hdr?.top ?? path.basename(this.targetFile.fsPath, '.neo');
					void this.panel.webview.postMessage({
						type: 'liveInit',
						header: resp.header,
						inputs: resp.inputs,
						frame: resp.frame,
						cycle: resp.cycle,
					});
					break;
				}
				case 'setInput': {
					const resp = await this.sendRpc({
						cmd: 'set',
						port: String(msg.port ?? ''),
						hex: String(msg.hex ?? '0'),
					});
					if (!resp.ok) {
						throw new Error(String(resp.error ?? 'set failed'));
					}
					void this.panel.webview.postMessage({
						type: 'liveUpdateFrame',
						cycle: resp.cycle,
						values: resp.values,
					});
					break;
				}
				case 'step': {
					const resp = await this.sendRpc({
						cmd: 'step',
						cycles: Number(msg.cycles ?? 1),
					});
					if (!resp.ok) {
						throw new Error(String(resp.error ?? 'step failed'));
					}
					void this.panel.webview.postMessage({
						type: 'liveAppendFrames',
						cycle: resp.cycle,
						frames: resp.frames,
					});
					break;
				}
				case 'reset': {
					const resp = await this.sendRpc({
						cmd: 'reset',
						cycles: Number(msg.cycles ?? 1),
					});
					if (!resp.ok) {
						throw new Error(String(resp.error ?? 'reset failed'));
					}
					void this.panel.webview.postMessage({
						type: 'liveAppendFrames',
						cycle: resp.cycle,
						frames: resp.frames,
					});
					break;
				}
				case 'goto': {
					const resp = await this.sendRpc({
						cmd: 'goto',
						cycle: Number(msg.cycle ?? 0),
					});
					if (!resp.ok) {
						throw new Error(String(resp.error ?? 'goto failed'));
					}
					void this.panel.webview.postMessage({
						type: 'liveGoto',
						cycle: resp.cycle,
						values: resp.values,
					});
					break;
				}
				case 'cursorChanged': {
					const cycle = Number(msg.cycle ?? 0);
					const values = (msg.values as SignalInlineValue[]) ?? [];
					this.overlays.update(cycle, values, this.topName);
					break;
				}
				case 'saveNeoWave': {
					const defaultUri = Uri.file(
						this.targetFile.fsPath.replace(/\.neo$/i, '') + '.neowave',
					);
					const dest = await Window.showSaveDialog({
						defaultUri,
						filters: { 'Neo Waveform': ['neowave'] },
						saveLabel: 'Save .neowave',
					});
					if (!dest) {
						return;
					}
					const resp = await this.sendRpc({
						cmd: 'export',
						format: 'neowave',
						path: dest.fsPath,
					});
					if (!resp.ok) {
						throw new Error(String(resp.error ?? 'export failed'));
					}
					void Window.showInformationMessage(`Saved waveform to ${path.basename(dest.fsPath)}`);
					break;
				}
				case 'exportVcd': {
					const defaultUri = Uri.file(
						this.targetFile.fsPath.replace(/\.neo$/i, '') + '.vcd',
					);
					const dest = await Window.showSaveDialog({
						defaultUri,
						filters: { 'Value Change Dump': ['vcd'] },
						saveLabel: 'Export VCD',
					});
					if (!dest) {
						return;
					}
					const resp = await this.sendRpc({
						cmd: 'export',
						format: 'vcd',
						path: dest.fsPath,
					});
					if (!resp.ok) {
						throw new Error(String(resp.error ?? 'export failed'));
					}
					void Window.showInformationMessage(`Exported VCD to ${path.basename(dest.fsPath)}`);
					break;
				}
			}
		} catch (err) {
			void this.panel.webview.postMessage({
				type: 'error',
				message: err instanceof Error ? err.message : String(err),
			});
		}
	}

	public dispose(): void {
		if (this.disposed) {
			return;
		}
		this.disposed = true;
		this.overlays.clear();
		if (this.proc) {
			try {
				this.proc.stdin.write('{"cmd":"quit"}\n');
				this.proc.kill();
			} catch {
				// Ignore teardown errors.
			}
			this.proc = undefined;
		}
		this.failAllPending(new Error('Simulation session closed'));
		for (const d of this.disposables) {
			d.dispose();
		}
	}
}
