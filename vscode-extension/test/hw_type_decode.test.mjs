import test from 'node:test';
import assert from 'node:assert/strict';

import {
	buildFullTimeline,
	decodeHwValue,
	encodeHwValue,
	hwTypeWidth,
	neowaveToVcd,
	parseNeoWave,
} from '../out/hw_type_decode.js';

const opEnum = {
	Enum: {
		name: 'AluOp',
		width: 2,
		variants: [
			{ name: 'Add', value: 0 },
			{ name: 'Sub', value: 1 },
			{ name: 'Xor', value: 2 },
			{ name: 'And', value: 3 },
		],
	},
};

const reqStruct = {
	Struct: {
		name: 'AluReq',
		fields: [
			{ name: 'op', ty: opEnum },
			{ name: 'a', ty: { Int: { width: 8 } } },
			{ name: 'b', ty: { Int: { width: 8 } } },
		],
	},
};

const optReqUnion = {
	Union: {
		name: 'Option',
		tag_width: 1,
		data_width: 18,
		variants: [
			{ name: 'Invalid', tag: 0, payload: null },
			{ name: 'Valid', tag: 1, payload: reqStruct },
		],
	},
};

test('decodeHwValue sign-extends Int and formats Bits across radices', () => {
	assert.equal(decodeHwValue('f4', { Int: { width: 8 } }, 'auto').summary, '-12');
	assert.equal(decodeHwValue('7f', { Int: { width: 8 } }, 'auto').summary, '127');
	assert.equal(decodeHwValue('f4', { Int: { width: 8 } }, 'hex').summary, '0xf4');
	assert.equal(decodeHwValue('a', { Bits: { width: 4 } }, 'bin').summary, '0b1010');
	assert.equal(decodeHwValue('1', { Bits: { width: 1 } }, 'auto').summary, '1');
});

test('decodeHwValue and encodeHwValue round-trip Option(Struct) and hide dead payload on Invalid', () => {
	assert.equal(hwTypeWidth(optReqUnion), 19);

	// Encode .Valid({ op: .Sub, a: -12, b: 42 })
	const hex = encodeHwValue(
		{ variant: 'Valid', payload: { op: 'Sub', a: '-12', b: '42' } },
		optReqUnion,
	);
	const dec = decodeHwValue(hex, optReqUnion, 'auto');
	assert.equal(dec.kind, 'union');
	assert.equal(dec.variantName, 'Valid');
	assert.equal(dec.isBubble, false);
	assert.equal(dec.summary, '.Valid({ op: .Sub, a: -12, b: 42 })');
	assert.equal(dec.children?.length, 3);
	assert.equal(dec.children?.[0].label, 'op');
	assert.equal(dec.children?.[0].value.summary, '.Sub');
	assert.equal(dec.children?.[1].value.summary, '-12');
	assert.equal(dec.children?.[2].value.summary, '42');

	// Now set tag = 0 (Invalid) while leaving garbage non-zero payload bits in MSBs!
	const dirtyInvalidHex = ((BigInt('0x' + hex) & ~1n)).toString(16);
	assert.notEqual(dirtyInvalidHex, '0');
	const decInv = decodeHwValue(dirtyInvalidHex, optReqUnion, 'auto');
	assert.equal(decInv.variantName, 'Invalid');
	assert.equal(decInv.isBubble, true);
	assert.equal(decInv.summary, '.Invalid');
	assert.deepEqual(decInv.children, []);
});

test('only the built-in Option.Invalid is a bubble', () => {
	const isBubble = (name, empty, other) =>
		decodeHwValue('0', {
			Union: {
				name,
				tag_width: 1,
				data_width: 4,
				variants: [
					{ name: empty, tag: 0, payload: null },
					{ name: other, tag: 1, payload: { Bits: { width: 4 } } },
				],
			},
		}).isBubble;
	assert.equal(isBubble('Option', 'Invalid', 'Valid'), true);
	assert.equal(isBubble('Packet', 'Idle', 'Cmd'), false);
	assert.equal(isBubble('Packet', 'Invalid', 'Valid'), false);
	assert.equal(isBubble('Option', 'Invalid', 'Other'), false); // user-defined `Option`
});

test('handles >128-bit composite values losslessly via BigInt', () => {
	const wideArray = { Array: { element: { Bits: { width: 64 } }, length: 3 } };
	assert.equal(hwTypeWidth(wideArray), 192);
	const hex = encodeHwValue(['0xdeadbeef00000001', '0x123456789abcdef0', '0xffffffffffffffff'], wideArray);
	const dec = decodeHwValue(hex, wideArray, 'hex');
	assert.equal(dec.children?.length, 3);
	assert.equal(dec.children?.[0].value.summary, '0xdeadbeef00000001');
	assert.equal(dec.children?.[1].value.summary, '0x123456789abcdef0');
	assert.equal(dec.children?.[2].value.summary, '0xffffffffffffffff');
});

test('parseNeoWave, buildFullTimeline, and hierarchical neowaveToVcd', () => {
	const sample = [
		JSON.stringify({
			format: 'neowave',
			version: 1,
			top: 'Top',
			fused: false,
			clocks: [{ id: 0, name: 'clk', reset: 'rst' }],
			signals: [
				{
					id: 0,
					name: 'req',
					kind: 'PortInput',
					width: 19,
					hw_type: optReqUnion,
					timing: { kind: 'SingleCycle', trigger: 0, offset: 0, clock: 0 },
				},
				{
					id: 1,
					name: 'res',
					kind: 'PortOutput',
					width: 8,
					hw_type: { Int: { width: 8 } },
					timing: { kind: 'SingleCycle', trigger: 0, offset: 2, clock: 0 },
				},
				{
					id: 2,
					name: 'alu.s1',
					kind: 'Reg',
					width: 8,
					hw_type: { Int: { width: 8 } },
					timing: { kind: 'SingleCycle', trigger: 0, offset: 1, clock: 0 },
				},
			],
			hierarchy: {
				name: 'Top',
				module: 'Top',
				signals: [
					{ name: 'req', kind: 'PortInput', signal: 0 },
					{ name: 'res', kind: 'PortOutput', signal: 1 },
				],
				children: [
					{
						name: 'alu',
						module: 'AluPipe_8',
						source_module: 'AluPipe',
						signals: [
							{ name: 'req', kind: 'PortInput', signal: 0 },
							{ name: 'res', kind: 'PortOutput', signal: 1 },
							{ name: 's1', kind: 'Reg', signal: 2 },
						],
						children: [],
					},
				],
			},
		}),
		JSON.stringify({ c: 0, d: [[0, '0'], [1, '0'], [2, '0']] }),
		JSON.stringify({ c: 1, clk: 'clk', d: [[0, encodeHwValue({ variant: 'Valid', payload: { op: 'Add', a: '10', b: '-3' } }, optReqUnion)]] }),
		JSON.stringify({ c: 2, clk: 'clk', d: [[0, '0'], [2, '7']] }),
		JSON.stringify({ c: 3, clk: 'clk', d: [[1, '7']] }),
	].join('\n');

	const parsed = parseNeoWave(sample);
	assert.equal(parsed.header.top, 'Top');
	assert.equal(parsed.header.hierarchy.children?.length, 1);
	assert.equal(parsed.header.hierarchy.children?.[0].name, 'alu');
	assert.equal(parsed.header.hierarchy.children?.[0].source_module, 'AluPipe');
	assert.equal(parsed.frames.length, 4);

	const tl = buildFullTimeline(parsed);
	assert.equal(decodeHwValue(tl[1][0], optReqUnion).summary, '.Valid({ op: .Add, a: 10, b: -3 })');
	assert.equal(decodeHwValue(tl[2][0], optReqUnion).summary, '.Invalid');
	assert.equal(decodeHwValue(tl[2][2], parsed.header.signals[2].hw_type).summary, '7');
	assert.equal(decodeHwValue(tl[3][1], parsed.header.signals[1].hw_type).summary, '7');

	const vcd = neowaveToVcd(parsed);
	assert.ok(vcd.includes('$scope module Top $end\n$var wire 19 ! req $end\n$var wire 8 " res $end\n$scope module alu $end\n$var wire 19 ! req $end\n$var wire 8 " res $end\n$var reg 8 # s1 $end\n$upscope $end\n$upscope $end'));
	assert.ok(vcd.includes('#30\nb00000111 "'));
});

test('parseNeoWave rejects missing hierarchy or out-of-range hierarchy signal id', () => {
	const missingHier = JSON.stringify({
		format: 'neowave',
		version: 1,
		top: 'Top',
		fused: false,
		clocks: [],
		signals: [],
	});
	assert.throws(() => parseNeoWave(missingHier), /hierarchy/);

	const badRef = JSON.stringify({
		format: 'neowave',
		version: 1,
		top: 'Top',
		fused: false,
		clocks: [],
		signals: [],
		hierarchy: {
			name: 'Top',
			module: 'Top',
			signals: [{ name: 'x', kind: 'Wire', signal: 0 }],
		},
	});
	assert.throws(() => parseNeoWave(badRef), /out-of-range/);
});

test('parseNeoWave rejects missing or non-array signals field', () => {
	const missingSignals = JSON.stringify({
		format: 'neowave',
		version: 1,
		top: 'Top',
		fused: false,
		clocks: [],
		hierarchy: { name: 'Top', module: 'Top', signals: [] },
	});
	assert.throws(() => parseNeoWave(missingSignals), /signals/);

	const nullSignals = JSON.stringify({
		format: 'neowave',
		version: 1,
		top: 'Top',
		fused: false,
		clocks: [],
		signals: null,
		hierarchy: { name: 'Top', module: 'Top', signals: [] },
	});
	assert.throws(() => parseNeoWave(nullSignals), /signals/);
});

test('neowaveToVcd clamps 0-width signals consistently to 1-bit scalar', () => {
	const vcd = neowaveToVcd({
		header: {
			format: 'neowave',
			version: 1,
			top: 'Top',
			fused: false,
			clocks: [],
			signals: [
				{
					id: 0,
					name: 'unit_sig',
					kind: 'Wire',
					width: 0,
					hw_type: { Tuple: { elements: [] } },
				},
			],
			hierarchy: {
				name: 'Top',
				module: 'Top',
				signals: [{ name: 'unit_sig', kind: 'Wire', signal: 0 }],
			},
		},
		frames: [{ c: 0, d: [[0, '0']] }],
	});
	assert.ok(vcd.includes('$var wire 1 ! unit_sig $end'));
	assert.ok(!vcd.includes('$var wire 0 '));
	assert.ok(vcd.includes('$dumpvars\n0!\n$end'));
});
