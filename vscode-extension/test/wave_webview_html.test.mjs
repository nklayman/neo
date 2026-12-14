import test from 'node:test';
import assert from 'node:assert/strict';

import { buildWaveWebviewHtml } from '../out/wave_webview_html.js';

const scripts = (html) => [...html.matchAll(/<script nonce="([^"]*)">([^]*?)<\/script>/g)];

test('viewer and live pages contain one valid script', () => {
	for (const mode of ['viewer', 'live']) {
		const found = scripts(buildWaveWebviewHtml(mode, 'a.neowave'));
		assert.equal(found.length, 1);
		assert.doesNotThrow(() => new Function(found[0][2]));
	}
});

test('an embedding page supplies its theme and VS Code API before the viewer runs', () => {
	const embed = { css: ':root { --host: 1; }', script: 'const host = 1;', nonce: 'fixed' };
	const html = buildWaveWebviewHtml('viewer', 'a.neowave', embed);
	const found = scripts(html);
	assert.deepEqual(found.map((m) => m[1]), ['fixed', 'fixed']);
	assert.equal(found[0][2], embed.script);
	assert.ok(html.includes(embed.css));
	assert.equal(html, buildWaveWebviewHtml('viewer', 'a.neowave', embed));
});
