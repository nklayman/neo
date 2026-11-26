import test from 'node:test';
import assert from 'node:assert/strict';

import {
	buildFolderDocumentSelector,
	buildSingleFileDocumentSelector,
	findOutermostFolder,
	normalizeFolderUri,
	resolveToolingSettings,
} from '../out/workspace_folders.js';

test('normalizeFolderUri appends trailing slash and lowercases Windows drive letters', () => {
	assert.equal(normalizeFolderUri('file:///workspaces/neo'), 'file:///workspaces/neo/');
	assert.equal(normalizeFolderUri('file:///workspaces/neo/'), 'file:///workspaces/neo/');
	assert.equal(normalizeFolderUri('file:///C%3A/Users/Dev/neo'), 'file:///c:/Users/Dev/neo/');
	assert.equal(normalizeFolderUri('file:///C:/Users/Dev/neo/'), 'file:///c:/Users/Dev/neo/');
});

test('findOutermostFolder picks enclosing folder without colliding on sibling prefixes', () => {
	const outer = { uri: 'file:///workspaces/repo', name: 'outer' };
	const inner = { uri: 'file:///workspaces/repo/sub/proj', name: 'inner' };
	const sibling = { uri: 'file:///workspaces/repo2', name: 'sibling' };

	assert.equal(findOutermostFolder(inner, [inner, sibling, outer]), outer);
	assert.equal(findOutermostFolder(sibling, [inner, sibling, outer]), sibling);
});

test('buildFolderDocumentSelector uses LSP RelativePattern safe for Windows and special chars', () => {
	const selector = buildFolderDocumentSelector('file:///c:/my%20[proj]/neo');
	assert.deepEqual(selector, {
		scheme: 'file',
		language: 'neo',
		pattern: {
			baseUri: 'file:///c:/my%20[proj]/neo',
			pattern: '**/*',
		},
	});
});

test('buildSingleFileDocumentSelector scopes to exact file inside parent directory', () => {
	const selector = buildSingleFileDocumentSelector('file:///tmp/scratch/main.neo');
	assert.deepEqual(selector, {
		scheme: 'file',
		language: 'neo',
		pattern: {
			baseUri: 'file:///tmp/scratch/',
			pattern: 'main.neo',
		},
	});
});

test('buildSingleFileDocumentSelector decodes URI spaces and escapes glob metacharacters', () => {
	const withSpaces = buildSingleFileDocumentSelector('file:///tmp/scratch/my%20file.neo');
	assert.deepEqual(withSpaces, {
		scheme: 'file',
		language: 'neo',
		pattern: {
			baseUri: 'file:///tmp/scratch/',
			pattern: 'my file.neo',
		},
	});

	const withGlobChars = buildSingleFileDocumentSelector('file:///tmp/scratch/a%5B1%5D*b%3F%7Bc%7D.neo');
	assert.deepEqual(withGlobChars, {
		scheme: 'file',
		language: 'neo',
		pattern: {
			baseUri: 'file:///tmp/scratch/',
			pattern: 'a\\[1\\]\\*b\\?\\{c\\}.neo',
		},
	});
});

test('resolveToolingSettings applies safe defaults and trims binaryPath', () => {
	assert.deepEqual(resolveToolingSettings({}), {
		enable: true,
		binaryPath: 'neo',
		options: {},
	});
	assert.deepEqual(
		resolveToolingSettings({ enable: false, binaryPath: '  /usr/local/bin/neo  ', options: { foo: 1 } }),
		{
			enable: false,
			binaryPath: '/usr/local/bin/neo',
			options: { foo: 1 },
		},
	);
	assert.deepEqual(
		resolveToolingSettings({ binaryPath: '   ', options: ['not-an-object'] }),
		{
			enable: true,
			binaryPath: 'neo',
			options: {},
		},
	);
});
