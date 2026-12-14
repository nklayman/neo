/* --------------------------------------------------------------------------------------------
 * Copyright (c) Microsoft Corporation. All rights reserved.
 * Licensed under the MIT License. See License.txt in the project root for license information.
 * ------------------------------------------------------------------------------------------ */
import * as path from 'path';
import {
	commands as Commands,
	Disposable,
	ExtensionContext,
	LogOutputChannel,
	TextDocument,
	Uri,
	window as Window,
	workspace as Workspace,
	WorkspaceFolder,
} from 'vscode';

import {
	LanguageClient,
	LanguageClientOptions,
	ServerOptions,
	TransportKind,
} from 'vscode-languageclient/node';

import {
	buildFolderDocumentSelector,
	buildSingleFileDocumentSelector,
	findOutermostFolder,
	normalizeFolderUri,
	resolveToolingSettings,
	ToolingSettings,
} from './workspace_folders';
import { InlineValueOverlayManager } from './inline_decorations';
import { LiveSimSession } from './live_sim';
import { NeoWaveEditorProvider } from './wave_editor';

interface ManagedClient {
	readonly client: LanguageClient;
	readonly settingsSignature: string;
	readonly disposables: Disposable[];
}

function disposeAll(disposables: Disposable[]): void {
	for (const d of disposables) {
		try {
			d.dispose();
		} catch {
			// Ignore disposal errors during teardown.
		}
	}
}

let untitledClient: ManagedClient | undefined;
const folderClients = new Map<string, ManagedClient>();
const looseFileClients = new Map<string, ManagedClient>();

function settingsSignature(settings: ToolingSettings): string {
	return JSON.stringify({
		binaryPath: settings.binaryPath,
		options: settings.options,
	});
}

function readSettings(scope?: Uri): ToolingSettings {
	const config = Workspace.getConfiguration('neoTooling', scope);
	return resolveToolingSettings({
		enable: config.get('enable'),
		binaryPath: config.get('binaryPath'),
		options: config.get('options'),
	});
}

function getOutermostWorkspaceFolder(folder: WorkspaceFolder): WorkspaceFolder {
	const allFolders = Workspace.workspaceFolders ?? [];
	const wrapped = allFolders.map((f) => ({ uri: f.uri.toString(), folder: f }));
	const target = { uri: folder.uri.toString(), folder };
	return findOutermostFolder(target, wrapped).folder;
}

function isNeoDocument(document: TextDocument): boolean {
	return (
		document.languageId === 'neo' &&
		(document.uri.scheme === 'file' || document.uri.scheme === 'untitled')
	);
}

export function activate(context: ExtensionContext): void {
	const repoDir = context.asAbsolutePath('..');
	const outputChannel: LogOutputChannel = Window.createOutputChannel('neo-lsp', { log: true });
	const overlays = new InlineValueOverlayManager();
	const waveProvider = new NeoWaveEditorProvider(overlays);
	const activeSessions = new Set<LiveSimSession>();
	context.subscriptions.push(
		outputChannel,
		overlays,
		Window.registerCustomEditorProvider(NeoWaveEditorProvider.viewType, waveProvider, {
			webviewOptions: { retainContextWhenHidden: true },
		}),
	);

	function createServerOptions(binaryPath: string): ServerOptions {
		return {
			run: { command: binaryPath, args: ['lsp'], transport: TransportKind.stdio },
			debug: {
				command: 'cargo',
				args: ['run', '--quiet', '--bin', 'neo', '--', 'lsp'],
				options: { cwd: repoDir },
				transport: TransportKind.stdio,
			},
		};
	}

	async function stopManagedClient(managed: ManagedClient, label: string): Promise<void> {
		disposeAll(managed.disposables);
		try {
			await managed.client.stop();
		} catch (err) {
			outputChannel.error(`Failed to stop neo LSP (${label}): ${String(err)}`);
		}
	}

	function startManagedClient(
		label: string,
		settings: ToolingSettings,
		clientOptions: LanguageClientOptions,
		onStartupFailure: () => void,
		disposables: Disposable[] = [],
	): ManagedClient {
		const serverOptions = createServerOptions(settings.binaryPath);
		const client = new LanguageClient('neoTooling', `neo LSP (${label})`, serverOptions, {
			...clientOptions,
			initializationOptions: settings.options,
			diagnosticCollectionName: 'neo-lsp',
			outputChannel,
		});

		const managed: ManagedClient = {
			client,
			settingsSignature: settingsSignature(settings),
			disposables,
		};

		outputChannel.info(`Starting neo LSP for ${label}`);
		void client.start().catch((err: unknown) => {
			disposeAll(disposables);
			onStartupFailure();
			const message = String(err);
			outputChannel.error(`Failed to start neo LSP (${label}): ${message}`);
			if (message.includes('ENOENT')) {
				void Window.showErrorMessage(
					`Could not start neo LSP using "${settings.binaryPath}". Check "neoTooling.binaryPath" in Settings.`,
					'Open Settings',
				).then((choice) => {
					if (choice === 'Open Settings') {
						void Commands.executeCommand('workbench.action.openSettings', 'neoTooling.binaryPath');
					}
				});
			}
		});

		return managed;
	}

	function ensureUntitledClient(): void {
		const settings = readSettings();
		if (!settings.enable) {
			if (untitledClient) {
				const existing = untitledClient;
				untitledClient = undefined;
				void stopManagedClient(existing, 'untitled');
			}
			return;
		}

		const sig = settingsSignature(settings);
		if (untitledClient && untitledClient.settingsSignature === sig) {
			return;
		}
		if (untitledClient) {
			const existing = untitledClient;
			untitledClient = undefined;
			void stopManagedClient(existing, 'untitled');
		}

		const clientOptions: LanguageClientOptions = {
			documentSelector: [{ scheme: 'untitled', language: 'neo' }],
			middleware: {
				handleDiagnostics: (uri, diagnostics, next) => {
					if (uri.scheme !== 'untitled') {
						return;
					}
					next(uri, diagnostics);
				},
			},
		};

		untitledClient = startManagedClient('untitled', settings, clientOptions, () => {
			if (untitledClient?.settingsSignature === sig) {
				untitledClient = undefined;
			}
		});
	}

	function ensureFolderClient(folder: WorkspaceFolder): void {
		const outermost = getOutermostWorkspaceFolder(folder);
		const key = normalizeFolderUri(outermost.uri.toString());
		const settings = readSettings(outermost.uri);

		if (!settings.enable) {
			const existing = folderClients.get(key);
			if (existing) {
				folderClients.delete(key);
				void stopManagedClient(existing, outermost.name);
			}
			return;
		}

		const sig = settingsSignature(settings);
		const existing = folderClients.get(key);
		if (existing && existing.settingsSignature === sig) {
			return;
		}
		if (existing) {
			folderClients.delete(key);
			void stopManagedClient(existing, outermost.name);
		}

		// File watching for `**/*.neo` and `**/neo.toml` is registered dynamically by
		// `neo lsp` via `client/registerCapability` so we avoid duplicate notifications.
		const clientOptions: LanguageClientOptions = {
			documentSelector: [buildFolderDocumentSelector(outermost.uri.toString())],
			workspaceFolder: outermost,
		};

		const managed = startManagedClient(
			outermost.name,
			settings,
			clientOptions,
			() => {
				if (folderClients.get(key) === managed) {
					folderClients.delete(key);
				}
			},
		);
		folderClients.set(key, managed);
	}

	function ensureLooseFileClient(document: TextDocument): void {
		const key = document.uri.toString();
		const settings = readSettings(document.uri);

		if (!settings.enable) {
			const existing = looseFileClients.get(key);
			if (existing) {
				looseFileClients.delete(key);
				void stopManagedClient(existing, key);
			}
			return;
		}

		const sig = settingsSignature(settings);
		const existing = looseFileClients.get(key);
		if (existing && existing.settingsSignature === sig) {
			return;
		}
		if (existing) {
			looseFileClients.delete(key);
			void stopManagedClient(existing, key);
		}

		const clientOptions: LanguageClientOptions = {
			documentSelector: [buildSingleFileDocumentSelector(key)],
		};

		const managed = startManagedClient(path.basename(document.uri.fsPath), settings, clientOptions, () => {
			if (looseFileClients.get(key) === managed) {
				looseFileClients.delete(key);
			}
		});
		looseFileClients.set(key, managed);
	}

	function handleOpenDocument(document: TextDocument): void {
		if (!isNeoDocument(document)) {
			return;
		}
		if (document.uri.scheme === 'untitled') {
			ensureUntitledClient();
			return;
		}
		const folder = Workspace.getWorkspaceFolder(document.uri);
		if (folder) {
			const looseKey = document.uri.toString();
			const loose = looseFileClients.get(looseKey);
			if (loose) {
				looseFileClients.delete(looseKey);
				void stopManagedClient(loose, looseKey);
			}
			ensureFolderClient(folder);
		} else {
			ensureLooseFileClient(document);
		}
	}

	function reconcileAllClients(): void {
		const neededFolderKeys = new Map<string, WorkspaceFolder>();
		const neededLooseDocs = new Map<string, TextDocument>();
		let needsUntitled = false;

		for (const doc of Workspace.textDocuments) {
			if (!isNeoDocument(doc)) {
				continue;
			}
			if (doc.uri.scheme === 'untitled') {
				needsUntitled = true;
				continue;
			}
			const folder = Workspace.getWorkspaceFolder(doc.uri);
			if (folder) {
				const outermost = getOutermostWorkspaceFolder(folder);
				neededFolderKeys.set(normalizeFolderUri(outermost.uri.toString()), outermost);
			} else {
				neededLooseDocs.set(doc.uri.toString(), doc);
			}
		}

		// Stop obsolete folder clients (removed or absorbed by a new outer folder).
		for (const [key, managed] of [...folderClients.entries()]) {
			if (!neededFolderKeys.has(key)) {
				folderClients.delete(key);
				void stopManagedClient(managed, key);
			}
		}

		// Stop obsolete loose-file clients (closed or absorbed into a workspace folder).
		for (const [key, managed] of [...looseFileClients.entries()]) {
			if (!neededLooseDocs.has(key)) {
				looseFileClients.delete(key);
				void stopManagedClient(managed, key);
			}
		}

		// Start or restart needed clients with current configuration.
		if (needsUntitled) {
			ensureUntitledClient();
		} else if (untitledClient) {
			const existing = untitledClient;
			untitledClient = undefined;
			void stopManagedClient(existing, 'untitled');
		}

		for (const folder of neededFolderKeys.values()) {
			ensureFolderClient(folder);
		}
		for (const doc of neededLooseDocs.values()) {
			ensureLooseFileClient(doc);
		}
	}

	async function restartAllClients(): Promise<void> {
		const stops: Promise<void>[] = [];
		if (untitledClient) {
			const existing = untitledClient;
			untitledClient = undefined;
			stops.push(stopManagedClient(existing, 'untitled'));
		}
		for (const [key, managed] of folderClients.entries()) {
			folderClients.delete(key);
			stops.push(stopManagedClient(managed, key));
		}
		for (const [key, managed] of looseFileClients.entries()) {
			looseFileClients.delete(key);
			stops.push(stopManagedClient(managed, key));
		}
		await Promise.all(stops);
		reconcileAllClients();
	}

	context.subscriptions.push(
		Commands.registerCommand('neoTooling.restartServer', async () => {
			await restartAllClients();
		}),
		Commands.registerCommand('neoTooling.startInteractiveSim', async (resource?: Uri) => {
			const targetUri =
				resource ??
				(Window.activeTextEditor?.document.languageId === 'neo'
					? Window.activeTextEditor.document.uri
					: undefined);
			if (!targetUri || targetUri.scheme !== 'file') {
				void Window.showWarningMessage(
					'Open and save a .neo file before starting interactive simulation.',
				);
				return;
			}
			const settings = readSettings(targetUri);
			const session = new LiveSimSession(settings.binaryPath, targetUri, overlays, outputChannel);
			activeSessions.add(session);
			context.subscriptions.push({
				dispose: () => {
					activeSessions.delete(session);
					session.dispose();
				},
			});
		}),
		Commands.registerCommand('neoTooling.clearInlineValues', () => {
			overlays.clear();
		}),
		Workspace.onDidOpenTextDocument(handleOpenDocument),
		Workspace.onDidCloseTextDocument((document) => {
			if (!isNeoDocument(document)) {
				return;
			}
			if (document.uri.scheme === 'untitled') {
				const hasOtherUntitled = Workspace.textDocuments.some(
					(doc) => doc !== document && isNeoDocument(doc) && doc.uri.scheme === 'untitled',
				);
				if (!hasOtherUntitled && untitledClient) {
					const existing = untitledClient;
					untitledClient = undefined;
					void stopManagedClient(existing, 'untitled');
				}
				return;
			}
			const key = document.uri.toString();
			const loose = looseFileClients.get(key);
			if (loose) {
				looseFileClients.delete(key);
				void stopManagedClient(loose, key);
			}
		}),
		Workspace.onDidChangeWorkspaceFolders(() => {
			reconcileAllClients();
		}),
		Workspace.onDidChangeConfiguration((event) => {
			if (event.affectsConfiguration('neoTooling')) {
				reconcileAllClients();
			}
		}),
	);

	Workspace.textDocuments.forEach(handleOpenDocument);
}

export function deactivate(): Thenable<void> {
	const promises: Thenable<void>[] = [];
	if (untitledClient) {
		const existing = untitledClient;
		untitledClient = undefined;
		disposeAll(existing.disposables);
		promises.push(existing.client.stop());
	}
	for (const managed of folderClients.values()) {
		disposeAll(managed.disposables);
		promises.push(managed.client.stop());
	}
	folderClients.clear();
	for (const managed of looseFileClients.values()) {
		disposeAll(managed.disposables);
		promises.push(managed.client.stop());
	}
	looseFileClients.clear();
	return Promise.all(promises).then(() => undefined);
}
