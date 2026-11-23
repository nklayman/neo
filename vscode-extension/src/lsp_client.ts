/* --------------------------------------------------------------------------------------------
 * Copyright (c) Microsoft Corporation. All rights reserved.
 * Licensed under the MIT License. See License.txt in the project root for license information.
 * ------------------------------------------------------------------------------------------ */
import * as path from 'path';
import {
	workspace as Workspace, window as Window, ExtensionContext, TextDocument, LogOutputChannel, WorkspaceFolder, Uri
} from 'vscode';

import {
	LanguageClient, LanguageClientOptions, ServerOptions, TransportKind
} from 'vscode-languageclient/node';

let defaultClient: LanguageClient;
const clients: Map<string, LanguageClient> = new Map();

let _sortedWorkspaceFolders: string[] | undefined;
function sortedWorkspaceFolders(): string[] {
	if (_sortedWorkspaceFolders === void 0) {
		_sortedWorkspaceFolders = Workspace.workspaceFolders ? Workspace.workspaceFolders.map(folder => {
			let result = folder.uri.toString();
			if (result.charAt(result.length - 1) !== '/') {
				result = result + '/';
			}
			return result;
		}).sort(
			(a, b) => {
				return a.length - b.length;
			}
		) : [];
	}
	return _sortedWorkspaceFolders;
}
Workspace.onDidChangeWorkspaceFolders(() => _sortedWorkspaceFolders = undefined);

function getOuterMostWorkspaceFolder(folder: WorkspaceFolder): WorkspaceFolder {
	const sorted = sortedWorkspaceFolders();
	for (const element of sorted) {
		let uri = folder.uri.toString();
		if (uri.charAt(uri.length - 1) !== '/') {
			uri = uri + '/';
		}
		if (uri.startsWith(element)) {
			return Workspace.getWorkspaceFolder(Uri.parse(element))!;
		}
	}
	return folder;
}

export function activate(context: ExtensionContext) {
	const command = Workspace.getConfiguration().get('neoTooling.binaryPath') as string;
	const neoDir = context.asAbsolutePath(
		path.join('../', 'cli')
	);
	const outputChannel: LogOutputChannel = Window.createOutputChannel('neo-lsp', { log: true });
	const serverOptions: ServerOptions = {
		run: { command, args: ["--lsp"], transport: TransportKind.stdio },
		debug: { command: "dart", args: ["run", "neo_cli", "--lsp"], options: {cwd: neoDir}, transport: TransportKind.stdio }
	};

	function didOpenTextDocument(document: TextDocument): void {
		// We are only interested in language mode text
		if (document.languageId !== 'neo' || (document.uri.scheme !== 'file' && document.uri.scheme !== 'untitled')) {
			return;
		}

		const uri = document.uri;
		let folder = Workspace.getWorkspaceFolder(uri);

		// Untitled files go to a default client.
		// If we don't have a folder, we also use the default client.
		if (uri.scheme === 'untitled' || !folder) {
			if (!defaultClient) {
				const clientOptions: LanguageClientOptions = {
					documentSelector: [
						{ scheme: 'untitled', language: 'neo' },
						// If there wasn't a folder, it should handle all files.
						...(folder ? [] : [{ scheme: 'file', language: 'neo' }])
					],
					diagnosticCollectionName: 'neo-lsp',
					outputChannel: outputChannel
				};
				Window.showInformationMessage("neo LSP started")
				defaultClient = new LanguageClient('neoTooling', 'neo LSP', serverOptions, clientOptions);
				defaultClient.start();
			}
			return;
		}

		// If we have nested workspace folders we only start a server on the outer most workspace folder.
		folder = getOuterMostWorkspaceFolder(folder);

		if (!clients.has(folder.uri.toString())) {
			const clientOptions: LanguageClientOptions = {
				documentSelector: [
					{ scheme: 'file', language: 'neo', pattern: `${folder.uri.fsPath}/**/*` }
				],
				diagnosticCollectionName: 'neo-lsp',
				workspaceFolder: folder,
				outputChannel: outputChannel
			};
			Window.showInformationMessage("neo LSP started")
			const client = new LanguageClient('neoTooling', 'neo LSP', serverOptions, clientOptions);
			client.start();
			clients.set(folder.uri.toString(), client);
		}
	}

	Workspace.onDidOpenTextDocument(didOpenTextDocument);
	Workspace.textDocuments.forEach(didOpenTextDocument);
	Workspace.onDidChangeWorkspaceFolders((event) => {
		for (const folder  of event.removed) {
			const client = clients.get(folder.uri.toString());
			if (client) {
				clients.delete(folder.uri.toString());
				client.stop();
			}
		}
	});
}

export function deactivate(): Thenable<void> {
	const promises: Thenable<void>[] = [];
	if (defaultClient) {
		promises.push(defaultClient.stop());
	}
	for (const client of clients.values()) {
		promises.push(client.stop());
	}
	return Promise.all(promises).then(() => undefined);
}
