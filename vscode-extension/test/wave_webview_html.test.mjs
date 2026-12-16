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
function createHost(mode = 'viewer', { syncRaf = false } = {}) {
	const messages = [];
	const listeners = {};
	const nodes = new Map();
	const createdElements = [];
	const drawCalls = [];
	const ctx2d = {
		fillStyle: '',
		strokeStyle: '',
		font: '',
		textBaseline: '',
		globalAlpha: 1,
		setTransform(...args) { drawCalls.push({ op: 'setTransform', args }); },
		clearRect(...args) { drawCalls.push({ op: 'clearRect', args }); },
		fillRect(x, y, w, h) {
			drawCalls.push({ op: 'fillRect', x, y, w, h, fillStyle: this.fillStyle, alpha: this.globalAlpha });
		},
		fillText(text, x, y) {
			drawCalls.push({ op: 'fillText', text, x, y, fillStyle: this.fillStyle });
		},
		save() { drawCalls.push({ op: 'save' }); },
		restore() { drawCalls.push({ op: 'restore' }); },
		beginPath() { drawCalls.push({ op: 'beginPath' }); },
		rect(...args) { drawCalls.push({ op: 'rect', args }); },
		clip() { drawCalls.push({ op: 'clip' }); },
		moveTo(...args) { drawCalls.push({ op: 'moveTo', args }); },
		lineTo(...args) { drawCalls.push({ op: 'lineTo', args }); },
		closePath() { drawCalls.push({ op: 'closePath' }); },
		fill() { drawCalls.push({ op: 'fill', fillStyle: this.fillStyle, alpha: this.globalAlpha }); },
		stroke() { drawCalls.push({ op: 'stroke', strokeStyle: this.strokeStyle, alpha: this.globalAlpha }); },
	};
	const element = (tag = 'div') => {
		let _innerHtml = '';
		const el = {
			tagName: tag.toUpperCase(),
			className: '',
			textContent: '',
			title: '',
			value: '',
			checked: false,
			disabled: false,
			hidden: false,
			style: {},
			children: [],
			_innerHtmlSets: [],
			classList: { toggle() {} },
			setAttribute() {},
			addEventListener(type, handler) { this['on' + type] = handler; },
			appendChild(child) { this.children.push(child); return child; },
			getContext() { return ctx2d; },
			getBoundingClientRect() { return { left: 0, top: 0 }; },
			clientWidth: 304, clientHeight: 400, scrollWidth: 304, scrollLeft: 0, scrollTop: 0,
			offsetWidth: 100, offsetHeight: 80,
			replaceChildren(...children) { this.textContent = ''; this.children = []; this.append(...children); },
			append(...children) {
				for (const c of children) {
					if (typeof c === 'string') {
						this.textContent += c;
					} else {
						this.children.push(c);
						this.textContent += c.textContent ?? '';
					}
				}
			},
		};
		Object.defineProperty(el, 'innerHTML', {
			get() { return _innerHtml; },
			set(v) {
				_innerHtml = String(v);
				el._innerHtmlSets.push(_innerHtml);
				if (_innerHtml === '') {
					el.children = [];
				}
			},
		});
		createdElements.push(el);
		return el;
	};
	const get = id => {
		if (!nodes.has(id)) nodes.set(id, element());
		return nodes.get(id);
	};
	get('density').value = '32';
	get('grid').checked = true;
	get('labels').checked = true;
	const inputsPanel = element('div');
	inputsPanel.className = 'inputs-panel';
	const globals = {
		document: {
			getElementById: get,
			createElement: tag => element(tag),
			body: element('body'),
			documentElement: element('html'),
			querySelector: sel => (sel === '.inputs-panel' ? inputsPanel : null),
		},
		window: {
			devicePixelRatio: 1,
			addEventListener(type, handler) { listeners[type] = handler; },
		},
		getComputedStyle: () => ({
			getPropertyValue: name => {
				if (name === '--fg') return '#ffffff';
				if (name === '--accent') return '#3794ff';
				if (name === '--muted') return '#888888';
				if (name === '--mono') return 'monospace';
				return '';
			},
		}),
		innerWidth: 800, innerHeight: 600,
		ResizeObserver: class { observe() {} },
		MutationObserver: class { observe() {} },
		requestAnimationFrame: syncRaf ? (cb => cb()) : (() => {}),
		acquireVsCodeApi: () => ({ postMessage: message => messages.push(message) }),
	};
	const script = scripts(buildWaveWebviewHtml(mode, 'test'))[0][2];
	new Function(...Object.keys(globals), script)(...Object.values(globals));
	return { get, listeners, messages, drawCalls, createdElements };
}

function viewerHost() {
	const host = createHost('viewer');
	const header = {
		signals: [{ id: 0, hw_type: { Bits: { width: 8 } }, timing: { kind: 'SingleCycle', offset: 1 } }],
		hierarchy: { signals: [{ signal: 0, name: 'data', kind: 'Wire' }] },
	};
	const frames = [[], [[0, 'a']], [], [[0, 'ff']]].map((d, c) => ({ c, d, rst: c === 3 }));
	host.listeners.message({ data: { type: 'loadWave', header, frames } });
	return host;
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

test('liveInit tolerates missing frame and renderInputs escapes special characters via textContent', () => {
	const { get, listeners, createdElements } = createHost('live', { syncRaf: true });
	assert.doesNotThrow(() => {
		listeners.message({
			data: {
				type: 'liveInit',
				header: {
					top: 'Top',
					signals: [],
					hierarchy: { name: 'Top', module: 'Top', signals: [] },
				},
				inputs: [
					{
						name: 'a<b>&c',
						hw_type: { Struct: { name: 'Foo<1>', fields: [] } },
						is_reset: false,
					},
				],
				frame: undefined,
				cycle: 0,
			},
		});
	});

	const inputsBody = get('inputsBody');
	assert.equal(inputsBody.children.length, 1);
	const card = inputsBody.children[0];
	const head = card.children[0];
	assert.equal(head.className, 'input-card-head');
	assert.deepEqual(head._innerHtmlSets, []);
	assert.equal(head.children.length, 2);
	assert.equal(head.children[0].textContent, 'a<b>&c');
	assert.equal(head.children[1].className, 'input-card-type');
	assert.equal(head.children[1].textContent, 'Foo<1>');
	for (const el of createdElements) {
		for (const html of el._innerHtmlSets) {
			assert.ok(!html.includes('a<b>&c'));
			assert.ok(!html.includes('Foo<1>'));
		}
	}
});

test('paint renders nested structs, Option.Invalid bubbles without leaking dirty bits, and exact 1-bit edges', () => {
	const host = createHost('viewer', { syncRaf: true });
	const { get, listeners, drawCalls } = host;
	get('timelineScroll').clientWidth = 600;

	const optStruct = {
		Union: {
			name: 'Option',
			tag_width: 1,
			data_width: 9,
			variants: [
				{ name: 'Invalid', tag: 0, payload: null },
				{
					name: 'Valid',
					tag: 1,
					payload: {
						Struct: {
							name: 'Inner',
							fields: [
								{ name: 'a', ty: { Int: { width: 8 } } },
								{ name: 'b', ty: { Bits: { width: 1 } } },
							],
						},
					},
				},
			],
		},
	};
	const topStruct = {
		Struct: {
			name: 'TopPkt',
			fields: [
				{ name: 'flag', ty: { Bits: { width: 1 } } },
				{ name: 'num', ty: { Int: { width: 8 } } },
				{ name: 'opt', ty: optStruct },
			],
		},
	};
	const header = {
		top: 'Top',
		signals: [{ id: 0, name: 'pkt', kind: 'Wire', width: 19, hw_type: topStruct }],
		hierarchy: { name: 'Top', module: 'Top', signals: [{ name: 'pkt', kind: 'Wire', signal: 0 }] },
	};
	// Cycle 0: flag=1, num=-12 (0xf4), opt=.Valid({ a: 42, b: 1 })
	const c0 = (1n | (0xf4n << 1n) | (1n << 9n) | (42n << 10n) | (1n << 18n)).toString(16);
	// Cycle 1: flag=0, num=-12 (0xf4) unchanged, opt=.Invalid with dirty payload bits (a=99, b=1)
	const c1 = (0n | (0xf4n << 1n) | (0n << 9n) | (99n << 10n) | (1n << 18n)).toString(16);
	// Cycle 2: flag=1, num=7, opt=.Valid({ a: -5 (0xfb), b: 0 })
	const c2 = (1n | (7n << 1n) | (1n << 9n) | (0xfbn << 10n) | (0n << 18n)).toString(16);
	const frames = [c0, c1, c2].map((hex, c) => ({ c, d: [[0, hex]] }));

	listeners.message({ data: { type: 'loadWave', header, frames, view: { expanded: ['pkt'] } } });
	// Expand pkt:opt so opt's children (a, b) are visible too.
	const optRow = get('sigList').children.find(r => r.children.some(c => c.textContent === 'opt'));
	assert.ok(optRow, 'expected opt row in sigList');
	drawCalls.length = 0;
	optRow.children[0].onclick({ stopPropagation() {} });

	const texts = drawCalls.filter(c => c.op === 'fillText').map(c => c.text);
	// Sibling-merged num=-12 appears once, followed by 7; opt shows .Valid, .Invalid, .Valid;
	// Union child a shows 42, — (never 99!), -5.
	assert.ok(texts.includes('-12'));
	assert.ok(texts.includes('7'));
	assert.ok(texts.includes('.Invalid'));
	assert.ok(texts.includes('42'));
	assert.ok(texts.includes('—'));
	assert.ok(texts.includes('-5'));
	assert.ok(!texts.includes('99'));

	// Verify 1-bit transition edges for flag (y=28+32=60, high=65) and opt.b (row 5: y=28+5*32=188, high=193).
	const edges = drawCalls.filter(c => c.op === 'fillRect' && c.w === 1.4);
	// flag transitions at c=1 (x=76) and c=2 (x=152); opt.b transitions at c=2 (x=152) from '—' to '0'.
	assert.deepEqual(
		edges.map(e => ({ x: e.x, y: e.y })),
		[
			{ x: 76, y: 65 },
			{ x: 152, y: 65 },
			{ x: 152, y: 193 },
		],
	);
});

test('paint renders exact 1-bit transitions across alignPipeline and subpixel zoom skips', () => {
	const host = createHost('viewer', { syncRaf: true });
	const { get, listeners, drawCalls } = host;
	get('timelineScroll').clientWidth = 600;

	const header = {
		top: 'Top',
		signals: [
			{
				id: 0,
				name: 'bit',
				kind: 'Wire',
				width: 1,
				hw_type: { Bits: { width: 1 } },
				timing: { kind: 'SingleCycle', offset: -1 },
			},
		],
		hierarchy: { name: 'Top', module: 'Top', signals: [{ name: 'bit', kind: 'Wire', signal: 0 }] },
	};
	const frames = ['0', '1', '0', '1', '1', '0'].map((v, c) => ({ c, d: [[0, v]] }));
	listeners.message({ data: { type: 'loadWave', header, frames } });

	const edgeXs = () => drawCalls.filter(c => c.op === 'fillRect' && c.w === 1.4).map(c => c.x);
	// alignPipeline off: transitions at c=1, 2, 3, 5
	assert.deepEqual(edgeXs(), [76, 152, 228, 380]);

	// alignPipeline on (offset=-1): c=0 missing ('·'), c=1 ('0') draws edge vs '·', c=2..4 toggle, c=5 stays '1'.
	drawCalls.length = 0;
	get('btnAlign').onclick();
	assert.deepEqual(edgeXs(), [76, 152, 228, 304]);

	// Subpixel zoom: 1000 toggling cycles in 200px width, with a wide constant run after a skip.
	get('btnAlign').onclick(); // turn off
	get('timelineScroll').clientWidth = 200;
	const denseFrames = [];
	for (let c = 0; c < 1000; c++) {
		const v = c < 20 ? String(c % 2) : c < 60 ? '0' : '1';
		denseFrames.push({ c, d: [[0, v]] });
	}
	listeners.message({ data: { type: 'loadWave', header, frames: denseFrames, view: { compact: true } } });
	drawCalls.length = 0;
	get('density').onchange(); // triggers layout() -> paint() at compact fit cellW = 0.2
	const skipMarkers = drawCalls.filter(c => c.op === 'fillRect' && c.w === 1 && c.alpha === 0.65);
	assert.ok(skipMarkers.length > 0);
	const alignedEdges = drawCalls.filter(c => c.op === 'fillRect' && c.w === 1.4);
	// Transition at c=60 (0 -> 1) has x = 60 * 0.2 = 12
	assert.ok(alignedEdges.some(e => Math.abs(e.x - 12) < 1e-6));
});
