import * as crypto from 'crypto';

export type WebviewMode = 'viewer' | 'live';

/** Optional `view` of a `loadWave` message: how the trace is first shown. */
export interface WaveViewOptions {
	/** Selected cycle (default 0). */
	cursor?: number;
	/** Dotted paths of the signals to expand, e.g. `alu.req`. */
	expanded?: string[];
	/** Show only the title, cycle, and Align Pipeline, and fit all cycles to the width. */
	compact?: boolean;
}

/** Lets a page other than a VS Code webview host the viewer, such as the docs site. */
export interface WebviewEmbed {
	/** Must define the `--vscode-*` variables used below. */
	css: string;
	/** Must define `acquireVsCodeApi`. */
	script: string;
	/** Fixed nonce, so that generated pages are reproducible. */
	nonce: string;
}

/**
 * Generates a self-contained VS Code Webview HTML document supporting both:
 * - `viewer`: rich typed `.neowave` file viewer with expandable composite trees,
 *   color-coded tagged unions, `SingleCycle` Pipeline-Aligned view, cursor scrubbing,
 *   radix override, search, and `.vcd` export.
 * - `live`: everything in `viewer`, PLUS typed interactive input stimulus editors
 *   (enums, structs, tagged unions/`Option`), Step/Reset/Time-Travel (`goto`) controls,
 *   and Save `.neowave` / Export `.vcd` actions.
 */
export function buildWaveWebviewHtml(mode: WebviewMode, title: string, embed?: WebviewEmbed): string {
	const nonce = embed?.nonce ?? crypto.randomBytes(16).toString('hex');
	const escapedTitle = title.replace(/[&<>"]/g, (ch) => {
		switch (ch) {
			case '&':
				return '&amp;';
			case '<':
				return '&lt;';
			case '>':
				return '&gt;';
			case '"':
				return '&quot;';
			default:
				return ch;
		}
	});

	return `<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8" />
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'nonce-${nonce}'; script-src 'nonce-${nonce}';" />
<meta name="viewport" content="width=device-width, initial-scale=1.0" />
<title>${escapedTitle}</title>
<style nonce="${nonce}">
${embed?.css ?? ''}
  :root {
    --bg: var(--vscode-editor-background);
    --fg: var(--vscode-editor-foreground);
    --border: var(--vscode-panel-border, rgba(128,128,128,0.28));
    --header-bg: var(--vscode-sideBarSectionHeader-background, rgba(128,128,128,0.12));
    --hover-bg: var(--vscode-list-hoverBackground, rgba(128,128,128,0.12));
    --input-bg: var(--vscode-input-background);
    --input-fg: var(--vscode-input-foreground);
    --input-border: var(--vscode-input-border, rgba(128,128,128,0.35));
    --btn-bg: var(--vscode-button-background);
    --btn-fg: var(--vscode-button-foreground);
    --btn-hover: var(--vscode-button-hoverBackground);
    --btn-sec-bg: var(--vscode-button-secondaryBackground);
    --btn-sec-fg: var(--vscode-button-secondaryForeground);
    --accent: var(--vscode-focusBorder, #3794ff);
    --muted: var(--vscode-descriptionForeground, rgba(160,160,160,0.8));
    --mono: var(--vscode-editor-font-family, ui-monospace, SFMono-Regular, Menlo, Consolas, monospace);
  }
  * { box-sizing: border-box; }
  html, body {
    margin: 0; padding: 0; height: 100%; width: 100%; overflow: hidden;
    background: var(--bg); color: var(--fg);
    font-family: var(--vscode-font-family, system-ui, sans-serif);
    font-size: 12px;
  }
  .app {
    display: flex; flex-direction: column; height: 100vh; width: 100vw;
  }
  .toolbar {
    display: flex; align-items: center; gap: 6px; flex-wrap: wrap;
    padding: 6px 10px; border-bottom: 1px solid var(--border);
    background: var(--header-bg);
  }
  .toolbar .title {
    font-weight: 600; margin-right: 6px; font-family: var(--mono);
  }
  .toolbar .sep {
    width: 1px; height: 18px; background: var(--border); margin: 0 2px;
  }
  .toolbar button {
    background: var(--btn-sec-bg); color: var(--btn-sec-fg);
    border: 1px solid transparent; border-radius: 3px;
    padding: 3px 8px; cursor: pointer; font-size: 11.5px;
  }
  .toolbar button.primary {
    background: var(--btn-bg); color: var(--btn-fg);
  }
  .toolbar button.primary:hover { background: var(--btn-hover); }
  .toolbar button:hover { filter: brightness(1.12); }
  .toolbar button.active {
    border-color: var(--accent);
    box-shadow: inset 0 0 0 1px var(--accent);
  }
  .toolbar button:disabled { opacity: 0.45; cursor: default; }
  .toolbar input[type="text"], .toolbar select {
    background: var(--input-bg); color: var(--input-fg);
    border: 1px solid var(--input-border); border-radius: 3px;
    padding: 2px 6px; font-size: 11.5px;
  }
  #filterInput { width: 130px; }
  .badge {
    display: inline-block; padding: 1px 6px; border-radius: 9px;
    font-size: 10.5px; font-family: var(--mono);
    background: rgba(55, 148, 255, 0.16); color: var(--accent);
  }
  .badge.stage {
    background: rgba(168, 85, 247, 0.18); color: #c084fc;
    margin-left: 4px; padding: 0 4px; font-size: 10px;
  }
  .main {
    display: flex; flex: 1; min-height: 0; overflow: hidden;
  }
  .inputs-panel {
    width: 270px; min-width: 210px; max-width: 380px;
    border-right: 1px solid var(--border);
    display: flex; flex-direction: column; overflow: hidden;
  }
  .panel-header {
    padding: 6px 10px; font-weight: 600; font-size: 11px; text-transform: uppercase;
    letter-spacing: 0.04em; color: var(--muted);
    border-bottom: 1px solid var(--border); background: var(--header-bg);
    display: flex; justify-content: space-between; align-items: center;
  }
  .inputs-body {
    flex: 1; overflow-y: auto; padding: 8px; display: flex; flex-direction: column; gap: 8px;
  }
  .input-card {
    border: 1px solid var(--border); border-radius: 4px; padding: 7px 8px;
    background: rgba(128,128,128,0.04);
  }
  .input-card-head {
    display: flex; justify-content: space-between; align-items: center;
    margin-bottom: 5px; font-family: var(--mono); font-size: 11.5px; font-weight: 600;
  }
  .input-card-type {
    color: var(--muted); font-size: 10px; font-weight: 400;
  }
  .field-row {
    display: flex; align-items: center; gap: 6px; margin-top: 4px;
  }
  .field-row label {
    min-width: 56px; font-family: var(--mono); font-size: 11px; color: var(--muted);
  }
  .field-row input, .field-row select {
    flex: 1; min-width: 0;
    background: var(--input-bg); color: var(--input-fg);
    border: 1px solid var(--input-border); border-radius: 3px;
    padding: 2px 5px; font-family: var(--mono); font-size: 11px;
  }
  .nested-box {
    margin-top: 5px; padding-left: 8px; border-left: 2px solid var(--border);
  }
  .wave-split {
    flex: 1; display: flex; min-width: 0; overflow: hidden;
  }
  .sig-pane {
    width: 310px; min-width: 210px; border-right: 1px solid var(--border);
    display: flex; flex-direction: column; overflow: hidden;
  }
  .sig-head-row {
    height: 28px; display: flex; align-items: center; padding: 0 8px;
    border-bottom: 1px solid var(--border); background: var(--header-bg);
    font-size: 11px; font-weight: 600; color: var(--muted);
    justify-content: space-between; flex-shrink: 0;
  }
  .sig-list {
    flex: 1; overflow-y: auto; overflow-x: hidden;
  }
  .sig-row {
    height: 28px; display: flex; align-items: center; padding: 0 6px;
    border-bottom: 1px solid rgba(128,128,128,0.12);
    font-family: var(--mono); font-size: 11.5px; cursor: pointer;
    white-space: nowrap; overflow: hidden;
  }
  .sig-row:hover { background: var(--hover-bg); }
  .sig-row.selected { background: rgba(55, 148, 255, 0.14); }
  .sig-row.scope-row {
    background: rgba(128,128,128,0.06); font-weight: 600;
  }
  .sig-row.scope-row:hover { background: var(--hover-bg); }
  .scope-mod-tag {
    color: var(--muted); font-weight: 400; font-size: 10.5px; margin-left: 5px;
  }
  .sig-toggle {
    width: 16px; display: inline-flex; align-items: center; justify-content: center;
    color: var(--muted); user-select: none; flex-shrink: 0;
  }
  .sig-name {
    overflow: hidden; text-overflow: ellipsis; flex: 1;
  }
  .sig-val {
    max-width: 135px; overflow: hidden; text-overflow: ellipsis;
    text-align: right; color: var(--accent); margin-left: 6px; font-size: 11px;
  }
  .sig-val.bubble { color: var(--muted); font-style: italic; }
  .kind-dot {
    width: 6px; height: 6px; border-radius: 50%; margin-right: 5px; flex-shrink: 0;
  }
  .kind-Scope { width: 7px; height: 7px; border-radius: 2px; background: #c084fc; }
  .kind-PortInput { background: #38bdf8; }
  .kind-PortOutput { background: #4ade80; }
  .kind-Reg { background: #f59e0b; }
  .kind-Wire { background: #94a3b8; }
  .kind-Field { background: #a78bfa; }

  .timeline-pane {
    flex: 1; display: flex; flex-direction: column; min-width: 0; overflow: hidden;
  }
  .timeline-scroll {
    flex: 1; overflow: auto; position: relative;
  }
  .timeline-inner {
    position: relative;
  }
  .ruler-row {
    position: sticky; top: 0; z-index: 5; height: 28px;
    background: var(--header-bg); border-bottom: 1px solid var(--border);
    display: flex; align-items: stretch;
  }
  .ruler-cell {
    flex-shrink: 0; border-right: 1px solid rgba(128,128,128,0.18);
    display: flex; align-items: center; justify-content: center;
    font-family: var(--mono); font-size: 10.5px; color: var(--muted);
    cursor: pointer; user-select: none;
  }
  .ruler-cell.cursor {
    background: rgba(55, 148, 255, 0.28); color: var(--fg); font-weight: 700;
  }
  .ruler-cell.rst {
    border-bottom: 2px solid #ef4444;
  }
  .wave-row {
    height: 28px; position: relative;
    border-bottom: 1px solid rgba(128,128,128,0.12);
    display: flex; align-items: center;
  }
  .wave-row.scope-wave-row {
    background: rgba(128,128,128,0.04);
  }
  .wave-cell {
    position: absolute; top: 3px; height: 22px;
    line-height: 20px; padding: 0 6px;
    font-family: var(--mono); font-size: 11px;
    border-radius: 3px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
    border: 1px solid rgba(128,128,128,0.35);
    cursor: pointer; user-select: none;
  }
  .wave-cell.scalar { background: rgba(56, 189, 248, 0.13); border-color: rgba(56, 189, 248, 0.45); }
  .wave-cell.bit-0 {
    top: 18px; height: 6px; border: none; border-bottom: 2px solid #38bdf8;
    border-radius: 0; background: transparent; padding: 0;
  }
  .wave-cell.bit-1 {
    top: 4px; height: 20px; border: none; border-top: 2px solid #4ade80;
    border-left: 1px solid rgba(74, 222, 128, 0.5);
    border-radius: 0; background: rgba(74, 222, 128, 0.14); padding: 0 3px; font-size: 9.5px;
    color: #4ade80;
  }
  .wave-cell.bubble {
    background: repeating-linear-gradient(
      -45deg,
      rgba(128,128,128,0.06),
      rgba(128,128,128,0.06) 4px,
      rgba(128,128,128,0.14) 4px,
      rgba(128,128,128,0.14) 8px
    );
    border-style: dashed; border-color: rgba(128,128,128,0.32);
    color: var(--muted); font-style: italic;
  }
  .wave-cell.tag-0 { background: rgba(59, 130, 246, 0.18); border-color: rgba(59, 130, 246, 0.6); }
  .wave-cell.tag-1 { background: rgba(34, 197, 94, 0.18); border-color: rgba(34, 197, 94, 0.6); }
  .wave-cell.tag-2 { background: rgba(168, 85, 247, 0.18); border-color: rgba(168, 85, 247, 0.6); }
  .wave-cell.tag-3 { background: rgba(245, 158, 11, 0.18); border-color: rgba(245, 158, 11, 0.6); }
  .wave-cell.tag-4 { background: rgba(236, 72, 153, 0.18); border-color: rgba(236, 72, 153, 0.6); }
  .wave-cell.tag-5 { background: rgba(20, 184, 166, 0.18); border-color: rgba(20, 184, 166, 0.6); }
  .wave-cell.empty-align {
    background: transparent; border: 1px dotted rgba(128,128,128,0.2); color: var(--muted);
  }
  .cursor-line {
    position: absolute; top: 0; bottom: 0;
    background: var(--accent); opacity: 0.16; pointer-events: none; z-index: 6;
  }
  .statusbar {
    height: 24px; padding: 0 10px; border-top: 1px solid var(--border);
    background: var(--header-bg); display: flex; align-items: center; gap: 14px;
    font-size: 11px; color: var(--muted); font-family: var(--mono);
  }
  .status-detail {
    flex: 1; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; color: var(--fg);
  }
  .error-banner {
    padding: 6px 10px; background: rgba(239, 68, 68, 0.18); color: #fca5a5;
    border-bottom: 1px solid rgba(239, 68, 68, 0.4); display: none; font-family: var(--mono);
  }

  .compact .optional, .compact .sig-val { display: none; }
  .compact .sig-pane { width: 200px; min-width: 0; }
  @media (max-width: 600px) {
    .sig-pane, .compact .sig-pane { width: 150px; min-width: 0; }
    .sig-val { display: none; }
  }
</style>
</head>
<body>
<div class="app">
  <div class="toolbar">
    <span class="title" id="topName">${escapedTitle}</span>
    <span class="badge" id="cycleBadge">cycle 0</span>
    ${mode === 'live' ? `
    <span class="sep"></span>
    <button class="primary" id="btnStep1" title="Advance 1 clock cycle (Space / F10)">Step +1</button>
    <button id="btnStep10" title="Advance 10 clock cycles">Step +10</button>
    <button id="btnReset" title="Assert reset for 1 cycle">Reset</button>
    <button id="btnBack" title="Time-travel back 1 cycle (Left Arrow)">◀ Back</button>
    <button id="btnFwd" title="Time-travel forward 1 cycle (Right Arrow)">Fwd ▶</button>
    ` : ''}
    <span class="sep"></span>
    <button id="btnAlign" title="Shift SingleCycle(offset) pipeline stages left by -offset so each transaction aligns vertically">Align Pipeline</button>
    <select id="radixSel" class="optional" title="Numeric radix">
      <option value="auto">Radix: Auto</option>
      <option value="dec">Dec</option>
      <option value="hex">Hex</option>
      <option value="bin">Bin</option>
    </select>
    <input type="text" id="filterInput" class="optional" placeholder="Filter signals…" />
    <button id="btnZoomOut" class="optional" title="Zoom out">−</button>
    <button id="btnZoomIn" class="optional" title="Zoom in">+</button>
    <span class="sep optional"></span>
    ${mode === 'live' ? `<button id="btnSaveWave" title="Save session as .neowave">Save .neowave</button>` : ''}
    <button id="btnExportVcd" class="optional" title="Export standard IEEE-1364 .vcd">Export .vcd</button>
  </div>
  <div class="error-banner" id="errBanner"></div>
  <div class="main">
    ${mode === 'live' ? `
    <div class="inputs-panel">
      <div class="panel-header">
        <span>Typed Inputs</span>
        <span id="inputCount">0</span>
      </div>
      <div class="inputs-body" id="inputsBody"></div>
    </div>
    ` : ''}
    <div class="wave-split">
      <div class="sig-pane">
        <div class="sig-head-row">
          <span>Signal</span>
          <span id="cursorColLabel">@ c=0</span>
        </div>
        <div class="sig-list" id="sigList"></div>
      </div>
      <div class="timeline-pane">
        <div class="timeline-scroll" id="timelineScroll">
          <div class="timeline-inner" id="timelineInner"></div>
        </div>
      </div>
    </div>
  </div>
  <div class="statusbar optional">
    <span id="statusCounts">0 signals · 0 cycles</span>
    <span class="status-detail" id="statusDetail">Click any cycle to scrub &amp; update inline .neo overlays</span>
  </div>
</div>

${embed ? `<script nonce="${nonce}">${embed.script}</script>` : ''}
<script nonce="${nonce}">
(function() {
  const vscode = acquireVsCodeApi();
  const MODE = ${JSON.stringify(mode)};

  // --- BigInt HwType Decoder & Encoder (mirrors src/hw_type_decode.ts) ---
  function hwWidth(ty) {
    if (ty === 'Clock') return 1;
    if (ty.Bits) return ty.Bits.width;
    if (ty.Int) return ty.Int.width;
    if (ty.Enum) return ty.Enum.width;
    if (ty.Struct) return ty.Struct.fields.reduce((a, f) => a + hwWidth(f.ty), 0);
    if (ty.Tuple) return ty.Tuple.elements.reduce((a, e) => a + hwWidth(e), 0);
    if (ty.Union) return ty.Union.tag_width + ty.Union.data_width;
    if (ty.Array) return hwWidth(ty.Array.element) * ty.Array.length;
    return 0;
  }
  function hexToBig(hex) {
    const s = String(hex || '0').trim().replace(/^0[xX]/, '').replace(/_/g, '');
    return s.length ? BigInt('0x' + s) : 0n;
  }
  function maskBits(v, w) {
    return w <= 0 ? 0n : (v & ((1n << BigInt(w)) - 1n));
  }
  function sliceBig(v, lo, w) {
    return w <= 0 ? 0n : maskBits(v >> BigInt(lo), w);
  }
  function toSigned(v, w) {
    if (w <= 0) return 0n;
    const m = maskBits(v, w);
    const sb = 1n << BigInt(w - 1);
    return (m & sb) !== 0n ? m - (1n << BigInt(w)) : m;
  }
  function toBin(v, w) {
    const raw = maskBits(v, w).toString(2);
    return raw.length >= w ? raw.slice(raw.length - w) : raw.padStart(w, '0');
  }
  // Keep in step with isOptionType in hw_type_decode.ts
  function isOptionType(ty) {
    const u = ty.Union;
    return u.name === 'Option' && u.tag_width === 1 && u.variants.length === 2 &&
      u.variants[0].name === 'Invalid' && u.variants[0].tag === 0 && !u.variants[0].payload &&
      u.variants[1].name === 'Valid' && u.variants[1].tag === 1 && Boolean(u.variants[1].payload);
  }
  function fmtBits(v, w, radix) {
    if (w === 1) return v === 0n ? '0' : '1';
    if (radix === 'bin') return '0b' + toBin(v, w);
    if (radix === 'dec') return v.toString(10);
    if (radix === 'hex' || w > 8) return '0x' + v.toString(16).padStart(Math.max(1, Math.ceil(w / 4)), '0');
    return v.toString(10);
  }
  function fmtInt(v, w, radix) {
    if (radix === 'hex') return '0x' + v.toString(16).padStart(Math.max(1, Math.ceil(w / 4)), '0');
    if (radix === 'bin') return '0b' + toBin(v, w);
    return toSigned(v, w).toString(10);
  }
  function decodeBig(v, ty, radix) {
    const w = hwWidth(ty);
    const m = maskBits(v, w);
    const rawHex = m.toString(16);
    if (ty === 'Clock') return { kind: 'clock', summary: m ? '1' : '0', rawHex, width: 1 };
    if (ty.Bits) return { kind: 'bits', summary: fmtBits(m, w, radix), rawHex, width: w };
    if (ty.Int) return { kind: 'int', summary: fmtInt(m, w, radix), rawHex, width: w };
    if (ty.Enum) {
      const n = Number(m);
      const idx = ty.Enum.variants.findIndex(vr => vr.value === n);
      if (idx >= 0) {
        const vr = ty.Enum.variants[idx];
        return { kind: 'enum', summary: '.' + vr.name, rawHex, width: w, variantName: vr.name, tagIndex: idx };
      }
      return { kind: 'enum', summary: ty.Enum.name + '(' + fmtBits(m, w, radix) + ')', rawHex, width: w };
    }
    if (ty.Struct) {
      let lo = 0;
      const children = [];
      for (const f of ty.Struct.fields) {
        const fw = hwWidth(f.ty);
        const fv = sliceBig(m, lo, fw);
        lo += fw;
        children.push({ label: f.name, hwType: f.ty, value: decodeBig(fv, f.ty, radix) });
      }
      return {
        kind: 'struct',
        summary: '{ ' + children.map(c => c.label + ': ' + c.value.summary).join(', ') + ' }',
        rawHex, width: w, children
      };
    }
    if (ty.Tuple) {
      let lo = 0;
      const children = [];
      for (let i = 0; i < ty.Tuple.elements.length; i++) {
        const et = ty.Tuple.elements[i];
        const ew = hwWidth(et);
        const ev = sliceBig(m, lo, ew);
        lo += ew;
        children.push({ label: '.' + i, hwType: et, value: decodeBig(ev, et, radix) });
      }
      return { kind: 'tuple', summary: '(' + children.map(c => c.value.summary).join(', ') + ')', rawHex, width: w, children };
    }
    if (ty.Array) {
      const ew = hwWidth(ty.Array.element);
      const children = [];
      for (let i = 0; i < ty.Array.length; i++) {
        const ev = sliceBig(m, i * ew, ew);
        children.push({ label: '[' + i + ']', hwType: ty.Array.element, value: decodeBig(ev, ty.Array.element, radix) });
      }
      const prev = children.length <= 6
        ? children.map(c => c.value.summary).join(', ')
        : children.slice(0, 4).map(c => c.value.summary).join(', ') + ', … (' + children.length + ')';
      return { kind: 'array', summary: '[' + prev + ']', rawHex, width: w, children };
    }
    if (ty.Union) {
      const { tag_width, variants } = ty.Union;
      const tag = Number(sliceBig(m, 0, tag_width));
      const vIdx = variants.findIndex(vr => vr.tag === tag);
      const vr = vIdx >= 0 ? variants[vIdx] : null;
      if (!vr) return { kind: 'union', summary: '?tag(' + tag + ')', rawHex, width: w, tagIndex: tag };
      if (!vr.payload) {
        return {
          kind: 'union', summary: '.' + vr.name, rawHex, width: w,
          variantName: vr.name, isBubble: isOptionType(ty), tagIndex: vIdx, children: []
        };
      }
      const pw = hwWidth(vr.payload);
      const pv = sliceBig(m, tag_width, pw);
      const dp = decodeBig(pv, vr.payload, radix);
      const children = (dp.children && dp.children.length > 0)
        ? dp.children
        : [{ label: 'payload', hwType: vr.payload, value: dp }];
      return {
        kind: 'union', summary: '.' + vr.name + '(' + dp.summary + ')', rawHex, width: w,
        variantName: vr.name, isBubble: false, tagIndex: vIdx, children
      };
    }
    return { kind: 'bits', summary: '0x' + rawHex, rawHex, width: w };
  }
  function parseScalar(raw) {
    const s = String(raw || '').trim().replace(/_/g, '');
    if (!s) return 0n;
    if (s.startsWith('-')) return -parseScalar(s.slice(1));
    if (s.startsWith('0x') || s.startsWith('0X')) return BigInt('0x' + (s.slice(2) || '0'));
    if (s.startsWith('0b') || s.startsWith('0B')) return BigInt('0b' + (s.slice(2) || '0'));
    return BigInt(s);
  }
  function encodeBig(val, ty) {
    const w = hwWidth(ty);
    if (ty === 'Clock' || ty.Bits || ty.Int) {
      try { return maskBits(parseScalar(val), w); } catch { return 0n; }
    }
    if (ty.Enum) {
      const clean = String(val || '').replace(/^\\./, '');
      const vr = ty.Enum.variants.find(x => x.name === clean);
      return maskBits(BigInt(vr ? vr.value : 0), w);
    }
    if (ty.Struct) {
      let lo = 0, acc = 0n;
      const obj = (val && typeof val === 'object') ? val : {};
      for (const f of ty.Struct.fields) {
        const fw = hwWidth(f.ty);
        acc |= maskBits(encodeBig(obj[f.name], f.ty), fw) << BigInt(lo);
        lo += fw;
      }
      return maskBits(acc, w);
    }
    if (ty.Tuple) {
      let lo = 0, acc = 0n;
      const arr = Array.isArray(val) ? val : [];
      for (let i = 0; i < ty.Tuple.elements.length; i++) {
        const ew = hwWidth(ty.Tuple.elements[i]);
        acc |= maskBits(encodeBig(arr[i], ty.Tuple.elements[i]), ew) << BigInt(lo);
        lo += ew;
      }
      return maskBits(acc, w);
    }
    if (ty.Array) {
      let acc = 0n;
      const arr = Array.isArray(val) ? val : [];
      const ew = hwWidth(ty.Array.element);
      for (let i = 0; i < ty.Array.length; i++) {
        acc |= maskBits(encodeBig(arr[i], ty.Array.element), ew) << BigInt(i * ew);
      }
      return maskBits(acc, w);
    }
    if (ty.Union) {
      const obj = (val && typeof val === 'object') ? val : {};
      const vr = ty.Union.variants.find(x => x.name === obj.variant) || ty.Union.variants[0];
      if (!vr) return 0n;
      let acc = maskBits(BigInt(vr.tag), ty.Union.tag_width);
      if (vr.payload) {
        const pw = hwWidth(vr.payload);
        acc |= maskBits(encodeBig(obj.payload, vr.payload), pw) << BigInt(ty.Union.tag_width);
      }
      return maskBits(acc, w);
    }
    return 0n;
  }
  function defaultValForType(ty) {
    if (ty === 'Clock' || ty.Bits || ty.Int) return '0';
    if (ty.Enum) return ty.Enum.variants[0] ? ty.Enum.variants[0].name : '0';
    if (ty.Struct) {
      const o = {};
      for (const f of ty.Struct.fields) o[f.name] = defaultValForType(f.ty);
      return o;
    }
    if (ty.Tuple) return ty.Tuple.elements.map(defaultValForType);
    if (ty.Array) return Array.from({ length: ty.Array.length }, () => defaultValForType(ty.Array.element));
    if (ty.Union) {
      const vr = ty.Union.variants[0];
      return { variant: vr ? vr.name : '', payload: vr && vr.payload ? defaultValForType(vr.payload) : null };
    }
    return '0';
  }
  function shortTypeName(ty) {
    if (ty === 'Clock') return 'Clock';
    if (ty.Bits) return 'Bits(' + ty.Bits.width + ')';
    if (ty.Int) return 'Int(' + ty.Int.width + ')';
    if (ty.Enum) return ty.Enum.name;
    if (ty.Struct) return ty.Struct.name;
    if (ty.Union) return ty.Union.name;
    if (ty.Tuple) return '(' + ty.Tuple.elements.map(shortTypeName).join(', ') + ')';
    if (ty.Array) return '[' + shortTypeName(ty.Array.element) + '; ' + ty.Array.length + ']';
    return '?';
  }
  function isExpandable(ty) {
    return Boolean(ty && (ty.Struct || ty.Tuple || ty.Array || ty.Union));
  }
  function getSchemaChildren(ty) {
    if (ty.Struct) return ty.Struct.fields.map((f, i) => ({ key: f.name, label: f.name, hwType: f.ty }));
    if (ty.Tuple) return ty.Tuple.elements.map((e, i) => ({ key: '.' + i, label: '.' + i, hwType: e }));
    if (ty.Array) return Array.from({ length: Math.min(ty.Array.length, 32) }, (_, i) => ({ key: '[' + i + ']', label: '[' + i + ']', hwType: ty.Array.element }));
    if (ty.Union) {
      // Collect union payload field schema from the first variant carrying a payload.
      const withPayload = ty.Union.variants.find(v => v.payload);
      if (!withPayload || !withPayload.payload) return [];
      if (withPayload.payload.Struct) {
        return withPayload.payload.Struct.fields.map(f => ({ key: f.name, label: f.name, hwType: f.ty }));
      }
      return [{ key: 'payload', label: 'payload', hwType: withPayload.payload }];
    }
    return [];
  }

  // --- Application State ---
  let header = null;
  let frames = [];       // { c, clk, rst }
  let timeline = [];     // timeline[cycleIdx][sigId] = hex
  let inputsMeta = [];
  let inputState = {};   // portName -> structured JS value
  let cursor = 0;
  let cellW = 76;
  let alignPipeline = false;
  let radix = 'auto';
  let filterText = '';
  let expanded = new Set();
  let collapsedScopes = new Set();
  let selectedRowKey = null;
  let compact = false;

  const $ = id => document.getElementById(id);

  function showError(msg) {
    const el = $('errBanner');
    if (!msg) { el.style.display = 'none'; el.textContent = ''; }
    else { el.style.display = 'block'; el.textContent = msg; }
  }

  function applyFrames(newFrames, resetAll) {
    const nSigs = header ? header.signals.length : 0;
    if (resetAll) {
      frames = [];
      timeline = [];
    }
    for (const f of newFrames) {
      const prev = timeline.length > 0 ? [...timeline[timeline.length - 1]] : new Array(nSigs).fill('0');
      for (const [sid, hex] of f.d) {
        if (sid >= 0 && sid < nSigs) prev[sid] = hex;
      }
      frames.push({ c: f.c, clk: f.clk, rst: Boolean(f.rst) });
      timeline.push(prev);
    }
  }

  function buildRows() {
    if (!header || !header.hierarchy) return [];
    const q = filterText.trim().toLowerCase();
    const rows = [];

    function sigMatchesFilter(ssig, scopePath) {
      if (!q) return true;
      const fullPath = scopePath.length > 0 ? scopePath.join('.') + '.' + ssig.name : ssig.name;
      return ssig.name.toLowerCase().includes(q) || fullPath.toLowerCase().includes(q);
    }

    function scopeMatchesFilter(scope, scopePath) {
      if (!q) return true;
      const pathStr = scopePath.join('.').toLowerCase();
      if (
        scope.name.toLowerCase().includes(q) ||
        (scope.module || '').toLowerCase().includes(q) ||
        (scope.source_module || '').toLowerCase().includes(q) ||
        pathStr.includes(q)
      ) {
        return true;
      }
      for (const ssig of (scope.signals || [])) {
        if (sigMatchesFilter(ssig, scopePath)) return true;
      }
      for (const child of (scope.children || [])) {
        if (scopeMatchesFilter(child, scopePath.concat(child.name))) return true;
      }
      return false;
    }

    function pushChildren(sigRowKey, sig, path, depth, ty) {
      const kids = getSchemaChildren(ty);
      for (const k of kids) {
        const key = sigRowKey + ':' + path.concat(k.key).join('/');
        rows.push({
          rowKind: 'field',
          key, sig, path: path.concat(k.key), depth,
          label: k.label, hwType: k.hwType, kind: 'Field',
          timingOffset: sig.timing && sig.timing.kind === 'SingleCycle' ? (sig.timing.offset || 0) : 0,
          hasTiming: Boolean(sig.timing && sig.timing.kind === 'SingleCycle'),
          expandable: isExpandable(k.hwType)
        });
        if (expanded.has(key)) {
          pushChildren(sigRowKey, sig, path.concat(k.key), depth + 1, k.hwType);
        }
      }
    }

    function pushScopeContents(scope, scopePath, depth, forceShowAll) {
      for (const ssig of (scope.signals || [])) {
        const sig = header.signals[ssig.signal];
        if (!sig) continue;
        if (!forceShowAll && !sigMatchesFilter(ssig, scopePath)) continue;
        const key = 'sig:' + scopePath.concat(ssig.name).join('/');
        const fullPath = scopePath.length > 0 ? scopePath.join('.') + '.' + ssig.name : ssig.name;
        rows.push({
          rowKind: 'signal',
          key, sig, path: [], depth,
          label: ssig.name, fullPath, hwType: sig.hw_type, kind: ssig.kind,
          timingOffset: sig.timing && sig.timing.kind === 'SingleCycle' ? (sig.timing.offset || 0) : 0,
          hasTiming: Boolean(sig.timing && sig.timing.kind === 'SingleCycle'),
          expandable: isExpandable(sig.hw_type)
        });
        if (expanded.has(key)) {
          pushChildren(key, sig, [], depth + 1, sig.hw_type);
        }
      }
      for (const child of (scope.children || [])) {
        const childPath = scopePath.concat(child.name);
        const childSelfMatches = q && (
          child.name.toLowerCase().includes(q) ||
          (child.module || '').toLowerCase().includes(q) ||
          (child.source_module || '').toLowerCase().includes(q)
        );
        if (!forceShowAll && !scopeMatchesFilter(child, childPath)) continue;
        const scopeKey = 'scope:' + childPath.join('/');
        const isCollapsed = !q && collapsedScopes.has(scopeKey);
        const modLabel = child.source_module && child.source_module !== child.module
          ? child.source_module + ' (' + child.module + ')'
          : child.module;
        rows.push({
          rowKind: 'scope',
          key: scopeKey,
          depth,
          label: child.name,
          fullPath: childPath.join('.'),
          modLabel,
          kind: 'Scope',
          expandable: true,
          collapsed: isCollapsed
        });
        if (!isCollapsed) {
          pushScopeContents(child, childPath, depth + 1, forceShowAll || Boolean(childSelfMatches));
        }
      }
    }

    pushScopeContents(header.hierarchy, [], 0, false);
    return rows;
  }

  function decodeRowAt(row, cycleIdx) {
    const effCycle = alignPipeline ? cycleIdx + row.timingOffset : cycleIdx;
    if (effCycle < 0 || effCycle >= timeline.length) {
      return { missing: true, summary: '·', isBubble: true, kind: 'bits', width: 0 };
    }
    const hex = timeline[effCycle][row.sig.id] || '0';
    let cur = decodeBig(hexToBig(hex), row.sig.hw_type, radix);
    for (const step of row.path) {
      if (cur.isBubble || !cur.children || cur.children.length === 0) {
        return { kind: 'union', summary: '—', isBubble: true, width: hwWidth(row.hwType) };
      }
      const match = cur.children.find(c => c.label === step);
      if (!match) {
        return { kind: 'union', summary: '—', isBubble: true, width: hwWidth(row.hwType) };
      }
      cur = match.value;
    }
    return cur;
  }

  function notifyHostCursor() {
    if (!header || !header.hierarchy || timeline.length === 0) return;
    const vals = [];
    function collectScope(scope, scopePath) {
      const sourceModule = scope.source_module || scope.module;
      for (const ssig of (scope.signals || [])) {
        const sig = header.signals[ssig.signal];
        if (!sig) continue;
        const offset = (alignPipeline && sig.timing && sig.timing.kind === 'SingleCycle') ? (sig.timing.offset || 0) : 0;
        const idx = cursor + offset;
        if (idx < 0 || idx >= timeline.length) {
          vals.push({
            name: ssig.name,
            module: sourceModule,
            scopePath,
            summary: '—',
            isBubble: true,
            kind: ssig.kind
          });
        } else {
          const d = decodeBig(hexToBig(timeline[idx][sig.id] || '0'), sig.hw_type, radix);
          vals.push({
            name: ssig.name,
            module: sourceModule,
            scopePath,
            summary: d.summary,
            isBubble: Boolean(d.isBubble),
            kind: ssig.kind
          });
        }
      }
      for (const child of (scope.children || [])) {
        collectScope(child, scopePath.concat(child.name));
      }
    }
    collectScope(header.hierarchy, []);
    vscode.postMessage({ type: 'cursorChanged', cycle: cursor, values: vals });
  }

  function render() {
    if (!header) return;
    const nCycles = timeline.length;
    if (cursor >= nCycles && nCycles > 0) cursor = nCycles - 1;
    if (cursor < 0) cursor = 0;

    $('topName').textContent = header.top;
    $('cycleBadge').textContent = 'cycle ' + cursor + ' / ' + Math.max(0, nCycles - 1);
    $('cursorColLabel').textContent = '@ c=' + cursor + (alignPipeline ? ' (aligned)' : '');
    $('statusCounts').textContent = header.signals.length + ' signals · ' + nCycles + ' cycles' + (alignPipeline ? ' · SingleCycle aligned' : '');

    if (MODE === 'live') {
      $('btnBack').disabled = cursor <= 0;
      $('btnFwd').disabled = cursor >= nCycles - 1;
    }

    const rows = buildRows();

    // 1. Signal list pane
    const sigList = $('sigList');
    sigList.innerHTML = '';
    for (const row of rows) {
      const div = document.createElement('div');
      if (row.rowKind === 'scope') {
        div.className = 'sig-row scope-row' + (row.key === selectedRowKey ? ' selected' : '');
        div.style.paddingLeft = (6 + row.depth * 14) + 'px';

        const tog = document.createElement('span');
        tog.className = 'sig-toggle';
        tog.textContent = row.collapsed ? '▸' : '▾';
        div.appendChild(tog);

        const dot = document.createElement('span');
        dot.className = 'kind-dot kind-Scope';
        div.appendChild(dot);

        const nm = document.createElement('span');
        nm.className = 'sig-name';
        nm.textContent = row.label;
        const modTag = document.createElement('span');
        modTag.className = 'scope-mod-tag';
        modTag.textContent = ': ' + row.modLabel;
        nm.appendChild(modTag);
        nm.title = row.fullPath + ' : ' + row.modLabel;
        div.appendChild(nm);

        div.addEventListener('click', () => {
          if (collapsedScopes.has(row.key)) collapsedScopes.delete(row.key);
          else collapsedScopes.add(row.key);
          selectedRowKey = row.key;
          $('statusDetail').textContent = 'module instance ' + row.fullPath + ' : ' + row.modLabel;
          render();
        });
        sigList.appendChild(div);
        continue;
      }

      div.className = 'sig-row' + (row.key === selectedRowKey ? ' selected' : '');
      div.style.paddingLeft = (6 + row.depth * 14) + 'px';

      const tog = document.createElement('span');
      tog.className = 'sig-toggle';
      tog.textContent = row.expandable ? (expanded.has(row.key) ? '▾' : '▸') : '';
      if (row.expandable) {
        tog.addEventListener('click', ev => {
          ev.stopPropagation();
          if (expanded.has(row.key)) expanded.delete(row.key);
          else expanded.add(row.key);
          render();
        });
      }
      div.appendChild(tog);

      const dot = document.createElement('span');
      dot.className = 'kind-dot kind-' + row.kind;
      div.appendChild(dot);

      const nm = document.createElement('span');
      nm.className = 'sig-name';
      nm.textContent = row.label;
      if (row.rowKind === 'signal' && row.hasTiming) {
        const sb = document.createElement('span');
        sb.className = 'badge stage';
        sb.textContent = (row.timingOffset >= 0 ? '+' : '') + row.timingOffset;
        nm.appendChild(sb);
      }
      const displayPath = row.fullPath || row.label;
      nm.title = displayPath + ' : ' + shortTypeName(row.hwType);
      div.appendChild(nm);

      const dec = decodeRowAt(row, cursor);
      const valEl = document.createElement('span');
      valEl.className = 'sig-val' + (dec.isBubble ? ' bubble' : '');
      valEl.textContent = dec.summary;
      valEl.title = dec.summary;
      div.appendChild(valEl);

      div.addEventListener('click', () => {
        selectedRowKey = row.key;
        $('statusDetail').textContent = displayPath + ' : ' + shortTypeName(row.hwType) + ' = ' + dec.summary;
        render();
      });
      sigList.appendChild(div);
    }

    // 2. Timeline pane
    const totalW = Math.max(1, nCycles) * cellW;
    const inner = $('timelineInner');
    inner.style.width = totalW + 'px';
    inner.innerHTML = '';

    // Ruler
    const ruler = document.createElement('div');
    ruler.className = 'ruler-row';
    ruler.style.width = totalW + 'px';
    for (let c = 0; c < nCycles; c++) {
      const cell = document.createElement('div');
      cell.className = 'ruler-cell' + (c === cursor ? ' cursor' : '') + (frames[c]?.rst ? ' rst' : '');
      cell.style.width = cellW + 'px';
      cell.textContent = String(frames[c]?.c ?? c) + (frames[c]?.rst ? ' R' : '');
      cell.addEventListener('click', () => selectCycle(c));
      ruler.appendChild(cell);
    }
    inner.appendChild(ruler);

    // Wave rows with run-length coalescing for readable multi-cycle spans!
    for (const row of rows) {
      const rDiv = document.createElement('div');
      if (row.rowKind === 'scope') {
        rDiv.className = 'wave-row scope-wave-row';
        rDiv.style.width = totalW + 'px';
        inner.appendChild(rDiv);
        continue;
      }
      rDiv.className = 'wave-row';
      rDiv.style.width = totalW + 'px';

      let c = 0;
      while (c < nCycles) {
        const d0 = decodeRowAt(row, c);
        let span = 1;
        while (c + span < nCycles) {
          const dn = decodeRowAt(row, c + span);
          if (dn.summary === d0.summary && Boolean(dn.missing) === Boolean(d0.missing) && Boolean(dn.isBubble) === Boolean(d0.isBubble)) {
            span++;
          } else {
            break;
          }
        }
        const cell = document.createElement('div');
        const is1Bit = !d0.missing && (d0.width === 1) && (d0.kind === 'bits' || d0.kind === 'clock');
        let cls = 'wave-cell ';
        if (d0.missing) cls += 'empty-align';
        else if (d0.isBubble) cls += 'bubble';
        else if (is1Bit) cls += (d0.summary === '1' ? 'bit-1' : 'bit-0');
        else if (d0.tagIndex !== undefined) cls += 'tag-' + (d0.tagIndex % 6);
        else cls += 'scalar';

        cell.className = cls;
        cell.style.left = (c * cellW + 1) + 'px';
        cell.style.width = Math.max(4, span * cellW - 2) + 'px';
        cell.textContent = is1Bit && d0.summary === '0' ? '' : d0.summary;
        cell.title = row.label + ' @ c=' + c + (span > 1 ? '..' + (c + span - 1) : '') + ': ' + d0.summary;
        const startC = c;
        cell.addEventListener('click', ev => {
          const rect = inner.getBoundingClientRect();
          const clickC = Math.max(0, Math.min(nCycles - 1, Math.floor((ev.clientX - rect.left) / cellW)));
          selectedRowKey = row.key;
          selectCycle(clickC >= startC && clickC < startC + span ? clickC : startC);
        });
        rDiv.appendChild(cell);
        c += span;
      }
      inner.appendChild(rDiv);
    }

    // Selected cycle column
    const curLine = document.createElement('div');
    curLine.className = 'cursor-line';
    curLine.style.left = cursor * cellW + 'px';
    curLine.style.width = cellW + 'px';
    inner.appendChild(curLine);

    // Sync vertical scroll between signal list and timeline
    const tlScroll = $('timelineScroll');
    tlScroll.onscroll = () => { sigList.scrollTop = tlScroll.scrollTop; };
    sigList.onscroll = () => { tlScroll.scrollTop = sigList.scrollTop; };

    notifyHostCursor();
  }

  function fitCycles() {
    if (!compact || timeline.length === 0) return;
    cellW = Math.max(76, Math.floor($('timelineScroll').clientWidth / timeline.length));
  }
  window.addEventListener('resize', () => {
    if (compact && header) { fitCycles(); render(); }
  });

  function selectCycle(c) {
    if (c < 0 || c >= timeline.length) return;
    cursor = c;
    if (MODE === 'live') {
      vscode.postMessage({ type: 'goto', cycle: c });
    }
    render();
  }

  // --- Live Mode Typed Input Editors ---
  function renderInputs() {
    if (MODE !== 'live') return;
    const body = $('inputsBody');
    if (!body) return;
    $('inputCount').textContent = String(inputsMeta.length);
    body.innerHTML = '';

    for (const inp of inputsMeta) {
      if (!(inp.name in inputState)) {
        if (inp.is_reset && inp.active_low) inputState[inp.name] = '1';
        else inputState[inp.name] = defaultValForType(inp.hw_type);
      }
      const card = document.createElement('div');
      card.className = 'input-card';

      const head = document.createElement('div');
      head.className = 'input-card-head';
      head.innerHTML = '<span>' + inp.name + (inp.is_reset ? (inp.active_low ? ' (rst_n)' : ' (rst)') : '') + '</span><span class="input-card-type">' + shortTypeName(inp.hw_type) + '</span>';
      card.appendChild(head);

      const pushPortUpdate = () => {
        const hex = encodeBig(inputState[inp.name], inp.hw_type).toString(16);
        vscode.postMessage({ type: 'setInput', port: inp.name, hex });
      };

      function buildEditor(ty, getVal, setVal, container) {
        if (ty === 'Clock' || ty.Bits || ty.Int) {
          const w = hwWidth(ty);
          const row = document.createElement('div');
          row.className = 'field-row';
          if (w === 1) {
            const sel = document.createElement('select');
            sel.innerHTML = '<option value="0">0</option><option value="1">1</option>';
            sel.value = String(getVal() || '0');
            sel.addEventListener('change', () => { setVal(sel.value); pushPortUpdate(); });
            row.appendChild(sel);
          } else {
            const box = document.createElement('input');
            box.type = 'text';
            box.value = String(getVal() ?? '0');
            box.placeholder = ty.Int ? 'signed dec / 0x..' : 'dec / 0x.. / 0b..';
            box.addEventListener('change', () => { setVal(box.value); pushPortUpdate(); });
            row.appendChild(box);
          }
          container.appendChild(row);
          return;
        }
        if (ty.Enum) {
          const row = document.createElement('div');
          row.className = 'field-row';
          const sel = document.createElement('select');
          for (const vr of ty.Enum.variants) {
            const opt = document.createElement('option');
            opt.value = vr.name;
            opt.textContent = '.' + vr.name;
            sel.appendChild(opt);
          }
          sel.value = String(getVal() || (ty.Enum.variants[0]?.name ?? ''));
          sel.addEventListener('change', () => { setVal(sel.value); pushPortUpdate(); });
          row.appendChild(sel);
          container.appendChild(row);
          return;
        }
        if (ty.Struct) {
          const box = document.createElement('div');
          box.className = 'nested-box';
          for (const f of ty.Struct.fields) {
            const fWrap = document.createElement('div');
            const lbl = document.createElement('div');
            lbl.style.fontFamily = 'var(--mono)';
            lbl.style.fontSize = '10.5px';
            lbl.style.color = 'var(--muted)';
            lbl.style.marginTop = '3px';
            lbl.textContent = f.name + ': ' + shortTypeName(f.ty);
            fWrap.appendChild(lbl);
            buildEditor(
              f.ty,
              () => (getVal() || {})[f.name],
              nv => { const o = { ...(getVal() || {}) }; o[f.name] = nv; setVal(o); },
              fWrap
            );
            box.appendChild(fWrap);
          }
          container.appendChild(box);
          return;
        }
        if (ty.Union) {
          const curObj = getVal() || defaultValForType(ty);
          const row = document.createElement('div');
          row.className = 'field-row';
          const lbl = document.createElement('label');
          lbl.textContent = 'variant';
          const sel = document.createElement('select');
          for (const vr of ty.Union.variants) {
            const opt = document.createElement('option');
            opt.value = vr.name;
            opt.textContent = '.' + vr.name;
            sel.appendChild(opt);
          }
          sel.value = curObj.variant || (ty.Union.variants[0]?.name ?? '');
          row.appendChild(lbl);
          row.appendChild(sel);
          container.appendChild(row);

          const payloadHost = document.createElement('div');
          container.appendChild(payloadHost);

          const renderPayload = () => {
            payloadHost.innerHTML = '';
            const cur = getVal() || curObj;
            const vr = ty.Union.variants.find(x => x.name === cur.variant);
            if (vr && vr.payload) {
              buildEditor(
                vr.payload,
                () => (getVal() || {}).payload,
                nv => { const o = { ...(getVal() || {}) }; o.payload = nv; setVal(o); },
                payloadHost
              );
            }
          };

          sel.addEventListener('change', () => {
            const vr = ty.Union.variants.find(x => x.name === sel.value);
            const nextPayload = vr && vr.payload ? defaultValForType(vr.payload) : null;
            setVal({ variant: sel.value, payload: nextPayload });
            renderPayload();
            pushPortUpdate();
          });
          renderPayload();
          return;
        }
        if (ty.Tuple) {
          const box = document.createElement('div');
          box.className = 'nested-box';
          ty.Tuple.elements.forEach((et, i) => {
            const lbl = document.createElement('div');
            lbl.style.fontFamily = 'var(--mono)';
            lbl.style.fontSize = '10.5px';
            lbl.style.color = 'var(--muted)';
            lbl.textContent = '.' + i;
            box.appendChild(lbl);
            buildEditor(
              et,
              () => (getVal() || [])[i],
              nv => { const a = [...(getVal() || [])]; a[i] = nv; setVal(a); },
              box
            );
          });
          container.appendChild(box);
          return;
        }
        if (ty.Array) {
          const box = document.createElement('div');
          box.className = 'nested-box';
          for (let i = 0; i < Math.min(ty.Array.length, 8); i++) {
            const lbl = document.createElement('div');
            lbl.style.fontFamily = 'var(--mono)';
            lbl.style.fontSize = '10.5px';
            lbl.style.color = 'var(--muted)';
            lbl.textContent = '[' + i + ']';
            box.appendChild(lbl);
            buildEditor(
              ty.Array.element,
              () => (getVal() || [])[i],
              nv => { const a = [...(getVal() || [])]; a[i] = nv; setVal(a); },
              box
            );
          }
          container.appendChild(box);
        }
      }

      buildEditor(
        inp.hw_type,
        () => inputState[inp.name],
        nv => { inputState[inp.name] = nv; },
        card
      );
      body.appendChild(card);
    }
  }

  // --- Toolbar Wiring ---
  function setAlign(on) {
    alignPipeline = on;
    $('btnAlign').classList.toggle('active', on);
    $('btnAlign').setAttribute('aria-pressed', String(on));
  }
  $('btnAlign').addEventListener('click', () => {
    setAlign(!alignPipeline);
    render();
  });
  $('radixSel').addEventListener('change', ev => {
    radix = ev.target.value;
    render();
  });
  $('filterInput').addEventListener('input', ev => {
    filterText = ev.target.value;
    render();
  });
  $('btnZoomIn').addEventListener('click', () => { cellW = Math.min(240, Math.round(cellW * 1.25)); render(); });
  $('btnZoomOut').addEventListener('click', () => { cellW = Math.max(26, Math.round(cellW * 0.8)); render(); });
  $('btnExportVcd').addEventListener('click', () => vscode.postMessage({ type: 'exportVcd' }));

  if (MODE === 'live') {
    $('btnStep1').addEventListener('click', () => vscode.postMessage({ type: 'step', cycles: 1 }));
    $('btnStep10').addEventListener('click', () => vscode.postMessage({ type: 'step', cycles: 10 }));
    $('btnReset').addEventListener('click', () => vscode.postMessage({ type: 'reset', cycles: 1 }));
    $('btnBack').addEventListener('click', () => selectCycle(cursor - 1));
    $('btnFwd').addEventListener('click', () => selectCycle(cursor + 1));
    $('btnSaveWave').addEventListener('click', () => vscode.postMessage({ type: 'saveNeoWave' }));
  }

  window.addEventListener('keydown', ev => {
    if (ev.target && (ev.target.tagName === 'INPUT' || ev.target.tagName === 'SELECT')) return;
    if (ev.key === 'ArrowLeft') { ev.preventDefault(); selectCycle(cursor - 1); }
    else if (ev.key === 'ArrowRight') { ev.preventDefault(); selectCycle(cursor + 1); }
    else if (MODE === 'live' && ev.key === ' ') { ev.preventDefault(); vscode.postMessage({ type: 'step', cycles: 1 }); }
  });

  // --- Host Messages ---
  window.addEventListener('message', ev => {
    const msg = ev.data;
    if (!msg) return;
    if (msg.type === 'error') {
      showError(msg.message);
      return;
    }
    showError('');
    if (msg.type === 'loadWave') {
      header = msg.header;
      applyFrames(msg.frames, true);
      const view = msg.view || {};
      cursor = view.cursor || 0;
      expanded = new Set((view.expanded || []).map(p => 'sig:' + p.split('.').join('/')));
      collapsedScopes = new Set();
      selectedRowKey = null;
      setAlign(false);
      compact = Boolean(view.compact);
      document.body.classList.toggle('compact', compact);
      fitCycles();
      render();
    } else if (msg.type === 'liveInit') {
      header = msg.header;
      inputsMeta = msg.inputs || [];
      inputState = {};
      applyFrames([msg.frame], true);
      cursor = msg.cycle || 0;
      renderInputs();
      render();
    } else if (msg.type === 'liveUpdateFrame') {
      // Current cycle updated in-place (combinational update after setInput)
      const c = msg.cycle;
      if (c + 1 < timeline.length) {
        timeline.length = c + 1;
        frames.length = c + 1;
      }
      if (msg.values) {
        timeline[c] = msg.values;
      }
      cursor = c;
      render();
    } else if (msg.type === 'liveAppendFrames') {
      const startCycle = msg.frames.length > 0 ? msg.frames[0].c : timeline.length;
      if (startCycle < timeline.length) {
        timeline.length = startCycle;
        frames.length = startCycle;
      }
      applyFrames(msg.frames, false);
      cursor = msg.cycle;
      render();
      // Auto-scroll timeline to reveal latest cycle
      const sc = $('timelineScroll');
      if (sc) sc.scrollLeft = sc.scrollWidth;
    } else if (msg.type === 'liveGoto') {
      cursor = msg.cycle;
      if (msg.values && cursor < timeline.length) {
        timeline[cursor] = msg.values;
      }
      render();
    }
  });

  vscode.postMessage({ type: 'ready' });
})();
</script>
</body>
</html>`;
}
