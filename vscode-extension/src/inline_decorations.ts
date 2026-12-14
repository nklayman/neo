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

export interface SignalInlineValue {
	name: string;
	summary: string;
	isBubble?: boolean;
	kind?: string;
}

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
	private activeValues = new Map<string, SignalInlineValue>();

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
		this.activeValues.clear();
		for (const v of values) {
			this.activeValues.set(v.name, v);
			// Also index by leaf name if hierarchical (e.g. `u0.acc` -> `acc`) without clobbering top-level.
			const dot = v.name.lastIndexOf('.');
			if (dot >= 0) {
				const leaf = v.name.slice(dot + 1);
				if (!this.activeValues.has(leaf)) {
					this.activeValues.set(leaf, v);
				}
			}
		}
		this.applyToAllEditors();
	}

	public clear(): void {
		this.activeCycle = undefined;
		this.activeSource = undefined;
		this.activeValues.clear();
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
		// Match Neo declarations: `input foo:`, `output bar:`, `reg s1:`, `logic x =`, `let y =`, `wire z:`
		const declRe = /^\s*(?:pub\s+)?(?:input|output|reg|logic|let|wire)\s+([A-Za-z_][A-Za-z0-9_]*)\b/;
		const seenOnLine = new Set<number>();

		for (let lineIdx = 0; lineIdx < doc.lineCount; lineIdx++) {
			const text = doc.lineAt(lineIdx).text;
			const m = declRe.exec(text);
			if (!m) {
				continue;
			}
			const ident = m[1];
			const val = this.activeValues.get(ident);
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
