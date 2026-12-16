import * as fs from 'fs';
import * as path from 'path';
import {
	CancellationToken,
	CustomDocument,
	CustomDocumentOpenContext,
	CustomReadonlyEditorProvider,
	Disposable,
	Uri,
	WebviewPanel,
	window as Window,
} from 'vscode';

import { neowaveToVcd, ParsedNeoWave, parseNeoWave } from './hw_type_decode';
import { InlineValueOverlayManager } from './inline_decorations';
import { SignalInlineValue } from './inline_values';
import { buildWaveWebviewHtml } from './wave_webview_html';

class NeoWaveDocument implements CustomDocument {
	constructor(
		public readonly uri: Uri,
		public parsed: ParsedNeoWave,
	) {}

	public dispose(): void {
		// Nothing to clean up.
	}
}

/**
 * VS Code CustomReadonlyEditorProvider for `*.neowave` rich typed waveform files.
 */
export class NeoWaveEditorProvider implements CustomReadonlyEditorProvider<NeoWaveDocument> {
	public static readonly viewType = 'neoTooling.neowaveViewer';

	constructor(
		private readonly overlays: InlineValueOverlayManager,
		private readonly iconPath?: Uri | { readonly light: Uri; readonly dark: Uri },
	) {}

	public async openCustomDocument(
		uri: Uri,
		_openContext: CustomDocumentOpenContext,
		_token: CancellationToken,
	): Promise<NeoWaveDocument> {
		const raw = await fs.promises.readFile(uri.fsPath, 'utf8');
		const parsed = parseNeoWave(raw);
		return new NeoWaveDocument(uri, parsed);
	}

	public async resolveCustomEditor(
		document: NeoWaveDocument,
		webviewPanel: WebviewPanel,
		_token: CancellationToken,
	): Promise<void> {
		webviewPanel.webview.options = { enableScripts: true };
		if (this.iconPath) {
			webviewPanel.iconPath = this.iconPath;
		}
		const baseName = path.basename(document.uri.fsPath);
		webviewPanel.webview.html = buildWaveWebviewHtml('viewer', baseName);

		const disposables: Disposable[] = [];

		disposables.push(
			webviewPanel.webview.onDidReceiveMessage(async (msg: Record<string, unknown>) => {
				if (msg.type === 'ready') {
					void webviewPanel.webview.postMessage({
						type: 'loadWave',
						header: document.parsed.header,
						frames: document.parsed.frames,
					});
				} else if (msg.type === 'cursorChanged') {
					const cycle = Number(msg.cycle ?? 0);
					const values = (msg.values as SignalInlineValue[]) ?? [];
					this.overlays.update(cycle, values, document.parsed.header.top, webviewPanel);
				} else if (msg.type === 'exportVcd') {
					const defaultUri = Uri.file(
						document.uri.fsPath.replace(/\.neowave$/i, '') + '.vcd',
					);
					const target = await Window.showSaveDialog({
						defaultUri,
						filters: { 'Value Change Dump': ['vcd'] },
						saveLabel: 'Export VCD',
					});
					if (!target) {
						return;
					}
					try {
						const vcd = neowaveToVcd(document.parsed);
						await fs.promises.writeFile(target.fsPath, vcd, 'utf8');
						void Window.showInformationMessage(`Exported VCD to ${path.basename(target.fsPath)}`);
					} catch (err) {
						void Window.showErrorMessage(`Failed to export VCD: ${String(err)}`);
					}
				}
			}),
		);

		webviewPanel.onDidDispose(() => {
			this.overlays.clear(webviewPanel);
			for (const d of disposables) {
				d.dispose();
			}
		});
	}
}
