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

const MAX_STDERR_BUF = 16 * 1024;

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
	private rl: readline.Interface | undefined;
	private readonly pending: RpcPending[] = [];
	private readonly disposables: Disposable[] = [];
	private topName = 'sim';
	private disposed = false;
	private panelDisposed = false;

	constructor(
		private readonly neoBinary: string,
		private readonly targetFile: Uri,
		private readonly overlays: InlineValueOverlayManager,
		private readonly log: LogOutputChannel,
		private readonly onDispose?: () => void,
		iconPath?: Uri | { readonly light: Uri; readonly dark: Uri },
	) {
		const base = path.basename(targetFile.fsPath);
		this.panel = Window.createWebviewPanel(
			'neoTooling.liveSim',
			`Neo Sim: ${base}`,
			ViewColumn.Beside,
			{ enableScripts: true, retainContextWhenHidden: true },
		);
		if (iconPath) {
			this.panel.iconPath = iconPath;
		}
		this.panel.webview.html = buildWaveWebviewHtml('live', base);

		this.disposables.push(
			this.panel.webview.onDidReceiveMessage((msg: Record<string, unknown>) => {
				void this.handleWebviewMessage(msg);
			}),
			this.panel.onDidDispose(() => {
				this.panelDisposed = true;
				this.dispose();
			}),
		);
	}

	private startProcess(): void {
		if (this.disposed || this.proc) {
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
		this.rl = rl;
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
			if (stderrBuf.length > MAX_STDERR_BUF) {
				stderrBuf = stderrBuf.slice(-MAX_STDERR_BUF);
			}
			this.log.warn(`[neo-sim stderr] ${text.trimEnd()}`);
		});

		child.stdin.on('error', (err) => {
			if (!this.disposed) {
				this.log.warn(`[neo-sim stdin error] ${err.message}`);
			}
			if (this.proc === child) {
				this.failAllPending(new Error(`Failed to write to interactive simulator: ${err.message}`));
			}
		});

		let spawnErrored = false;
		const cleanupProcess = (): void => {
			rl.close();
			if (this.proc === child) {
				this.proc = undefined;
			}
			if (this.rl === rl) {
				this.rl = undefined;
			}
		};

		child.on('error', (err) => {
			spawnErrored = true;
			cleanupProcess();
			const msg = `Failed to launch "${this.neoBinary}": ${err.message}`;
			this.failAllPending(new Error(msg));
			if (!this.disposed) {
				void this.panel.webview.postMessage({
					type: 'error',
					message: `${msg}. Check "neoTooling.binaryPath" in Settings.`,
				});
			}
		});

		child.on('close', (code, signal) => {
			cleanupProcess();
			if (this.disposed || spawnErrored) {
				return;
			}
			const detail =
				stderrBuf.trim() ||
				(signal
					? `Process terminated by signal ${signal}`
					: `Process exited with code ${String(code)}`);
			this.failAllPending(new Error(detail));
			if (code !== 0 || signal !== null) {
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
		if (this.disposed) {
			return Promise.reject(new Error('Simulation session closed'));
		}
		this.startProcess();
		const child = this.proc;
		if (!child || !child.stdin.writable || child.stdin.destroyed) {
			return Promise.reject(new Error('Interactive simulator is not running'));
		}
		return new Promise((resolve, reject) => {
			const entry: RpcPending = { resolve, reject };
			this.pending.push(entry);
			child.stdin.write(JSON.stringify(payload) + '\n', (err) => {
				if (err) {
					const idx = this.pending.indexOf(entry);
					if (idx >= 0) {
						this.pending.splice(idx, 1);
						reject(err);
					}
				}
			});
		});
	}

	private async runCycles(cmd: 'step' | 'reset', cycles: unknown): Promise<void> {
		const resp = await this.sendRpc({ cmd, cycles: Number(cycles ?? 1) });
		if (!resp.ok) {
			throw new Error(String(resp.error ?? `${cmd} failed`));
		}
		if (!this.disposed) {
			void this.panel.webview.postMessage({
				type: 'liveAppendFrames',
				cycle: resp.cycle,
				frames: resp.frames,
			});
		}
	}

	private async exportWaveform(
		format: 'neowave' | 'vcd',
		filterName: string,
		saveLabel: string,
		successPrefix: string,
	): Promise<void> {
		const defaultUri = Uri.file(this.targetFile.fsPath.replace(/\.neo$/i, '') + `.${format}`);
		const dest = await Window.showSaveDialog({
			defaultUri,
			filters: { [filterName]: [format] },
			saveLabel,
		});
		if (!dest || this.disposed) {
			return;
		}
		const resp = await this.sendRpc({
			cmd: 'export',
			format,
			path: dest.fsPath,
		});
		if (!resp.ok) {
			throw new Error(String(resp.error ?? 'export failed'));
		}
		if (!this.disposed) {
			void Window.showInformationMessage(`${successPrefix} to ${path.basename(dest.fsPath)}`);
		}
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
					if (!this.disposed) {
						void this.panel.webview.postMessage({
							type: 'liveInit',
							header: resp.header,
							inputs: resp.inputs,
							frame: resp.frame,
							cycle: resp.cycle,
						});
					}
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
					if (!this.disposed) {
						void this.panel.webview.postMessage({
							type: 'liveUpdateFrame',
							cycle: resp.cycle,
							values: resp.values,
						});
					}
					break;
				}
				case 'step': {
					await this.runCycles('step', msg.cycles);
					break;
				}
				case 'reset': {
					await this.runCycles('reset', msg.cycles);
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
					if (!this.disposed) {
						void this.panel.webview.postMessage({
							type: 'liveGoto',
							cycle: resp.cycle,
							values: resp.values,
						});
					}
					break;
				}
				case 'cursorChanged': {
					if (this.disposed) {
						return;
					}
					const cycle = Number(msg.cycle ?? 0);
					const values = (msg.values as SignalInlineValue[]) ?? [];
					this.overlays.update(cycle, values, this.topName, this);
					break;
				}
				case 'saveNeoWave': {
					await this.exportWaveform('neowave', 'Neo Waveform', 'Save .neowave', 'Saved waveform');
					break;
				}
				case 'exportVcd': {
					await this.exportWaveform('vcd', 'Value Change Dump', 'Export VCD', 'Exported VCD');
					break;
				}
			}
		} catch (err) {
			if (!this.disposed) {
				void this.panel.webview.postMessage({
					type: 'error',
					message: err instanceof Error ? err.message : String(err),
				});
			}
		}
	}

	public dispose(): void {
		if (this.disposed) {
			return;
		}
		this.disposed = true;
		this.overlays.clear(this);
		this.rl?.close();
		this.rl = undefined;
		if (this.proc) {
			try {
				if (this.proc.stdin.writable && !this.proc.stdin.destroyed) {
					this.proc.stdin.write('{"cmd":"quit"}\n');
				}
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
		this.disposables.length = 0;
		if (!this.panelDisposed) {
			this.panelDisposed = true;
			this.panel.dispose();
		}
		this.onDispose?.();
	}
}
