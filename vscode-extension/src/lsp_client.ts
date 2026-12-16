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

interface ManagedClientSlot {
	readonly transitionKey: string;
	readonly get: () => ManagedClient | undefined;
	readonly set: (managed: ManagedClient) => void;
	readonly clear: () => void;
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
const transitionQueues = new Map<string, Promise<void>>();
const transitionGenerations = new Map<string, number>();
let isDeactivated = false;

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
	isDeactivated = false;
	const repoDir = context.asAbsolutePath('..');
	const iconPath = Uri.file(context.asAbsolutePath(path.join('images', 'neo-file-icon.svg')));
	const outputChannel: LogOutputChannel = Window.createOutputChannel('neo-lsp', { log: true });
	const overlays = new InlineValueOverlayManager();
	const waveProvider = new NeoWaveEditorProvider(overlays, iconPath);
	const activeSessions = new Set<LiveSimSession>();
	context.subscriptions.push(
		outputChannel,
		overlays,
		Window.registerCustomEditorProvider(NeoWaveEditorProvider.viewType, waveProvider, {
			webviewOptions: { retainContextWhenHidden: true },
		}),
		{
			dispose: () => {
				for (const session of [...activeSessions]) {
					session.dispose();
				}
				activeSessions.clear();
			},
		},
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

	function enqueueTransition(
		transitionKey: string,
		run: (generation: number) => Promise<void>,
	): Promise<void> {
		const generation = (transitionGenerations.get(transitionKey) ?? 0) + 1;
		transitionGenerations.set(transitionKey, generation);
		const prev = transitionQueues.get(transitionKey) ?? Promise.resolve();
		const next = prev
			.catch(() => undefined)
			.then(() => run(generation))
			.finally(() => {
				if (transitionQueues.get(transitionKey) === next) {
					transitionQueues.delete(transitionKey);
				}
			});
		transitionQueues.set(transitionKey, next);
		return next;
	}

	function stopManagedSlot(slot: ManagedClientSlot, label: string): Promise<void> {
		return enqueueTransition(slot.transitionKey, async () => {
			const existing = slot.get();
			if (!existing) {
				return;
			}
			slot.clear();
			await stopManagedClient(existing, label);
		});
	}

	function reconcileManagedClient(
		slot: ManagedClientSlot,
		label: string,
		scopeUri: Uri | undefined,
		buildClientOptions: () => LanguageClientOptions,
	): Promise<void> {
		if (isDeactivated) {
			return Promise.resolve();
		}
		const settings = readSettings(scopeUri);
		if (!transitionQueues.has(slot.transitionKey) && settings.enable) {
			const sig = settingsSignature(settings);
			if (slot.get()?.settingsSignature === sig) {
				return Promise.resolve();
			}
		}

		return enqueueTransition(slot.transitionKey, async (generation) => {
			if (isDeactivated || transitionGenerations.get(slot.transitionKey) !== generation) {
				return;
			}
			if (!settings.enable) {
				const existing = slot.get();
				if (existing) {
					slot.clear();
					await stopManagedClient(existing, label);
				}
				return;
			}

			const sig = settingsSignature(settings);
			const existing = slot.get();
			if (existing && existing.settingsSignature === sig) {
				return;
			}
			if (existing) {
				slot.clear();
				await stopManagedClient(existing, label);
			}
			if (isDeactivated || transitionGenerations.get(slot.transitionKey) !== generation) {
				return;
			}

			const managed = startManagedClient(label, settings, buildClientOptions(), () => {
				if (slot.get() === managed) {
					slot.clear();
				}
			});
			slot.set(managed);
		});
	}

	const untitledSlot: ManagedClientSlot = {
		transitionKey: 'untitled',
		get: () => untitledClient,
		set: (m) => {
			untitledClient = m;
		},
		clear: () => {
			untitledClient = undefined;
		},
	};

	function folderSlot(key: string): ManagedClientSlot {
		return {
			transitionKey: `folder:${key}`,
			get: () => folderClients.get(key),
			set: (m) => {
				folderClients.set(key, m);
			},
			clear: () => {
				folderClients.delete(key);
			},
		};
	}

	function looseSlot(key: string): ManagedClientSlot {
		return {
			transitionKey: `loose:${key}`,
			get: () => looseFileClients.get(key),
			set: (m) => {
				looseFileClients.set(key, m);
			},
			clear: () => {
				looseFileClients.delete(key);
			},
		};
	}

	function ensureUntitledClient(): Promise<void> {
		return reconcileManagedClient(untitledSlot, 'untitled', undefined, () => ({
			documentSelector: [{ scheme: 'untitled', language: 'neo' }],
			middleware: {
				handleDiagnostics: (uri, diagnostics, next) => {
					if (uri.scheme !== 'untitled') {
						return;
					}
					next(uri, diagnostics);
				},
			},
		}));
	}

	function ensureFolderClient(folder: WorkspaceFolder): Promise<void> {
		const outermost = getOutermostWorkspaceFolder(folder);
		const key = normalizeFolderUri(outermost.uri.toString());
		// File watching for `**/*.neo` and `**/neo.toml` is registered dynamically by
		// `neo lsp` via `client/registerCapability` so we avoid duplicate notifications.
		return reconcileManagedClient(folderSlot(key), outermost.name, outermost.uri, () => ({
			documentSelector: [buildFolderDocumentSelector(outermost.uri.toString())],
			workspaceFolder: outermost,
		}));
	}

	function ensureLooseFileClient(document: TextDocument): Promise<void> {
		const key = document.uri.toString();
		return reconcileManagedClient(
			looseSlot(key),
			path.basename(document.uri.fsPath),
			document.uri,
			() => ({
				documentSelector: [buildSingleFileDocumentSelector(key)],
			}),
		);
	}

	function handleOpenDocument(document: TextDocument): void {
		if (!isNeoDocument(document)) {
			return;
		}
		if (document.uri.scheme === 'untitled') {
			void ensureUntitledClient();
			return;
		}
		const folder = Workspace.getWorkspaceFolder(document.uri);
		if (folder) {
			const looseKey = document.uri.toString();
			if (looseFileClients.has(looseKey) || transitionQueues.has(`loose:${looseKey}`)) {
				void stopManagedSlot(looseSlot(looseKey), looseKey);
			}
			void ensureFolderClient(folder);
		} else {
			void ensureLooseFileClient(document);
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
		for (const key of [...folderClients.keys()]) {
			if (!neededFolderKeys.has(key)) {
				void stopManagedSlot(folderSlot(key), key);
			}
		}

		// Stop obsolete loose-file clients (closed or absorbed into a workspace folder).
		for (const key of [...looseFileClients.keys()]) {
			if (!neededLooseDocs.has(key)) {
				void stopManagedSlot(looseSlot(key), key);
			}
		}

		// Also cancel any in-flight transitions for folders/loose files no longer needed.
		for (const tKey of [...transitionQueues.keys()]) {
			if (tKey.startsWith('folder:')) {
				const key = tKey.slice('folder:'.length);
				if (!neededFolderKeys.has(key)) {
					void stopManagedSlot(folderSlot(key), key);
				}
			} else if (tKey.startsWith('loose:')) {
				const key = tKey.slice('loose:'.length);
				if (!neededLooseDocs.has(key)) {
					void stopManagedSlot(looseSlot(key), key);
				}
			}
		}

		// Start or restart needed clients with current configuration.
		if (needsUntitled) {
			void ensureUntitledClient();
		} else if (untitledClient || transitionQueues.has('untitled')) {
			void stopManagedSlot(untitledSlot, 'untitled');
		}

		for (const folder of neededFolderKeys.values()) {
			void ensureFolderClient(folder);
		}
		for (const doc of neededLooseDocs.values()) {
			void ensureLooseFileClient(doc);
		}
	}

	async function restartAllClients(): Promise<void> {
		const stops: Promise<void>[] = [...transitionQueues.values()];
		if (untitledClient || transitionQueues.has('untitled')) {
			stops.push(stopManagedSlot(untitledSlot, 'untitled'));
		}
		const folderKeys = new Set(folderClients.keys());
		const looseKeys = new Set(looseFileClients.keys());
		for (const tKey of transitionQueues.keys()) {
			if (tKey.startsWith('folder:')) {
				folderKeys.add(tKey.slice('folder:'.length));
			} else if (tKey.startsWith('loose:')) {
				looseKeys.add(tKey.slice('loose:'.length));
			}
		}
		for (const key of folderKeys) {
			stops.push(stopManagedSlot(folderSlot(key), key));
		}
		for (const key of looseKeys) {
			stops.push(stopManagedSlot(looseSlot(key), key));
		}
		await Promise.all(stops);
		if (!isDeactivated) {
			reconcileAllClients();
		}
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
			const session = new LiveSimSession(
				settings.binaryPath,
				targetUri,
				overlays,
				outputChannel,
				() => {
					activeSessions.delete(session);
				},
				iconPath,
			);
			activeSessions.add(session);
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
				if (!hasOtherUntitled && (untitledClient || transitionQueues.has('untitled'))) {
					void stopManagedSlot(untitledSlot, 'untitled');
				}
				return;
			}
			const key = document.uri.toString();
			if (looseFileClients.has(key) || transitionQueues.has(`loose:${key}`)) {
				void stopManagedSlot(looseSlot(key), key);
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
	isDeactivated = true;
	const promises: Thenable<void>[] = [...transitionQueues.values()];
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
	return Promise.all(promises).then(() => {
		transitionGenerations.clear();
	});
}
