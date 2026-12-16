import test from 'node:test';
import assert from 'node:assert/strict';
import Module from 'node:module';
import { createRequire } from 'node:module';

const visibleEditors = [];
const decorationTypes = [];
const originalLoad = Module._load;

Module._load = function (request, parent, isMain) {
	if (request === 'vscode') {
		return {
			ThemeColor: class ThemeColor {
				constructor(id) {
					this.id = id;
				}
			},
			Position: class Position {
				constructor(line, character) {
					this.line = line;
					this.character = character;
				}
			},
			Range: class Range {
				constructor(start, end) {
					this.start = start;
					this.end = end;
				}
			},
			Uri: {
				file(fsPath) {
					return { fsPath, scheme: 'file', toString: () => `file://${fsPath}` };
				},
			},
			window: {
				get visibleTextEditors() {
					return visibleEditors;
				},
				createTextEditorDecorationType(opts) {
					const deco = { opts, disposed: false, dispose() { this.disposed = true; } };
					decorationTypes.push(deco);
					return deco;
				},
				onDidChangeVisibleTextEditors() {
					return { dispose() {} };
				},
				showSaveDialog: async () => undefined,
				showInformationMessage: async () => undefined,
				showErrorMessage: async () => undefined,
			},
		};
	}
	return originalLoad.call(this, request, parent, isMain);
};

const require = createRequire(import.meta.url);
const { InlineValueOverlayManager } = require('../out/inline_decorations.js');
const { NeoWaveEditorProvider } = require('../out/wave_editor.js');

function createMockEditor(sourceLines) {
	const applied = new Map();
	return {
		document: {
			languageId: 'neo',
			lineCount: sourceLines.length,
			lineAt(i) {
				return { text: sourceLines[i] };
			},
		},
		setDecorations(deco, opts) {
			applied.set(deco, opts);
		},
		getApplied(deco) {
			return applied.get(deco) ?? [];
		},
	};
}

function createMockPanel() {
	let messageHandler;
	let disposeHandler;
	const posted = [];
	const panel = {
		webview: {
			options: {},
			html: '',
			onDidReceiveMessage(cb) {
				messageHandler = cb;
				return { dispose() {} };
			},
			postMessage(msg) {
				posted.push(msg);
				return Promise.resolve(true);
			},
		},
		onDidDispose(cb) {
			disposeHandler = cb;
			return { dispose() {} };
		},
		async emitMessage(msg) {
			await messageHandler(msg);
		},
		dispose() {
			disposeHandler?.();
		},
		posted,
	};
	return panel;
}

function makeDoc(top = 'Top') {
	return {
		uri: { fsPath: `/tmp/${top}.neowave`, scheme: 'file', toString: () => `file:///tmp/${top}.neowave` },
		parsed: {
			header: { format: 'neowave', version: 1, top, fused: false, clocks: [], signals: [], hierarchy: { name: top, module: top } },
			frames: [],
		},
		dispose() {},
	};
}

test('disposing a .neowave viewer panel clears its inline value overlays', async () => {
	visibleEditors.length = 0;
	decorationTypes.length = 0;
	const editor = createMockEditor(['pub module Top(t: Timing) {', '  input req(t): Int(8);', '}']);
	visibleEditors.push(editor);

	const overlays = new InlineValueOverlayManager();
	const provider = new NeoWaveEditorProvider(overlays);
	const panel = createMockPanel();
	await provider.resolveCustomEditor(makeDoc('Top'), panel, {});

	await panel.emitMessage({
		type: 'cursorChanged',
		cycle: 3,
		values: [{ name: 'req', module: 'Top', scopePath: [], summary: '42', isBubble: false }],
	});

	const normalDeco = decorationTypes[0];
	assert.equal(editor.getApplied(normalDeco).length, 1);
	assert.match(editor.getApplied(normalDeco)[0].renderOptions.after.contentText, /\[Top c=3\] = 42/);

	panel.dispose();
	assert.equal(editor.getApplied(normalDeco).length, 0);
	overlays.dispose();
});

test('disposing an older .neowave panel preserves overlays owned by a newer panel', async () => {
	visibleEditors.length = 0;
	decorationTypes.length = 0;
	const editor = createMockEditor(['pub module Top(t: Timing) {', '  input req(t): Int(8);', '}']);
	visibleEditors.push(editor);

	const overlays = new InlineValueOverlayManager();
	const provider = new NeoWaveEditorProvider(overlays);
	const panelA = createMockPanel();
	const panelB = createMockPanel();
	await provider.resolveCustomEditor(makeDoc('Top'), panelA, {});
	await provider.resolveCustomEditor(makeDoc('Top'), panelB, {});

	await panelA.emitMessage({
		type: 'cursorChanged',
		cycle: 1,
		values: [{ name: 'req', module: 'Top', scopePath: [], summary: '10', isBubble: false }],
	});
	await panelB.emitMessage({
		type: 'cursorChanged',
		cycle: 2,
		values: [{ name: 'req', module: 'Top', scopePath: [], summary: '20', isBubble: false }],
	});

	const normalDeco = decorationTypes[0];
	assert.match(editor.getApplied(normalDeco)[0].renderOptions.after.contentText, /\[Top c=2\] = 20/);

	// Disposing panelA must NOT clear panelB's active overlays.
	panelA.dispose();
	assert.equal(editor.getApplied(normalDeco).length, 1);
	assert.match(editor.getApplied(normalDeco)[0].renderOptions.after.contentText, /\[Top c=2\] = 20/);

	// Disposing panelB DOES clear them.
	panelB.dispose();
	assert.equal(editor.getApplied(normalDeco).length, 0);

	// Unconditional clear() with no arguments clears any active overlays.
	overlays.update(5, [{ name: 'req', module: 'Top', scopePath: [], summary: '99', isBubble: false }], 'Top', panelB);
	assert.equal(editor.getApplied(normalDeco).length, 1);
	overlays.clear();
	assert.equal(editor.getApplied(normalDeco).length, 0);
	overlays.dispose();
});

test('NeoWaveEditorProvider assigns iconPath when provided', async () => {
	visibleEditors.length = 0;
	decorationTypes.length = 0;
	const { Uri } = require('vscode');
	const iconUri = Uri.file('/repo/images/neo-file-icon.svg');
	const overlays = new InlineValueOverlayManager();
	const provider = new NeoWaveEditorProvider(overlays, iconUri);
	const panel = createMockPanel();
	await provider.resolveCustomEditor(makeDoc('Top'), panel, {});

	assert.equal(panel.iconPath, iconUri);
	panel.dispose();
	overlays.dispose();
});
