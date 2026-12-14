export interface StructField {
  name: string
  ty: HwType
}

export interface EnumVariant {
  name: string
  value: number
}

export interface UnionVariant {
  name: string
  tag: number
  payload: HwType | null
}

export type HwType =
  | 'Clock'
  | { Bits: { width: number } }
  | { Int: { width: number } }
  | { Enum: { name: string; width: number; variants: EnumVariant[] } }
  | { Struct: { name: string; fields: StructField[] } }
  | { Tuple: { elements: HwType[] } }
  | { Union: { name: string; tag_width: number; data_width: number; variants: UnionVariant[] } }
  | { Array: { element: HwType; length: number } }

export interface NeoWaveTiming {
  kind: 'Constant' | 'SingleCycle' | 'Dynamic' | string
  trigger?: number
  offset?: number
  clock?: number
}

export interface NeoWaveSignal {
  id: number
  name: string
  kind: string
  width: number
  hw_type: HwType
  timing?: NeoWaveTiming
}

export interface NeoWaveLoc {
  file: string
  line: number
  col: number
}

export interface NeoWaveScopeSignal {
  name: string
  kind: string
  signal: number
}

export interface NeoWaveScope {
  name: string
  module: string
  source_module?: string
  loc?: NeoWaveLoc
  signals?: NeoWaveScopeSignal[]
  children?: NeoWaveScope[]
}

export interface NeoWaveHeader {
  format: string
  version: number
  top: string
  fused: boolean
  clocks: { id: number; name: string; reset?: string | null }[]
  signals: NeoWaveSignal[]
  hierarchy: NeoWaveScope
}

export interface NeoWaveFrame {
  c: number
  clk?: string
  rst?: boolean
  d: [number, string][]
}

export interface ParsedNeoWave {
  header: NeoWaveHeader
  frames: NeoWaveFrame[]
}

export type RadixMode = 'auto' | 'dec' | 'hex' | 'bin'

export interface DecodedChild {
  label: string
  hwType: HwType
  value: DecodedValue
}

export interface DecodedValue {
  kind: 'bits' | 'int' | 'enum' | 'struct' | 'tuple' | 'union' | 'array' | 'clock'
  summary: string
  rawHex: string
  width: number
  variantName?: string
  isBubble?: boolean
  tagIndex?: number
  missing?: boolean
  children?: DecodedChild[]
}

export function hwTypeWidth(ty: HwType): number {
  if (ty === 'Clock') return 1
  if ('Bits' in ty) return ty.Bits.width
  if ('Int' in ty) return ty.Int.width
  if ('Enum' in ty) return ty.Enum.width
  if ('Struct' in ty) return ty.Struct.fields.reduce((a, f) => a + hwTypeWidth(f.ty), 0)
  if ('Tuple' in ty) return ty.Tuple.elements.reduce((a, e) => a + hwTypeWidth(e), 0)
  if ('Union' in ty) return ty.Union.tag_width + ty.Union.data_width
  if ('Array' in ty) return hwTypeWidth(ty.Array.element) * ty.Array.length
  return 0
}

export function shortTypeName(ty: HwType): string {
  if (ty === 'Clock') return 'Clock'
  if ('Bits' in ty) return `Bits(${ty.Bits.width})`
  if ('Int' in ty) return `Int(${ty.Int.width})`
  if ('Enum' in ty) return ty.Enum.name
  if ('Struct' in ty) return ty.Struct.name
  if ('Union' in ty) return ty.Union.name
  if ('Tuple' in ty) return `(${ty.Tuple.elements.map(shortTypeName).join(', ')})`
  if ('Array' in ty) return `Array(${shortTypeName(ty.Array.element)}, ${ty.Array.length})`
  return '?'
}

export function isExpandableType(ty: HwType): boolean {
  if (ty === 'Clock') return false
  return 'Struct' in ty || 'Tuple' in ty || 'Array' in ty || 'Union' in ty
}

export function getSchemaChildren(ty: HwType): { key: string; label: string; hwType: HwType }[] {
  if (ty === 'Clock') return []
  if ('Struct' in ty) {
    return ty.Struct.fields.map((f) => ({ key: f.name, label: f.name, hwType: f.ty }))
  }
  if ('Tuple' in ty) {
    return ty.Tuple.elements.map((e, i) => ({ key: `.${i}`, label: `.${i}`, hwType: e }))
  }
  if ('Array' in ty) {
    return Array.from({ length: Math.min(ty.Array.length, 16) }, (_, i) => ({
      key: `[${i}]`,
      label: `[${i}]`,
      hwType: ty.Array.element,
    }))
  }
  if ('Union' in ty) {
    const withPayload = ty.Union.variants.find((v) => v.payload)
    if (!withPayload || !withPayload.payload) return []
    if (typeof withPayload.payload !== 'string' && 'Struct' in withPayload.payload) {
      return withPayload.payload.Struct.fields.map((f) => ({
        key: f.name,
        label: f.name,
        hwType: f.ty,
      }))
    }
    return [{ key: 'payload', label: 'payload', hwType: withPayload.payload }]
  }
  return []
}

function hexToBigInt(hex: string): bigint {
  const s = hex.trim().replace(/^0[xX]/, '').replace(/_/g, '')
  return s.length ? BigInt('0x' + s) : 0n
}

function maskBits(v: bigint, width: number): bigint {
  return width <= 0 ? 0n : v & ((1n << BigInt(width)) - 1n)
}

function sliceBigInt(v: bigint, lo: number, width: number): bigint {
  return width <= 0 ? 0n : maskBits(v >> BigInt(lo), width)
}

function toSigned(v: bigint, width: number): bigint {
  if (width <= 0) return 0n
  const m = maskBits(v, width)
  const signBit = 1n << BigInt(width - 1)
  return (m & signBit) !== 0n ? m - (1n << BigInt(width)) : m
}

function toBin(v: bigint, width: number): string {
  const raw = maskBits(v, width).toString(2)
  return raw.length >= width ? raw.slice(raw.length - width) : raw.padStart(width, '0')
}

// Keep in step with isOptionType in vscode-extension/src/hw_type_decode.ts
function isOptionType(ty: HwType): boolean {
  if (typeof ty === 'string' || !('Union' in ty)) return false
  const u = ty.Union
  return u.name === 'Option' && u.tag_width === 1 && u.variants.length === 2 &&
    u.variants[0].name === 'Invalid' && u.variants[0].tag === 0 && !u.variants[0].payload &&
    u.variants[1].name === 'Valid' && u.variants[1].tag === 1 && Boolean(u.variants[1].payload)
}

function fmtBits(v: bigint, width: number, radix: RadixMode): string {
  if (width === 1) return v === 0n ? '0' : '1'
  if (radix === 'bin') return '0b' + toBin(v, width)
  if (radix === 'dec') return v.toString(10)
  if (radix === 'hex' || width > 8) {
    return '0x' + v.toString(16).padStart(Math.max(1, Math.ceil(width / 4)), '0')
  }
  return v.toString(10)
}

function fmtInt(v: bigint, width: number, radix: RadixMode): string {
  if (radix === 'hex') return '0x' + v.toString(16).padStart(Math.max(1, Math.ceil(width / 4)), '0')
  if (radix === 'bin') return '0b' + toBin(v, width)
  return toSigned(v, width).toString(10)
}

export function decodeHwBigInt(v: bigint, ty: HwType, radix: RadixMode = 'auto'): DecodedValue {
  const width = hwTypeWidth(ty)
  const masked = maskBits(v, width)
  const rawHex = masked.toString(16)

  if (ty === 'Clock') return { kind: 'clock', summary: masked ? '1' : '0', rawHex, width: 1 }
  if ('Bits' in ty) return { kind: 'bits', summary: fmtBits(masked, width, radix), rawHex, width }
  if ('Int' in ty) return { kind: 'int', summary: fmtInt(masked, width, radix), rawHex, width }
  if ('Enum' in ty) {
    const n = Number(masked)
    const idx = ty.Enum.variants.findIndex((vr) => vr.value === n)
    if (idx >= 0) {
      const vr = ty.Enum.variants[idx]
      return {
        kind: 'enum',
        summary: `.${vr.name}`,
        rawHex,
        width,
        variantName: vr.name,
        tagIndex: idx,
      }
    }
    return { kind: 'enum', summary: `${ty.Enum.name}(${fmtBits(masked, width, radix)})`, rawHex, width }
  }
  if ('Struct' in ty) {
    let lo = 0
    const children: DecodedChild[] = []
    for (const f of ty.Struct.fields) {
      const fw = hwTypeWidth(f.ty)
      const fv = sliceBigInt(masked, lo, fw)
      lo += fw
      children.push({ label: f.name, hwType: f.ty, value: decodeHwBigInt(fv, f.ty, radix) })
    }
    return {
      kind: 'struct',
      summary: `{ ${children.map((c) => `${c.label}: ${c.value.summary}`).join(', ')} }`,
      rawHex,
      width,
      children,
    }
  }
  if ('Tuple' in ty) {
    let lo = 0
    const children: DecodedChild[] = []
    for (let i = 0; i < ty.Tuple.elements.length; i++) {
      const et = ty.Tuple.elements[i]
      const ew = hwTypeWidth(et)
      const ev = sliceBigInt(masked, lo, ew)
      lo += ew
      children.push({ label: `.${i}`, hwType: et, value: decodeHwBigInt(ev, et, radix) })
    }
    return {
      kind: 'tuple',
      summary: `(${children.map((c) => c.value.summary).join(', ')})`,
      rawHex,
      width,
      children,
    }
  }
  if ('Array' in ty) {
    const ew = hwTypeWidth(ty.Array.element)
    const children: DecodedChild[] = []
    for (let i = 0; i < ty.Array.length; i++) {
      const ev = sliceBigInt(masked, i * ew, ew)
      children.push({
        label: `[${i}]`,
        hwType: ty.Array.element,
        value: decodeHwBigInt(ev, ty.Array.element, radix),
      })
    }
    return {
      kind: 'array',
      summary: `[${children.map((c) => c.value.summary).join(', ')}]`,
      rawHex,
      width,
      children,
    }
  }
  if ('Union' in ty) {
    const { tag_width, variants } = ty.Union
    const tagVal = Number(sliceBigInt(masked, 0, tag_width))
    const vIdx = variants.findIndex((vr) => vr.tag === tagVal)
    const vr = vIdx >= 0 ? variants[vIdx] : null
    if (!vr) return { kind: 'union', summary: `?tag(${tagVal})`, rawHex, width, tagIndex: tagVal }
    if (!vr.payload) {
      return {
        kind: 'union',
        summary: `.${vr.name}`,
        rawHex,
        width,
        variantName: vr.name,
        isBubble: isOptionType(ty),
        tagIndex: vIdx,
        children: [],
      }
    }
    const pw = hwTypeWidth(vr.payload)
    const pv = sliceBigInt(masked, tag_width, pw)
    const dp = decodeHwBigInt(pv, vr.payload, radix)
    const children =
      dp.children && dp.children.length > 0
        ? dp.children
        : [{ label: 'payload', hwType: vr.payload, value: dp }]
    return {
      kind: 'union',
      summary: `.${vr.name}(${dp.summary})`,
      rawHex,
      width,
      variantName: vr.name,
      isBubble: false,
      tagIndex: vIdx,
      children,
    }
  }
  return { kind: 'bits', summary: '0x' + rawHex, rawHex, width }
}

export function decodeHwValue(hex: string, ty: HwType, radix: RadixMode = 'auto'): DecodedValue {
  return decodeHwBigInt(hexToBigInt(hex), ty, radix)
}

export function parseNeoWave(text: string): ParsedNeoWave {
  const lines = text
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter((l) => l.length > 0)
  const header = JSON.parse(lines[0]) as NeoWaveHeader
  const frames: NeoWaveFrame[] = []
  for (let i = 1; i < lines.length; i++) {
    frames.push(JSON.parse(lines[i]) as NeoWaveFrame)
  }
  return { header, frames }
}

export function buildFullTimeline(parsed: ParsedNeoWave): string[][] {
  const n = parsed.header.signals.length
  const cur = new Array<string>(n).fill('0')
  const out: string[][] = []
  for (const f of parsed.frames) {
    for (const [sid, hex] of f.d) {
      if (sid >= 0 && sid < n) cur[sid] = hex
    }
    out.push([...cur])
  }
  return out
}

function vcdId(idx: number): string {
  let n = idx
  const chars: string[] = []
  while (true) {
    chars.push(String.fromCharCode(33 + (n % 94)))
    n = Math.floor(n / 94)
    if (n === 0) break
    n -= 1
  }
  return chars.join('')
}

export function neowaveToVcd(parsed: ParsedNeoWave): string {
  const lines: string[] = [
    '$version neo-sim neowave->vcd $end',
    '$timescale 1ns $end',
  ]
  const codes = parsed.header.signals.map((_, i) => vcdId(i))
  const emitScope = (scope: NeoWaveScope): void => {
    lines.push(`$scope module ${scope.name} $end`)
    for (const ssig of scope.signals ?? []) {
      const sig = parsed.header.signals[ssig.signal]
      if (!sig) continue
      const kind = ssig.kind === 'Reg' ? 'reg' : 'wire'
      lines.push(`$var ${kind} ${sig.width} ${codes[ssig.signal]} ${ssig.name} $end`)
    }
    for (const child of scope.children ?? []) {
      emitScope(child)
    }
    lines.push('$upscope $end')
  }
  emitScope(parsed.header.hierarchy)
  lines.push('$enddefinitions $end')
  const curBin = parsed.header.signals.map((s) => '0'.repeat(Math.max(1, s.width)))
  for (let fi = 0; fi < parsed.frames.length; fi++) {
    const f = parsed.frames[fi]
    lines.push(`#${f.c * 10}`)
    if (fi === 0) {
      lines.push('$dumpvars')
      for (const [sid, hex] of f.d) {
        const sig = parsed.header.signals[sid]
        if (sig) curBin[sid] = toBin(hexToBigInt(hex), sig.width)
      }
      for (let sid = 0; sid < parsed.header.signals.length; sid++) {
        const sig = parsed.header.signals[sid]
        lines.push(sig.width === 1 ? `${curBin[sid]}${codes[sid]}` : `b${curBin[sid]} ${codes[sid]}`)
      }
      lines.push('$end')
    } else {
      for (const [sid, hex] of f.d) {
        const sig = parsed.header.signals[sid]
        if (!sig) continue
        const bin = toBin(hexToBigInt(hex), sig.width)
        if (bin !== curBin[sid]) {
          curBin[sid] = bin
          lines.push(sig.width === 1 ? `${bin}${codes[sid]}` : `b${bin} ${codes[sid]}`)
        }
      }
    }
  }
  return lines.join('\n') + '\n'
}
