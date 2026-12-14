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

// Drive the generated page through the same messages and controls as the host.
// Leave animation frames queued so these tests need no browser or canvas implementation.
function viewerHost() {
	const messages = [];
	const listeners = {};
	const nodes = new Map();
	const element = () => ({
		style: {}, classList: { toggle() {} }, setAttribute() {},
		addEventListener(type, handler) { this['on' + type] = handler; },
		getContext() { return {}; },
		getBoundingClientRect() { return { left: 0, top: 0 }; },
		clientWidth: 304, scrollWidth: 304, scrollLeft: 0, scrollTop: 0,
		offsetWidth: 100, offsetHeight: 80,
		replaceChildren(...children) { this.textContent = ''; this.append(...children); },
		append(...children) { this.textContent += children.map(c => c.textContent ?? c).join(''); },
	});
	const get = id => {
		if (!nodes.has(id)) nodes.set(id, element());
		return nodes.get(id);
	};
	get('density').value = '32';
	const globals = {
		document: { getElementById: get, createElement: element, body: element() },
		window: { addEventListener(type, handler) { listeners[type] = handler; } },
		innerWidth: 800, innerHeight: 600,
		ResizeObserver: class { observe() {} },
		MutationObserver: class { observe() {} },
		requestAnimationFrame() {},
		acquireVsCodeApi: () => ({ postMessage: message => messages.push(message) }),
	};
	const script = scripts(buildWaveWebviewHtml('viewer', 'test'))[0][2];
	new Function(...Object.keys(globals), script)(...Object.values(globals));
	const header = {
		signals: [{ id: 0, hw_type: { Bits: { width: 8 } }, timing: { kind: 'SingleCycle', offset: 1 } }],
		hierarchy: { signals: [{ signal: 0, name: 'data', kind: 'Wire' }] },
	};
	const frames = [[], [[0, 'a']], [], [[0, 'ff']]].map((d, c) => ({ c, d, rst: c === 3 }));
	listeners.message({ data: { type: 'loadWave', header, frames } });
	return { get, messages };
}

test('sparse values persist until the next change and hover uses the aligned source cycle', () => {
	const { get, messages } = viewerHost();
	assert.equal(messages.at(-1).values[0].summary, '0');
	const scroll = get('timelineScroll');
	scroll.onclick({ clientX: 155, clientY: 40 });
	assert.equal(messages.at(-1).values[0].summary, '10');
	get('btnAlign').onclick();
	assert.equal(messages.at(-1).values[0].summary, '255');
	scroll.onmousemove({ clientX: 155, clientY: 40 });
	assert.match(get('card').textContent, /data.*Cycle 2 → source 3 · Reset.*0xff.*11111111/s);
	scroll.onmousemove({ clientX: 230, clientY: 40 });
	assert.match(get('card').textContent, /Outside trace/);
});

test('filters and density change hit testing without changing host overlays', () => {
	const { get, messages } = viewerHost();
	const count = messages.length;
	get('kind').onchange({ target: { value: 'Reg' } });
	const hover = () => get('timelineScroll').onmousemove({ clientX: 85, clientY: 55 });
	hover();
	assert.doesNotMatch(get('card').textContent, /data/);
	get('restore').onclick();
	hover();
	assert.match(get('card').textContent, /data/);
	get('density').value = '22';
	get('density').onchange();
	hover();
	assert.doesNotMatch(get('card').textContent, /data/);
	assert.equal(messages.length, count);
});
