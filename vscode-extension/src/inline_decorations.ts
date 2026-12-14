import {
	DecorationOptions,
	Disposable,
	Position,
	Range,
	TextEditor,
	TextEditorDecorationType,
	ThemeColor,
	window as Window,
} from 'vscode';

import { buildInlineValueIndex, InlineValueIndex, SignalInlineValue } from './inline_values';

/**
 * Renders live inline signal value annotations inside open `.neo` source editors
 * (e.g. `input req: Option(AluReq)   // [c=4] = .Valid({ op: .Add, a: -12, b: 42 })`)
 * synchronized with the active cursor cycle in the `.neowave` viewer or interactive debugger.
 */
export class InlineValueOverlayManager implements Disposable {
	private readonly normalDeco: TextEditorDecorationType;
	private readonly bubbleDeco: TextEditorDecorationType;
	private readonly disposables: Disposable[] = [];
	private activeCycle: number | undefined;
	private activeSource: string | undefined;
	private activeValues: InlineValueIndex = buildInlineValueIndex([]);

	constructor() {
		this.normalDeco = Window.createTextEditorDecorationType({
			after: {
				margin: '0 0 0 1.4em',
				color: new ThemeColor('editorInlayHint.foreground'),
				backgroundColor: new ThemeColor('editorInlayHint.background'),
				fontStyle: 'normal',
			},
			isWholeLine: true,
		});
		this.bubbleDeco = Window.createTextEditorDecorationType({
			after: {
				margin: '0 0 0 1.4em',
				color: new ThemeColor('disabledForeground'),
				fontStyle: 'italic',
			},
			isWholeLine: true,
		});

		this.disposables.push(
			Window.onDidChangeVisibleTextEditors(() => {
				this.applyToAllEditors();
			}),
		);
	}

	public update(cycle: number, values: SignalInlineValue[], sourceLabel?: string): void {
		this.activeCycle = cycle;
		this.activeSource = sourceLabel;
		this.activeValues = buildInlineValueIndex(values);
		this.applyToAllEditors();
	}

	public clear(): void {
		this.activeCycle = undefined;
		this.activeSource = undefined;
		this.activeValues = buildInlineValueIndex([]);
		for (const editor of Window.visibleTextEditors) {
			editor.setDecorations(this.normalDeco, []);
			editor.setDecorations(this.bubbleDeco, []);
		}
	}

	private applyToAllEditors(): void {
		for (const editor of Window.visibleTextEditors) {
			if (editor.document.languageId !== 'neo') {
				continue;
			}
			this.applyToEditor(editor);
		}
	}

	private applyToEditor(editor: TextEditor): void {
		if (this.activeCycle === undefined || this.activeValues.size === 0) {
			editor.setDecorations(this.normalDeco, []);
			editor.setDecorations(this.bubbleDeco, []);
			return;
		}

		const normalOpts: DecorationOptions[] = [];
		const bubbleOpts: DecorationOptions[] = [];
		const doc = editor.document;
		// Track enclosing module declaration so overlays are scoped to the exact source module.
		const modRe = /^\s*(?:pub\s+)?module\s+([A-Za-z_][A-Za-z0-9_]*)\b/;
		const topItemRe = /^\s*(?:pub\s+)?(?:fn|struct|enum|union|interface)\s+/;
		// Match Neo declarations: `input foo:`, `output bar:`, `reg s1:`, `logic x =`, `let y =`, `wire z:`
		const declRe = /^\s*(?:pub\s+)?(?:input|output|reg|logic|let|wire)\s+([A-Za-z_][A-Za-z0-9_]*)\b/;
		const seenOnLine = new Set<number>();
		let currentModule: string | undefined;

		for (let lineIdx = 0; lineIdx < doc.lineCount; lineIdx++) {
			const text = doc.lineAt(lineIdx).text;
			const modMatch = modRe.exec(text);
			if (modMatch) {
				currentModule = modMatch[1];
				continue;
			}
			if (topItemRe.test(text)) {
				currentModule = undefined;
				continue;
			}
			if (!currentModule) {
				continue;
			}
			const m = declRe.exec(text);
			if (!m) {
				continue;
			}
			const ident = m[1];
			const val = this.activeValues.get(currentModule, ident);
			if (!val || seenOnLine.has(lineIdx)) {
				continue;
			}
			seenOnLine.add(lineIdx);
			const eol = new Position(lineIdx, text.length);
			const prefix = this.activeSource ? `[${this.activeSource} c=${this.activeCycle}]` : `[c=${this.activeCycle}]`;
			const truncated = val.summary.length > 72 ? val.summary.slice(0, 69) + '…' : val.summary;
			const opt: DecorationOptions = {
				range: new Range(eol, eol),
				renderOptions: {
					after: {
						contentText: `  ${prefix} = ${truncated} `,
					},
				},
			};
			if (val.isBubble) {
				bubbleOpts.push(opt);
			} else {
				normalOpts.push(opt);
			}
		}

		editor.setDecorations(this.normalDeco, normalOpts);
		editor.setDecorations(this.bubbleDeco, bubbleOpts);
	}

	public dispose(): void {
		this.clear();
		this.normalDeco.dispose();
		this.bubbleDeco.dispose();
		for (const d of this.disposables) {
			d.dispose();
		}
	}
}
