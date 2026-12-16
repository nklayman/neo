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

import { annotateSource, buildInlineValueIndex, InlineValueIndex, SignalInlineValue } from './inline_values';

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
	private activeOwner: object | undefined;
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

	public update(cycle: number, values: SignalInlineValue[], sourceLabel?: string, owner?: object): void {
		this.activeCycle = cycle;
		this.activeSource = sourceLabel;
		this.activeOwner = owner;
		this.activeValues = buildInlineValueIndex(values);
		this.applyToAllEditors();
	}

	public clear(owner?: object): void {
		if (owner !== undefined && this.activeOwner !== owner) {
			return;
		}
		this.activeOwner = undefined;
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
		const lines = Array.from({ length: doc.lineCount }, (_, i) => doc.lineAt(i).text);
		for (const a of annotateSource(lines, this.activeValues, this.activeCycle, this.activeSource)) {
			const eol = new Position(a.line, lines[a.line].length);
			(a.isBubble ? bubbleOpts : normalOpts).push({
				range: new Range(eol, eol),
				renderOptions: { after: { contentText: `  ${a.text} ` } },
			});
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
