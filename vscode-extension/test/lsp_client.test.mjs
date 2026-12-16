import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import Module from 'node:module';
import { createRequire } from 'node:module';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

function deferred() {
	let resolve;
	let reject;
	const promise = new Promise((res, rej) => {
		resolve = res;
		reject = rej;
	});
	return { promise, resolve, reject };
}

const state = {
	configByScope: new Map(),
	defaultConfig: { enable: true, binaryPath: 'neo-v1', options: {} },
	workspaceFolders: [],
	textDocuments: [],
	activeTextEditor: undefined,
	commands: new Map(),
	openDocListeners: [],
	closeDocListeners: [],
	folderListeners: [],
	configListeners: [],
	clients: [],
	nextClientDeferredStop: false,
	nextClientStartError: null,
	panels: [],
	errorMessages: [],
};

function makeUri(str) {
	if (str.startsWith('untitled:')) {
		return {
			scheme: 'untitled',
			fsPath: str.slice('untitled:'.length),
			toString: () => str,
		};
	}
	const fsPath = str.startsWith('file://') ? str.slice('file://'.length) : str;
	return {
		scheme: 'file',
		fsPath,
		toString: () => (str.startsWith('file://') ? str : `file://${str}`),
	};
}

const originalLoad = Module._load;
Module._load = function (request, parent, isMain) {
	if (request === 'vscode') {
		return {
			ViewColumn: { Beside: 2 },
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
					return makeUri(`file://${fsPath}`);
				},
			},
			commands: {
				registerCommand(id, handler) {
					state.commands.set(id, handler);
					return { dispose() { state.commands.delete(id); } };
				},
				executeCommand: async () => undefined,
			},
			window: {
				get visibleTextEditors() {
					return [];
				},
				get activeTextEditor() {
					return state.activeTextEditor;
				},
				createOutputChannel() {
					return { info() {}, warn() {}, error() {}, dispose() {} };
				},
				registerCustomEditorProvider() {
					return { dispose() {} };
				},
				createTextEditorDecorationType() {
					return { dispose() {} };
				},
				onDidChangeVisibleTextEditors() {
					return { dispose() {} };
				},
				createWebviewPanel(viewType, title) {
					let disposeHandler;
					let isDisposed = false;
					const panel = {
						viewType,
						title,
						disposeCalls: 0,
						webview: {
							html: '',
							onDidReceiveMessage() {
								return { dispose() {} };
							},
							postMessage: async () => true,
						},
						onDidDispose(cb) {
							disposeHandler = cb;
							return { dispose() { disposeHandler = undefined; } };
						},
						dispose() {
							if (isDisposed) return;
							isDisposed = true;
							this.disposeCalls += 1;
							disposeHandler?.();
						},
					};
					state.panels.push(panel);
					return panel;
				},
				showWarningMessage: async () => undefined,
				showErrorMessage: async (msg) => {
					state.errorMessages.push(msg);
					return undefined;
				},
			},
			workspace: {
				get workspaceFolders() {
					return state.workspaceFolders;
				},
				get textDocuments() {
					return state.textDocuments;
				},
				getConfiguration(_section, scope) {
					const cfg = (scope && state.configByScope.get(scope.toString())) ?? state.defaultConfig;
					return {
						get(key) {
							return cfg[key];
						},
					};
				},
				getWorkspaceFolder(uri) {
					const u = uri.toString();
					return state.workspaceFolders.find((f) => u.startsWith(f.uri.toString() + '/'));
				},
				onDidOpenTextDocument(cb) {
					state.openDocListeners.push(cb);
					return { dispose() {} };
				},
				onDidCloseTextDocument(cb) {
					state.closeDocListeners.push(cb);
					return { dispose() {} };
				},
				onDidChangeWorkspaceFolders(cb) {
					state.folderListeners.push(cb);
					return { dispose() {} };
				},
				onDidChangeConfiguration(cb) {
					state.configListeners.push(cb);
					return { dispose() {} };
				},
			},
		};
	}
	if (request === 'vscode-languageclient/node') {
		return {
			TransportKind: { stdio: 0 },
			LanguageClient: class MockLanguageClient {
				constructor(id, name, serverOptions, clientOptions) {
					this.id = id;
					this.name = name;
					this.serverOptions = serverOptions;
					this.clientOptions = clientOptions;
					this.binaryPath = serverOptions.run.command;
					this.startCalls = 0;
					this.stopCalls = 0;
					this.stopDeferred = state.nextClientDeferredStop ? deferred() : null;
					this.startError = state.nextClientStartError;
					state.clients.push(this);
				}
				start() {
					this.startCalls += 1;
					if (this.startError) {
						return Promise.reject(this.startError);
					}
					return Promise.resolve();
				}
				stop() {
					this.stopCalls += 1;
					if (this.stopDeferred) {
						return this.stopDeferred.promise;
					}
					return Promise.resolve();
				}
			},
		};
	}
	return originalLoad.call(this, request, parent, isMain);
};

const require = createRequire(import.meta.url);
const { activate, deactivate } = require('../out/lsp_client.js');

async function resetHarness() {
	await deactivate();
	state.configByScope.clear();
	state.defaultConfig = { enable: true, binaryPath: 'neo-v1', options: {} };
	state.workspaceFolders = [];
	state.textDocuments = [];
	state.activeTextEditor = undefined;
	state.commands.clear();
	state.openDocListeners = [];
	state.closeDocListeners = [];
	state.folderListeners = [];
	state.configListeners = [];
	state.clients = [];
	state.nextClientDeferredStop = false;
	state.nextClientStartError = null;
	state.panels = [];
	state.errorMessages = [];
}

function makeContext() {
	return {
		subscriptions: [],
		asAbsolutePath: (rel) => `/repo/${rel}`,
	};
}

const flush = () => new Promise((resolve) => setTimeout(resolve, 10));

test('serializes stop/start transitions, skips superseded rapid changes, and waits in deactivate()', async () => {
	await resetHarness();
	const folder = { uri: makeUri('file:///ws'), name: 'ws' };
	const doc = { languageId: 'neo', uri: makeUri('file:///ws/top.neo') };
	state.workspaceFolders = [folder];
	state.textDocuments = [doc];
	state.nextClientDeferredStop = true;

	const ctx = makeContext();
	activate(ctx);
	await flush();

	assert.equal(state.clients.length, 1);
	const client1 = state.clients[0];
	assert.equal(client1.binaryPath, 'neo-v1');
	assert.equal(client1.startCalls, 1);

	// Trigger v1 -> v2 while client1.stop() stays pending.
	state.defaultConfig = { enable: true, binaryPath: 'neo-v2', options: {} };
	for (const cb of state.configListeners) {
		cb({ affectsConfiguration: (s) => s === 'neoTooling' });
	}
	await flush();

	assert.equal(client1.stopCalls, 1);
	assert.equal(state.clients.length, 1, 'client2 must not start until client1.stop() resolves');

	// Trigger rapid v2 -> v3 while client1.stop() is STILL pending.
	state.defaultConfig = { enable: true, binaryPath: 'neo-v3', options: {} };
	for (const cb of state.configListeners) {
		cb({ affectsConfiguration: (s) => s === 'neoTooling' });
	}
	await flush();
	assert.equal(state.clients.length, 1);

	// Resolving client1.stop() must skip v2 completely and start ONLY v3.
	client1.stopDeferred.resolve();
	await flush();
	assert.equal(state.clients.length, 2);
	const client2 = state.clients[1];
	assert.equal(client2.binaryPath, 'neo-v3');
	assert.equal(client2.startCalls, 1);

	// Now trigger v3 -> v4 (client2.stop() pending) and call deactivate() mid-stop.
	state.defaultConfig = { enable: true, binaryPath: 'neo-v4', options: {} };
	for (const cb of state.configListeners) {
		cb({ affectsConfiguration: (s) => s === 'neoTooling' });
	}
	await flush();
	assert.equal(client2.stopCalls, 1);
	assert.equal(state.clients.length, 2);

	let deactivated = false;
	const deactPromise = deactivate().then(() => {
		deactivated = true;
	});
	await flush();
	assert.equal(deactivated, false, 'deactivate() must wait for pending client2.stop()');

	client2.stopDeferred.resolve();
	await deactPromise;
	assert.equal(deactivated, true);
	assert.equal(state.clients.length, 2, 'deactivate() must prevent v4 replacement client from starting');
});

test('reconcileManagedClient handles untitled, folder, and loose-file clients identically including disable and startup failure', async () => {
	await resetHarness();
	const folder = { uri: makeUri('file:///ws'), name: 'ws' };
	const untitledDoc = { languageId: 'neo', uri: makeUri('untitled:Untitled-1') };
	const folderDoc = { languageId: 'neo', uri: makeUri('file:///ws/a.neo') };
	const looseDoc = { languageId: 'neo', uri: makeUri('file:///outside/b.neo') };

	state.workspaceFolders = [folder];
	state.textDocuments = [untitledDoc, folderDoc, looseDoc];

	const ctx = makeContext();
	activate(ctx);
	await flush();

	assert.equal(state.clients.length, 3);
	assert.deepEqual(
		state.clients.map((c) => c.name),
		['neo LSP (untitled)', 'neo LSP (ws)', 'neo LSP (b.neo)'],
	);

	// Verify untitled diagnostics middleware filters non-untitled URIs.
	const untitledClient = state.clients[0];
	const forwarded = [];
	untitledClient.clientOptions.middleware.handleDiagnostics(
		makeUri('file:///ws/a.neo'),
		['ignored'],
		(u, d) => forwarded.push({ u, d }),
	);
	untitledClient.clientOptions.middleware.handleDiagnostics(
		makeUri('untitled:Untitled-1'),
		['kept'],
		(u, d) => forwarded.push({ u, d }),
	);
	assert.equal(forwarded.length, 1);
	assert.deepEqual(forwarded[0].d, ['kept']);

	// Disable all clients via configuration.
	state.defaultConfig = { enable: false, binaryPath: 'neo-v1', options: {} };
	for (const cb of state.configListeners) {
		cb({ affectsConfiguration: (s) => s === 'neoTooling' });
	}
	await flush();
	assert.equal(state.clients.every((c) => c.stopCalls === 1), true);

	// Re-enable with failing start() -> slots must be cleared on startup failure so retry starts new clients.
	state.nextClientStartError = new Error('spawn neo ENOENT');
	state.defaultConfig = { enable: true, binaryPath: 'neo-missing', options: {} };
	for (const cb of state.configListeners) {
		cb({ affectsConfiguration: (s) => s === 'neoTooling' });
	}
	await flush();
	assert.equal(state.clients.length, 6);
	assert.equal(state.errorMessages.length, 3);

	// Subsequent retry with working binary must launch 3 replacement clients cleanly.
	state.nextClientStartError = null;
	state.defaultConfig = { enable: true, binaryPath: 'neo-fixed', options: {} };
	for (const cb of state.configListeners) {
		cb({ affectsConfiguration: (s) => s === 'neoTooling' });
	}
	await flush();
	assert.equal(state.clients.length, 9);
	assert.deepEqual(
		state.clients.slice(6).map((c) => c.binaryPath),
		['neo-fixed', 'neo-fixed', 'neo-fixed'],
	);

	await deactivate();
});

test('startInteractiveSim tracks activeSessions without leaking context.subscriptions', async () => {
	await resetHarness();
	const ctx = makeContext();
	activate(ctx);
	const initialSubCount = ctx.subscriptions.length;

	const startSim = state.commands.get('neoTooling.startInteractiveSim');
	assert.ok(startSim);

	await startSim(makeUri('file:///tmp/one.neo'));
	await startSim(makeUri('file:///tmp/two.neo'));

	assert.equal(ctx.subscriptions.length, initialSubCount, 'subscriptions must not grow per simulation session');
	assert.equal(state.panels.length, 2);
	assert.equal(state.panels[0].iconPath?.fsPath, '/repo/images/neo-file-icon.svg');
	assert.equal(state.panels[1].iconPath?.fsPath, '/repo/images/neo-file-icon.svg');

	// Closing panel 1 via onDidDispose removes it; disposing context disposes remaining panel 2 once.
	state.panels[0].dispose();
	assert.equal(state.panels[0].disposeCalls, 1);
	assert.equal(state.panels[1].disposeCalls, 0);

	for (const sub of ctx.subscriptions) {
		sub.dispose();
	}
	assert.equal(state.panels[0].disposeCalls, 1);
	assert.equal(state.panels[1].disposeCalls, 1);

	await deactivate();
});

test('package manifest icon and language file icons exist on disk', () => {
	const extRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
	const pkg = JSON.parse(fs.readFileSync(path.join(extRoot, 'package.json'), 'utf8'));

	assert.ok(pkg.icon, 'package.json must define extension icon');
	const iconPngPath = path.join(extRoot, pkg.icon);
	assert.equal(fs.existsSync(iconPngPath), true, `Missing extension icon at ${pkg.icon}`);
	const pngBuf = fs.readFileSync(iconPngPath);
	assert.equal(pngBuf.subarray(0, 8).toString('hex'), '89504e470d0a1a0a', 'Extension icon must be PNG');
	const width = pngBuf.readUInt32BE(16);
	const height = pngBuf.readUInt32BE(20);
	assert.equal(width, 256);
	assert.equal(height, 256);

	const langs = pkg.contributes?.languages ?? [];
	for (const id of ['neo', 'neowave']) {
		const lang = langs.find((entry) => entry.id === id);
		assert.ok(lang, `Missing language entry for ${id}`);
		assert.ok(lang.icon?.light && lang.icon?.dark, `Missing light/dark file icons for ${id}`);
		for (const rel of [lang.icon.light, lang.icon.dark]) {
			const abs = path.join(extRoot, rel);
			assert.equal(fs.existsSync(abs), true, `Missing language icon ${rel}`);
		}
	}
});
