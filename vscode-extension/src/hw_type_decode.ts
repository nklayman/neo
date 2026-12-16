export interface StructField {
	name: string;
	ty: HwType;
}

export interface EnumVariant {
	name: string;
	value: number;
}

export interface UnionVariant {
	name: string;
	tag: number;
	payload: HwType | null;
}

export type HwType =
	| 'Clock'
	| { Bits: { width: number } }
	| { Int: { width: number } }
	| { Enum: { name: string; width: number; variants: EnumVariant[] } }
	| { Struct: { name: string; fields: StructField[] } }
	| { Tuple: { elements: HwType[] } }
	| { Union: { name: string; tag_width: number; data_width: number; variants: UnionVariant[] } }
	| { Array: { element: HwType; length: number } };

export interface NeoWaveClock {
	id: number;
	name: string;
	reset?: string | null;
}

export interface NeoWaveTiming {
	kind: 'Constant' | 'SingleCycle' | 'Dynamic' | string;
	trigger?: number;
	offset?: number;
	clock?: number;
}

export interface NeoWaveSignal {
	id: number;
	name: string;
	kind: string;
	width: number;
	hw_type: HwType;
	timing?: NeoWaveTiming;
}

export interface NeoWaveLoc {
	file: string;
	line: number;
	col: number;
}

export interface NeoWaveScopeSignal {
	name: string;
	kind: string;
	signal: number;
}

export interface NeoWaveScope {
	name: string;
	module: string;
	source_module?: string;
	loc?: NeoWaveLoc;
	signals?: NeoWaveScopeSignal[];
	children?: NeoWaveScope[];
}

export interface NeoWaveHeader {
	format: string;
	version: number;
	top: string;
	fused: boolean;
	clocks: NeoWaveClock[];
	signals: NeoWaveSignal[];
	hierarchy: NeoWaveScope;
}

export interface NeoWaveFrame {
	c: number;
	clk?: string;
	rst?: boolean;
	d: [number, string][];
}

export interface ParsedNeoWave {
	header: NeoWaveHeader;
	frames: NeoWaveFrame[];
}

export type RadixMode = 'auto' | 'dec' | 'hex' | 'bin';

export interface DecodedChild {
	label: string;
	hwType: HwType;
	value: DecodedValue;
}

export interface DecodedValue {
	kind: 'bits' | 'int' | 'enum' | 'struct' | 'tuple' | 'union' | 'array' | 'clock';
	summary: string;
	rawHex: string;
	width: number;
	variantName?: string;
	isBubble?: boolean;
	tagIndex?: number;
	children?: DecodedChild[];
}

export function hwTypeWidth(ty: HwType): number {
	if (ty === 'Clock') {
		return 1;
	}
	if ('Bits' in ty) {
		return ty.Bits.width;
	}
	if ('Int' in ty) {
		return ty.Int.width;
	}
	if ('Enum' in ty) {
		return ty.Enum.width;
	}
	if ('Struct' in ty) {
		return ty.Struct.fields.reduce((acc, f) => acc + hwTypeWidth(f.ty), 0);
	}
	if ('Tuple' in ty) {
		return ty.Tuple.elements.reduce((acc, e) => acc + hwTypeWidth(e), 0);
	}
	if ('Union' in ty) {
		return ty.Union.tag_width + ty.Union.data_width;
	}
	if ('Array' in ty) {
		return hwTypeWidth(ty.Array.element) * ty.Array.length;
	}
	return 0;
}

export function hexToBigInt(hex: string): bigint {
	const cleaned = hex.trim().replace(/^0[xX]/, '').replace(/_/g, '');
	if (cleaned.length === 0) {
		return 0n;
	}
	return BigInt('0x' + cleaned);
}

export function maskBits(v: bigint, width: number): bigint {
	if (width <= 0) {
		return 0n;
	}
	const mask = (1n << BigInt(width)) - 1n;
	return v & mask;
}

export function sliceBigInt(v: bigint, lo: number, width: number): bigint {
	if (width <= 0) {
		return 0n;
	}
	return maskBits(v >> BigInt(lo), width);
}

export function bigIntToSigned(v: bigint, width: number): bigint {
	if (width <= 0) {
		return 0n;
	}
	const masked = maskBits(v, width);
	const signBit = 1n << BigInt(width - 1);
	if ((masked & signBit) !== 0n) {
		return masked - (1n << BigInt(width));
	}
	return masked;
}

export function bigIntToBin(v: bigint, width: number): string {
	if (width <= 0) {
		return '0';
	}
	const masked = maskBits(v, width);
	const raw = masked.toString(2);
	return raw.length >= width ? raw.slice(raw.length - width) : raw.padStart(width, '0');
}

export function bigIntToHex(v: bigint, width: number): string {
	const masked = maskBits(v, width);
	return masked.toString(16);
}

/**
 * Whether `hwType` is the built-in `Option(T)`. Its `.Invalid` is the only variant the language
 * defines as "no value", so it is the only one shown as a bubble. Same rule as `as_neo_option` in
 * `crates/neo-sim/src/rust_bindgen.rs`: a user-defined union can also be named `Option`.
 */
function isOptionType(hwType: HwType): boolean {
	if (typeof hwType === 'string' || !('Union' in hwType)) {
		return false;
	}
	const { name, tag_width, variants } = hwType.Union;
	return (
		name === 'Option' &&
		tag_width === 1 &&
		variants.length === 2 &&
		variants[0].name === 'Invalid' &&
		variants[0].tag === 0 &&
		!variants[0].payload &&
		variants[1].name === 'Valid' &&
		variants[1].tag === 1 &&
		Boolean(variants[1].payload)
	);
}

function formatScalarBits(v: bigint, width: number, radix: RadixMode): string {
	if (width === 1) {
		return v === 0n ? '0' : '1';
	}
	if (radix === 'bin') {
		return '0b' + bigIntToBin(v, width);
	}
	if (radix === 'dec') {
		return v.toString(10);
	}
	if (radix === 'hex' || width > 8) {
		const digits = Math.max(1, Math.ceil(width / 4));
		return '0x' + v.toString(16).padStart(digits, '0');
	}
	return v.toString(10);
}

function formatScalarInt(v: bigint, width: number, radix: RadixMode): string {
	if (radix === 'hex') {
		const digits = Math.max(1, Math.ceil(width / 4));
		return '0x' + v.toString(16).padStart(digits, '0');
	}
	if (radix === 'bin') {
		return '0b' + bigIntToBin(v, width);
	}
	return bigIntToSigned(v, width).toString(10);
}

export function decodeHwBigInt(v: bigint, hwType: HwType, radix: RadixMode = 'auto'): DecodedValue {
	const width = hwTypeWidth(hwType);
	const masked = maskBits(v, width);
	const rawHex = masked.toString(16);

	if (hwType === 'Clock') {
		return { kind: 'clock', summary: masked === 0n ? '0' : '1', rawHex, width: 1 };
	}

	if ('Bits' in hwType) {
		return {
			kind: 'bits',
			summary: formatScalarBits(masked, width, radix),
			rawHex,
			width,
		};
	}

	if ('Int' in hwType) {
		return {
			kind: 'int',
			summary: formatScalarInt(masked, width, radix),
			rawHex,
			width,
		};
	}

	if ('Enum' in hwType) {
		const num = Number(masked);
		const match = hwType.Enum.variants.find((vr) => vr.value === num);
		if (match) {
			return {
				kind: 'enum',
				summary: `.${match.name}`,
				rawHex,
				width,
				variantName: match.name,
				tagIndex: hwType.Enum.variants.indexOf(match),
			};
		}
		return {
			kind: 'enum',
			summary: `${hwType.Enum.name}(${formatScalarBits(masked, width, radix)})`,
			rawHex,
			width,
		};
	}

	if ('Struct' in hwType) {
		let lo = 0;
		const children: DecodedChild[] = [];
		for (const field of hwType.Struct.fields) {
			const fw = hwTypeWidth(field.ty);
			const fv = sliceBigInt(masked, lo, fw);
			lo += fw;
			children.push({
				label: field.name,
				hwType: field.ty,
				value: decodeHwBigInt(fv, field.ty, radix),
			});
		}
		const summary = `{ ${children.map((c) => `${c.label}: ${c.value.summary}`).join(', ')} }`;
		return { kind: 'struct', summary, rawHex, width, children };
	}

	if ('Tuple' in hwType) {
		let lo = 0;
		const children: DecodedChild[] = [];
		for (let i = 0; i < hwType.Tuple.elements.length; i++) {
			const elemTy = hwType.Tuple.elements[i];
			const ew = hwTypeWidth(elemTy);
			const ev = sliceBigInt(masked, lo, ew);
			lo += ew;
			children.push({
				label: `.${i}`,
				hwType: elemTy,
				value: decodeHwBigInt(ev, elemTy, radix),
			});
		}
		const summary = `(${children.map((c) => c.value.summary).join(', ')})`;
		return { kind: 'tuple', summary, rawHex, width, children };
	}

	if ('Array' in hwType) {
		const ew = hwTypeWidth(hwType.Array.element);
		const children: DecodedChild[] = [];
		for (let i = 0; i < hwType.Array.length; i++) {
			const ev = sliceBigInt(masked, i * ew, ew);
			children.push({
				label: `[${i}]`,
				hwType: hwType.Array.element,
				value: decodeHwBigInt(ev, hwType.Array.element, radix),
			});
		}
		const preview =
			children.length <= 6
				? children.map((c) => c.value.summary).join(', ')
				: `${children.slice(0, 4).map((c) => c.value.summary).join(', ')}, … (${children.length})`;
		return { kind: 'array', summary: `[${preview}]`, rawHex, width, children };
	}

	if ('Union' in hwType) {
		const { tag_width, variants } = hwType.Union;
		const tagVal = Number(sliceBigInt(masked, 0, tag_width));
		const vIdx = variants.findIndex((vr) => vr.tag === tagVal);
		const variant = vIdx >= 0 ? variants[vIdx] : undefined;
		if (!variant) {
			return {
				kind: 'union',
				summary: `?tag(${tagVal})`,
				rawHex,
				width,
				tagIndex: tagVal,
			};
		}
		if (!variant.payload) {
			// Intentionally hide dead/stale payload bits on empty variants (e.g. Option.Invalid)!
			return {
				kind: 'union',
				summary: `.${variant.name}`,
				rawHex,
				width,
				variantName: variant.name,
				isBubble: isOptionType(hwType),
				tagIndex: vIdx,
				children: [],
			};
		}
		const pw = hwTypeWidth(variant.payload);
		const pv = sliceBigInt(masked, tag_width, pw);
		const decodedPayload = decodeHwBigInt(pv, variant.payload, radix);
		// If payload is a Struct, hoist its fields as children under the union for ergonomic expansion!
		const children: DecodedChild[] =
			decodedPayload.children && decodedPayload.children.length > 0
				? decodedPayload.children
				: [{ label: 'payload', hwType: variant.payload, value: decodedPayload }];
		return {
			kind: 'union',
			summary: `.${variant.name}(${decodedPayload.summary})`,
			rawHex,
			width,
			variantName: variant.name,
			isBubble: false,
			tagIndex: vIdx,
			children,
		};
	}

	return { kind: 'bits', summary: '0x' + rawHex, rawHex, width };
}

export function decodeHwValue(hex: string, hwType: HwType, radix: RadixMode = 'auto'): DecodedValue {
	return decodeHwBigInt(hexToBigInt(hex), hwType, radix);
}

/** Parses a user-entered scalar string (decimal, signed decimal, 0x hex, or 0b binary) to BigInt. */
export function parseScalarInput(raw: string): bigint {
	const s = raw.trim().replace(/_/g, '');
	if (s.length === 0) {
		return 0n;
	}
	if (s.startsWith('-')) {
		return -parseScalarInput(s.slice(1));
	}
	if (s.startsWith('0x') || s.startsWith('0X')) {
		return BigInt('0x' + (s.slice(2) || '0'));
	}
	if (s.startsWith('0b') || s.startsWith('0B')) {
		return BigInt('0b' + (s.slice(2) || '0'));
	}
	return BigInt(s);
}

/**
 * Encodes a structured JS value into a minimal lowercase hex string packed according to `hwType`.
 * Supports scalars (string | number | bigint), enums (variant name or number), structs (record),
 * tuples/arrays (array), and tagged unions (`{ variant: string, payload?: unknown }`).
 */
export function encodeHwValue(input: unknown, hwType: HwType): string {
	const v = encodeHwBigInt(input, hwType);
	return bigIntToHex(v, hwTypeWidth(hwType));
}

export function encodeHwBigInt(input: unknown, hwType: HwType): bigint {
	const width = hwTypeWidth(hwType);
	if (hwType === 'Clock' || 'Bits' in hwType || 'Int' in hwType) {
		if (typeof input === 'bigint') {
			return maskBits(input, width);
		}
		if (typeof input === 'number') {
			return maskBits(BigInt(Math.trunc(input)), width);
		}
		if (typeof input === 'boolean') {
			return input ? 1n : 0n;
		}
		if (typeof input === 'string') {
			return maskBits(parseScalarInput(input), width);
		}
		return 0n;
	}

	if ('Enum' in hwType) {
		if (typeof input === 'string') {
			const clean = input.trim().replace(/^\./, '');
			const match = hwType.Enum.variants.find((vr) => vr.name === clean);
			if (match) {
				return maskBits(BigInt(match.value), width);
			}
			return maskBits(parseScalarInput(clean), width);
		}
		if (typeof input === 'number' || typeof input === 'bigint') {
			return maskBits(BigInt(input), width);
		}
		return 0n;
	}

	if ('Struct' in hwType) {
		const rec = (typeof input === 'object' && input !== null ? input : {}) as Record<string, unknown>;
		let lo = 0;
		let acc = 0n;
		for (const field of hwType.Struct.fields) {
			const fw = hwTypeWidth(field.ty);
			const fv = encodeHwBigInt(rec[field.name], field.ty);
			acc |= maskBits(fv, fw) << BigInt(lo);
			lo += fw;
		}
		return maskBits(acc, width);
	}

	if ('Tuple' in hwType) {
		const arr = Array.isArray(input) ? input : [];
		let lo = 0;
		let acc = 0n;
		for (let i = 0; i < hwType.Tuple.elements.length; i++) {
			const elemTy = hwType.Tuple.elements[i];
			const ew = hwTypeWidth(elemTy);
			const ev = encodeHwBigInt(arr[i], elemTy);
			acc |= maskBits(ev, ew) << BigInt(lo);
			lo += ew;
		}
		return maskBits(acc, width);
	}

	if ('Array' in hwType) {
		const arr = Array.isArray(input) ? input : [];
		const ew = hwTypeWidth(hwType.Array.element);
		let acc = 0n;
		for (let i = 0; i < hwType.Array.length; i++) {
			const ev = encodeHwBigInt(arr[i], hwType.Array.element);
			acc |= maskBits(ev, ew) << BigInt(i * ew);
		}
		return maskBits(acc, width);
	}

	if ('Union' in hwType) {
		const { tag_width, variants } = hwType.Union;
		const obj = (typeof input === 'object' && input !== null ? input : {}) as {
			variant?: string;
			tag?: number;
			payload?: unknown;
		};
		let variant: UnionVariant | undefined;
		if (typeof obj.variant === 'string') {
			const clean = obj.variant.trim().replace(/^\./, '');
			variant = variants.find((vr) => vr.name === clean);
		} else if (typeof obj.tag === 'number') {
			variant = variants.find((vr) => vr.tag === obj.tag);
		} else if (typeof input === 'string') {
			const clean = input.trim().replace(/^\./, '');
			variant = variants.find((vr) => vr.name === clean);
		}
		if (!variant) {
			variant = variants[0];
		}
		if (!variant) {
			return 0n;
		}
		let acc = maskBits(BigInt(variant.tag), tag_width);
		if (variant.payload) {
			const pw = hwTypeWidth(variant.payload);
			const pv = encodeHwBigInt(obj.payload, variant.payload);
			acc |= maskBits(pv, pw) << BigInt(tag_width);
		}
		return maskBits(acc, width);
	}

	return 0n;
}

function validateScope(scope: NeoWaveScope, numSignals: number): void {
	for (const ssig of scope.signals ?? []) {
		if (!Number.isInteger(ssig.signal) || ssig.signal < 0 || ssig.signal >= numSignals) {
			throw new Error(
				`Invalid .neowave hierarchy: signal "${ssig.name}" in scope "${scope.name}" references out-of-range signal id ${String(ssig.signal)}`,
			);
		}
	}
	for (const child of scope.children ?? []) {
		validateScope(child, numSignals);
	}
}

export function parseNeoWave(text: string): ParsedNeoWave {
	const lines = text
		.split(/\r?\n/)
		.map((l) => l.trim())
		.filter((l) => l.length > 0);
	if (lines.length === 0) {
		throw new Error('Empty .neowave file');
	}
	const header = JSON.parse(lines[0]) as NeoWaveHeader;
	if (!header || typeof header !== 'object') {
		throw new Error('Invalid .neowave header');
	}
	if (header.format !== 'neowave') {
		throw new Error(`Unexpected waveform format "${header.format}" (expected "neowave")`);
	}
	if (header.version !== 1) {
		throw new Error(`Unsupported .neowave version ${String(header.version)} (expected 1)`);
	}
	if (!header.hierarchy) {
		throw new Error('Missing required "hierarchy" field in .neowave header');
	}
	if (!Array.isArray(header.signals)) {
		throw new Error('Missing or invalid "signals" array in .neowave header');
	}
	validateScope(header.hierarchy, header.signals.length);
	const frames: NeoWaveFrame[] = [];
	for (let i = 1; i < lines.length; i++) {
		frames.push(JSON.parse(lines[i]) as NeoWaveFrame);
	}
	return { header, frames };
}

/** Expands delta-compressed frames into a per-cycle dense array of hex strings `timeline[cycleIdx][sigId]`. */
export function buildFullTimeline(parsed: ParsedNeoWave): string[][] {
	const nSigs = parsed.header.signals.length;
	const cur = new Array<string>(nSigs).fill('0');
	const out: string[][] = [];
	for (const frame of parsed.frames) {
		for (const [sid, hex] of frame.d) {
			if (sid >= 0 && sid < nSigs) {
				cur[sid] = hex;
			}
		}
		out.push([...cur]);
	}
	return out;
}

export function vcdId(idx: number): string {
	let n = idx;
	const chars: string[] = [];
	while (true) {
		chars.push(String.fromCharCode(33 + (n % 94)));
		n = Math.floor(n / 94);
		if (n === 0) {
			break;
		}
		n -= 1;
	}
	return chars.join('');
}

export function neowaveToVcd(parsed: ParsedNeoWave): string {
	const lines: string[] = [
		'$version neo-sim neowave->vcd $end',
		'$timescale 1ns $end',
	];
	const codes = parsed.header.signals.map((_, i) => vcdId(i));
	const emitScope = (scope: NeoWaveScope): void => {
		lines.push(`$scope module ${scope.name} $end`);
		for (const ssig of scope.signals ?? []) {
			const sig = parsed.header.signals[ssig.signal];
			if (!sig) {
				continue;
			}
			const kind = ssig.kind === 'Reg' ? 'reg' : 'wire';
			const vcdWidth = Math.max(1, sig.width);
			lines.push(`$var ${kind} ${vcdWidth} ${codes[ssig.signal]} ${ssig.name} $end`);
		}
		for (const child of scope.children ?? []) {
			emitScope(child);
		}
		lines.push('$upscope $end');
	};
	emitScope(parsed.header.hierarchy);
	lines.push('$enddefinitions $end');

	const curBin = parsed.header.signals.map((s) => '0'.repeat(Math.max(1, s.width)));
	for (let fi = 0; fi < parsed.frames.length; fi++) {
		const frame = parsed.frames[fi];
		lines.push(`#${frame.c * 10}`);
		if (fi === 0) {
			lines.push('$dumpvars');
			for (const [sid, hex] of frame.d) {
				const sig = parsed.header.signals[sid];
				if (sig) {
					curBin[sid] = bigIntToBin(hexToBigInt(hex), sig.width);
				}
			}
			for (let sid = 0; sid < parsed.header.signals.length; sid++) {
				const sig = parsed.header.signals[sid];
				lines.push(sig.width <= 1 ? `${curBin[sid]}${codes[sid]}` : `b${curBin[sid]} ${codes[sid]}`);
			}
			lines.push('$end');
		} else {
			for (const [sid, hex] of frame.d) {
				const sig = parsed.header.signals[sid];
				if (!sig) {
					continue;
				}
				const bin = bigIntToBin(hexToBigInt(hex), sig.width);
				if (bin !== curBin[sid]) {
					curBin[sid] = bin;
					lines.push(sig.width <= 1 ? `${bin}${codes[sid]}` : `b${bin} ${codes[sid]}`);
				}
			}
		}
	}
	return lines.join('\n') + '\n';
}
