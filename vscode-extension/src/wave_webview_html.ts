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
  .toolbar + .toolbar { background: var(--bg); }
  #btnExportVcd { margin-left: auto; }
  #btnZoomOut { margin-left: 8px; }
  #guide { position: absolute; inset-block: 0; border-left: 1px dashed var(--muted); pointer-events: none; }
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
    flex: 1; overflow: clip; position: relative;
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
  .timeline-pane { position: relative; }
  #plot { position: absolute; inset: 0; pointer-events: none; }
  #timelineScroll { cursor: crosshair; }
  .sig-row { position: absolute; width: 100%; }
  .sig-pane { position: relative; min-width: 0; max-width: 62%; }
  #splitter { position: absolute; right: 0; inset-block: 0; width: 5px; cursor: col-resize; }
  #splitter:hover { background: var(--accent); }
  .hide-row { background: none; border: none; cursor: pointer; color: var(--muted); opacity: .55; }
  .hide-row:hover { opacity: 1; color: var(--fg); }
  #card {
    position: fixed; z-index: 10; pointer-events: none; padding: 10px 13px;
    max-width: min(380px, 95vw); max-height: 92vh; overflow: hidden;
    background: var(--bg); border: 1px solid var(--border); border-radius: 7px;
    box-shadow: 0 5px 22px #0003; font: 12px/1.6 var(--mono);
    white-space: pre-wrap; overflow-wrap: anywhere; color: var(--muted);
  }
  #card strong, #card b { display: block; color: var(--fg); }
  #card b { color: var(--accent); font-size: 14px; margin: 4px 0; }
  #jump { width: 76px; color: var(--fg); background: var(--input-bg); border: 1px solid var(--border); }
  .toolbar label { display: flex; align-items: center; gap: 3px; }
  body.compact .optional { display: none; }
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
    <button id="btnAlign" title="Line up signals from the same transaction in one column. For example, a stage with offset +2 shows its cycle 7 value at cycle 5. Turn off to see the original timing.">Align Pipeline</button>
    <select id="radixSel" class="optional" title="Numeric radix">
      <option value="auto">Radix: Auto</option>
      <option value="dec">Dec</option>
      <option value="hex">Hex</option>
      <option value="bin">Bin</option>
    </select>
    <span class="sep optional"></span>
    ${mode === 'live' ? `<button id="btnSaveWave" title="Save session as .neowave">Save .neowave</button>` : ''}
    <button id="btnExportVcd" class="optional" title="Export standard IEEE-1364 .vcd">Export .vcd</button>
  </div>
  <div class="toolbar optional">
    <input type="text" id="filterInput" class="optional" placeholder="Filter signals…" />
    <select class="optional" id="kind" title="Signal visibility">
      <option value="">All kinds</option><option value="PortInput">Inputs</option>
      <option value="PortOutput">Outputs</option><option value="Reg">Registers</option><option value="Wire">Wires</option>
    </select>
    <button class="optional" id="restore" title="Clear filters and restore hidden rows">Show all</button>
    <button id="btnZoomOut" class="optional" title="Zoom out">−</button>
    <button id="btnZoomIn" class="optional" title="Zoom in">+</button>
    <button class="optional" id="fit" title="Fit entire trace to width">Fit</button>
    <label class="optional">Go to <input id="jump" type="number" min="0" placeholder="Cycle" title="Enter cycle and press Enter"></label>
    <select class="optional" id="density" title="Row height">
      <option value="22">Dense</option><option value="32" selected>Normal</option><option value="46">Tall</option>
    </select>
    <label class="optional"><input type="checkbox" id="grid" checked>Grid</label>
    <label class="optional"><input type="checkbox" id="labels" checked>Labels</label>
    ${mode === 'live' ? '<button id="inputsToggle">Inputs</button>' : ''}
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
        <div id="splitter" class="optional"></div>
      </div>
      <div class="timeline-pane">
        <canvas id="plot"></canvas>
        <div id="guide" hidden></div>
        <div id="card" role="tooltip" hidden></div>
        <div class="timeline-scroll" id="timelineScroll">
          <div class="timeline-inner" id="timelineInner"></div>
        </div>
      </div>
    </div>
  </div>
  <div class="statusbar optional">
    <span id="statusCounts">0 signals · 0 cycles</span>
    <span class="status-detail" id="statusDetail">Click to inspect · Ctrl + wheel to zoom · ← → to step · × to hide a row</span>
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
    if (ty.Struct) {
      let lo = 0;
      return ty.Struct.fields.map(f => {
        const bitOffset = lo;
        lo += hwWidth(f.ty);
        return { key: f.name, label: f.name, hwType: f.ty, bitOffset };
      });
    }
    if (ty.Tuple) {
      let lo = 0;
      return ty.Tuple.elements.map((e, i) => {
        const bitOffset = lo;
        lo += hwWidth(e);
        return { key: '.' + i, label: '.' + i, hwType: e, bitOffset };
      });
    }
    if (ty.Array) {
      const ew = hwWidth(ty.Array.element);
      return Array.from({ length: Math.min(ty.Array.length, 32) }, (_, i) => ({
        key: '[' + i + ']', label: '[' + i + ']', hwType: ty.Array.element, bitOffset: i * ew
      }));
    }
    if (ty.Union) {
      // Collect union payload field schema from the first variant carrying a payload.
      const withPayload = ty.Union.variants.find(v => v.payload);
      if (!withPayload || !withPayload.payload) return [];
      if (withPayload.payload.Struct) {
        return withPayload.payload.Struct.fields.map(f => ({ key: f.name, label: f.name, hwType: f.ty, bitOffset: null }));
      }
      return [{ key: 'payload', label: 'payload', hwType: withPayload.payload, bitOffset: null }];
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

  // File traces are delta encoded. Live mode retains editable snapshots for time travel.
  let changes = [];
  let resets = [];
  function upperBound(list, cycle) {
    let lo = 0, hi = list.length;
    while (lo < hi) {
      const mid = Math.floor((lo + hi) / 2);
      if (list[mid] <= cycle) lo = mid + 1;
      else hi = mid;
    }
    return lo;
  }
  function valueAt(id, c) {
    if (MODE === 'live') return timeline[c][id] || '0';
    const track = changes[id];
    return track.values[upperBound(track.cycles, c) - 1] || '0';
  }

  function applyFrames(newFrames, resetAll) {
    const nSigs = header ? header.signals.length : 0;
    if (resetAll) {
      frames = [];
      timeline = [];
      changes = Array.from({length: nSigs}, () => ({ cycles: [], values: [] }));
      resets = [];
    }
    for (const f of newFrames) {
      if (f.rst) resets.push(frames.length);
      if (MODE === 'viewer') {
        for (const [id, hex] of f.d) {
          const track = changes[id];
          if (!track || track.values.at(-1) === hex) continue;
          track.cycles.push(frames.length);
          track.values.push(hex);
        }
        frames.push({ c: f.c, rst: Boolean(f.rst) });
        continue;
      }
      const prev = frames.length > 0 ? [...timeline[frames.length - 1]] : new Array(nSigs).fill('0');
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

    function pushChildren(sigRowKey, sig, path, depth, ty, baseBitLo) {
      const kids = getSchemaChildren(ty);
      for (const k of kids) {
        const key = sigRowKey + ':' + path.concat(k.key).join('/');
        if (hidden.has(key)) continue;
        const childBitLo = (baseBitLo !== null && k.bitOffset !== null) ? baseBitLo + k.bitOffset : null;
        rows.push({
          rowKind: 'field',
          fullPath: sigRowKey.slice(4).split('/').concat(path, k.key).join('.'),
          key, sig, path: path.concat(k.key), depth,
          label: k.label, hwType: k.hwType, kind: 'Field',
          bitLo: childBitLo,
          timingOffset: sig.timing && sig.timing.kind === 'SingleCycle' ? (sig.timing.offset || 0) : 0,
          hasTiming: Boolean(sig.timing && sig.timing.kind === 'SingleCycle'),
          expandable: isExpandable(k.hwType)
        });
        if (expanded.has(key)) {
          pushChildren(sigRowKey, sig, path.concat(k.key), depth + 1, k.hwType, childBitLo);
        }
      }
    }

    function pushScopeContents(scope, scopePath, depth, forceShowAll) {
      for (const ssig of (scope.signals || [])) {
        const sig = header.signals[ssig.signal];
        if (!sig) continue;
        if (!forceShowAll && !sigMatchesFilter(ssig, scopePath)) continue;
        const key = 'sig:' + scopePath.concat(ssig.name).join('/');
        if (hidden.has(key) || (kind && kind !== ssig.kind)) continue;
        const fullPath = scopePath.length > 0 ? scopePath.join('.') + '.' + ssig.name : ssig.name;
        rows.push({
          rowKind: 'signal',
          key, sig, path: [], depth,
          label: ssig.name, fullPath, hwType: sig.hw_type, kind: ssig.kind,
          bitLo: 0,
          timingOffset: sig.timing && sig.timing.kind === 'SingleCycle' ? (sig.timing.offset || 0) : 0,
          hasTiming: Boolean(sig.timing && sig.timing.kind === 'SingleCycle'),
          expandable: isExpandable(sig.hw_type)
        });
        if (expanded.has(key)) {
          pushChildren(key, sig, [], depth + 1, sig.hw_type, 0);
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
        if (hidden.has(scopeKey)) continue;
        const isCollapsed = !kind && !q && collapsedScopes.has(scopeKey);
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
        const beforeChildren = rows.length;
        if (!isCollapsed) {
          pushScopeContents(child, childPath, depth + 1, forceShowAll || Boolean(childSelfMatches));
          if (kind && rows.length === beforeChildren) rows.pop();
        }
      }
    }

    pushScopeContents(header.hierarchy, [], 0, false);
    return rows;
  }

  function decodeRowAt(row, cycleIdx, cache) {
    const effCycle = alignPipeline ? cycleIdx + row.timingOffset : cycleIdx;
    if (effCycle < 0 || effCycle >= frames.length) {
      return { missing: true, summary: '·', isBubble: true, kind: 'bits', width: 0 };
    }
    const hex = valueAt(row.sig.id, effCycle);
    const parseHex = h => {
      if (!cache) return hexToBig(h);
      let v = cache.hexBig.get(h);
      if (v === undefined) {
        v = hexToBig(h);
        cache.hexBig.set(h, v);
      }
      return v;
    };
    if (row.path.length > 0 && row.bitLo !== null && row.bitLo !== undefined) {
      return decodeBig(sliceBig(parseHex(hex), row.bitLo, hwWidth(row.hwType)), row.hwType, radix);
    }
    let cur;
    if (cache) {
      let byHex = cache.rootDec.get(row.sig.id);
      if (!byHex) {
        byHex = new Map();
        cache.rootDec.set(row.sig.id, byHex);
      }
      cur = byHex.get(hex);
      if (!cur) {
        cur = decodeBig(parseHex(hex), row.sig.hw_type, radix);
        byHex.set(hex, cur);
      }
    } else {
      cur = decodeBig(parseHex(hex), row.sig.hw_type, radix);
    }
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
    if (!header || !header.hierarchy || frames.length === 0) return;
    const vals = [];
    function collectScope(scope, scopePath) {
      const sourceModule = scope.source_module || scope.module;
      for (const ssig of (scope.signals || [])) {
        const sig = header.signals[ssig.signal];
        if (!sig) continue;
        const offset = (alignPipeline && sig.timing && sig.timing.kind === 'SingleCycle') ? (sig.timing.offset || 0) : 0;
        const idx = cursor + offset;
        if (idx < 0 || idx >= frames.length) {
          vals.push({
            name: ssig.name,
            module: sourceModule,
            scopePath,
            summary: '—',
            isBubble: true,
            kind: ssig.kind
          });
        } else {
          const d = decodeBig(hexToBig(valueAt(sig.id, idx)), sig.hw_type, radix);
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

  const scroll = $('timelineScroll'), canvas = $('plot'), card = $('card');
  const ctx = canvas.getContext('2d');
  const hidden = new Set();
  let rows = [], kind = '', fitting = false, rowH = 32;
  let namesKey = '', lastCursor = '', pending = false;
  const rulerH = 28;

  function render() {
    if (!header) return;
    const nCycles = frames.length;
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

    rows = buildRows();
    const selected = rows.find(row => row.key === selectedRowKey);
    $('statusDetail').textContent = selected?.sig
      ? selected.fullPath + ' · ' + shortTypeName(selected.hwType) + ' = ' + decodeRowAt(selected, cursor).summary
      : 'Click to inspect · Ctrl + wheel to zoom · ← → to step · × to hide a row';
    namesKey = '';
    layout();
    const key = [cursor, radix, alignPipeline, frames.length].join('/');
    if (lastCursor !== key) notifyHostCursor();
    lastCursor = key;
  }

  function drawNames(first, end) {

    // 1. Signal list pane
    const sigList = $('sigList');
    sigList.innerHTML = '';
    if (!rows.length) sigList.textContent = 'No visible signals';
    for (let i = first; i < end; i++) {
      const row = rows[i];
      const div = document.createElement('div');
      div.style.top = (i * rowH - scroll.scrollTop) + 'px';
      div.style.height = rowH + 'px';
      const hide = document.createElement('button');
      hide.className = 'hide-row optional';
      hide.textContent = '×';
      hide.title = 'Hide ' + row.fullPath;
      hide.onclick = ev => {
        ev.stopPropagation();
        hidden.add(row.key);
        render();
      };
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
          render();
        });
        div.appendChild(hide);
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
      nm.onmousemove = ev => showValue(ev, row, cursor);
      nm.onmouseleave = dismissCard;
      div.appendChild(nm);

      const dec = decodeRowAt(row, cursor);
      const valEl = document.createElement('span');
      valEl.className = 'sig-val' + (dec.isBubble ? ' bubble' : '');
      valEl.textContent = dec.summary;
      valEl.title = dec.summary;
      div.appendChild(valEl);

      div.addEventListener('click', () => {
        selectedRowKey = row.key;
        render();
      });
      div.appendChild(hide);
      sigList.appendChild(div);
    }

  }

  // Keep both the canvas and the native scrollbar within browser size limits.
  function extent() { return Math.max(0, frames.length * cellW - scroll.clientWidth); }
  function origin() {
    return scroll.scrollLeft * extent() / Math.max(1, scroll.scrollWidth - scroll.clientWidth);
  }
  function pan(x) {
    scroll.scrollLeft = x * (scroll.scrollWidth - scroll.clientWidth) / (extent() || 1);
  }
  function reveal() {
    const x = (cursor + .5) * cellW;
    if (x < origin() || x >= origin() + scroll.clientWidth) pan(x - scroll.clientWidth / 2);
  }
  function layout() {
    const spacer = $('timelineInner');
    rowH = compact ? 28 : Number($('density').value);
    spacer.style.height = (rulerH + rows.length * rowH) + 'px';
    if (fitting && frames.length) {
      spacer.style.width = '1px';
      cellW = Math.max(1, scroll.clientWidth) / frames.length;
    }
    spacer.style.width = Math.min(8000000, Math.round(frames.length * cellW)) + 'px';
    $('fit').classList.toggle('active', fitting);
    $('restore').textContent = hidden.size ? 'Show all (' + hidden.size + ')' : 'Show all';
    $('jump').max = Math.max(0, frames.length - 1);
    schedule();
  }
  function schedule() {
    dismissCard();
    if (pending) return;
    pending = true;
    requestAnimationFrame(() => {
      pending = false;
      if (header) paint();
    });
  }

  function paint() {
    const paintCache = { hexBig: new Map(), rootDec: new Map() };
    const w = scroll.clientWidth, h = scroll.clientHeight;
    const left = origin(), top = scroll.scrollTop;
    const first = Math.floor(top / rowH);
    const end = Math.min(rows.length, Math.ceil((top + h - rulerH) / rowH));
    const key = [top, end, rowH].join('/');
    if (key !== namesKey) {
      drawNames(first, end);
      namesKey = key;
    }
    const ratio = window.devicePixelRatio || 1;
    if (canvas.width !== Math.round(w * ratio) || canvas.height !== Math.round(h * ratio)) {
      canvas.width = Math.round(w * ratio);
      canvas.height = Math.round(h * ratio);
      canvas.style.width = w + 'px';
      canvas.style.height = h + 'px';
    }
    ctx.setTransform(ratio, 0, 0, ratio, 0, 0);
    ctx.clearRect(0, 0, w, h);
    const style = getComputedStyle(document.body);
    const color = name => style.getPropertyValue('--' + name).trim();
    const fg = color('fg'), accent = color('accent'), muted = color('muted');
    ctx.font = '11px ' + color('mono');
    ctx.textBaseline = 'middle';
    function rect(fill, x, y, width, height, opacity = 1) {
      ctx.globalAlpha = opacity;
      ctx.fillStyle = fill;
      ctx.fillRect(x, y, width, height);
      ctx.globalAlpha = 1;
    }
    const start = Math.floor(left / cellW);
    const stop = Math.min(frames.length, Math.ceil((left + w) / cellW));
    const xAt = c => c * cellW - left;
    const target = (24 + String(frames.length).length * 7) / cellW;
    const unit = 10 ** Math.max(0, Math.floor(Math.log10(target)));
    const stride = unit * [1, 2, 5, 10].find(n => n * unit >= target);
    rect(fg, 0, 0, w, rulerH, .055);
    rect(fg, 0, rulerH - 1, w, 1, .18);
    for (let c = Math.ceil(start / stride) * stride; c < stop; c += stride) {
      const x = Math.round(xAt(c));
      rect(fg, x, 19, 1, $('grid').checked ? h : 8, .15);
      ctx.fillStyle = muted;
      ctx.fillText(String(frames[c].c ?? c), x + 5, 13);
    }
    for (let i = upperBound(resets, start - 1); resets[i] < stop;) {
      const c = resets[i];
      rect('#ef5350', xAt(c), 25, Math.max(2, cellW), 3);
      i = upperBound(resets, c + Math.floor(1 / cellW));
    }
    const palette = ['#4495ef','#21b486','#aa76ed','#e79b27','#e770a8','#28b6ba'];
    ctx.save();
    ctx.beginPath();
    ctx.rect(0, rulerH, w, Math.max(0, h - rulerH));
    ctx.clip();
    for (let i = first; i < end; i++) {
      const row = rows[i], y = rulerH + i * rowH - top;
      rect(fg, 0, y + rowH - 1, w, 1, .08);
      if (row.key === selectedRowKey) rect(accent, 0, y, w, rowH, .09);
      if (!row.sig) {
        rect(fg, 0, y, w, rowH, .05);
        continue;
      }
      const offset = alignPipeline ? row.timingOffset : 0;
      const track = changes[row.sig.id];
      const high = y + 5, low = y + rowH - 5;
      function runEnd(c) {
        const source = c + offset;
        if (source < 0) return -offset;
        if (source >= frames.length) return stop;
        if (MODE === 'viewer') {
          return (track.cycles[upperBound(track.cycles, source)] ?? frames.length) - offset;
        }
        let next = c + 1;
        const value = valueAt(row.sig.id, source);
        while (next < stop && next + offset < frames.length && valueAt(row.sig.id, next + offset) === value) next++;
        return next;
      }
      // Skip constant runs by index. Mark unresolved transitions at subpixel zoom.
      let prevEnd = -1, prevSummary = null, pendingCycle = -1, pendingDecoded = null;
      for (let c = start; c < stop;) {
        let next = runEnd(c);
        const x = xAt(c);
        if ((next - c) * cellW < 1) {
          rect(accent, x, high, 1, low - high, .65);
          prevEnd = -1;
          pendingCycle = -1;
          pendingDecoded = null;
          c += Math.ceil(1 / cellW);
          continue;
        }
        const d = (pendingCycle === c && pendingDecoded) ? pendingDecoded : decodeRowAt(row, c, paintCache);
        pendingCycle = -1;
        pendingDecoded = null;
        // Packed siblings can change without affecting this field. Merge their
        // runs at cycle resolution, keeping overview work bounded by pixel count.
        if (row.path.length && cellW >= 1) {
          while (next < stop) {
            const following = decodeRowAt(row, next, paintCache);
            if (following.rawHex !== d.rawHex || following.summary !== d.summary || following.missing !== d.missing) {
              pendingCycle = next;
              pendingDecoded = following;
              break;
            }
            next = runEnd(next);
          }
        }
        const right = xAt(Math.min(next, stop));
        const width = right - x;
        const ink = d.isBubble ? muted : palette[d.tagIndex === undefined ? (row.kind === 'PortOutput' ? 1 : 0) : d.tagIndex % 6];
        if (!d.isBubble && d.width === 1 && (d.kind === 'bits' || d.kind === 'clock')) {
          const on = d.summary === '1';
          if (on) rect(ink, x, high, width, low - high, .14);
          rect(ink, x, on ? high : low - 1, width, 1.6);
          const beforeSummary = prevEnd === c ? prevSummary : (c > 0 ? decodeRowAt(row, c - 1, paintCache).summary : null);
          if (c > 0 && beforeSummary !== d.summary) rect(ink, x, high, 1.4, low - high);
        } else if (!d.missing) {
          const bevel = Math.min(4, width / 3);
          ctx.beginPath();
          ctx.moveTo(x, y + rowH / 2);
          ctx.lineTo(x + bevel, high);
          ctx.lineTo(right - bevel, high);
          ctx.lineTo(right, y + rowH / 2);
          ctx.lineTo(right - bevel, low);
          ctx.lineTo(x + bevel, low);
          ctx.closePath();
          ctx.fillStyle = ctx.strokeStyle = ink;
          ctx.globalAlpha = .12;
          ctx.fill();
          ctx.globalAlpha = .8;
          ctx.stroke();
          ctx.globalAlpha = 1;
          const tx = Math.max(0, x) + 7;
          const limit = Math.floor((right - tx - 5) / 7);
          if ($('labels').checked && limit > 0) {
            ctx.fillStyle = d.isBubble ? muted : fg;
            ctx.fillText(d.summary.length > limit ? d.summary.slice(0, limit - 1) + '…' : d.summary, tx, y + rowH / 2);
          }
        }
        prevEnd = next;
        prevSummary = d.summary;
        c = next;
      }
    }
    ctx.restore();
    if (frames.length) {
      rect(accent, xAt(cursor), 0, cellW, h, .11);
      rect(accent, xAt(cursor), 0, 2, h);
    }
  }

  function zoom(scale, x = scroll.clientWidth / 2) {
    if (!frames.length) return;
    const anchor = (origin() + x) / cellW;
    const fitWidth = Math.max(1, scroll.clientWidth) / frames.length;
    cellW = Math.max(Math.min(fitWidth, 12), Math.min(320, cellW * scale));
    fitting = cellW === fitWidth;
    layout();
    pan(anchor * cellW - x);
  }
  $('btnZoomIn').onclick = () => zoom(1.5);
  $('btnZoomOut').onclick = () => zoom(1 / 1.5);
  $('fit').onclick = () => {
    fitting = !fitting;
    if (!fitting) cellW = 76;
    layout();
    reveal();
  };
  $('jump').onkeydown = ev => {
    if (ev.key === 'Enter' && ev.target.checkValidity() && ev.target.value) selectCycle(ev.target.valueAsNumber);
  };
  $('grid').onchange = $('labels').onchange = schedule;
  $('density').onchange = layout;
  $('kind').onchange = ev => { kind = ev.target.value; render(); };
  $('restore').onclick = () => {
    hidden.clear();
    kind = $('kind').value = filterText = $('filterInput').value = '';
    collapsedScopes.clear();
    render();
  };
  if (MODE === 'live') $('inputsToggle').onclick = () => {
    const panel = document.querySelector('.inputs-panel');
    panel.style.display = panel.style.display === 'none' ? '' : 'none';
  };
  $('splitter').onpointerdown = ev => ev.target.setPointerCapture(ev.pointerId);
  $('splitter').onpointermove = ev => {
    if (!ev.target.hasPointerCapture(ev.pointerId)) return;
    const pane = ev.target.parentElement;
    pane.style.width = Math.max(115, ev.clientX - pane.getBoundingClientRect().left) + 'px';
  };
  $('sigList').onwheel = ev => {
    ev.preventDefault();
    scroll.scrollTop += ev.deltaY * (ev.deltaMode ? rowH : 1);
  };
  scroll.onscroll = schedule;
  scroll.onwheel = ev => {
    if (!ev.ctrlKey && !ev.metaKey) return;
    ev.preventDefault();
    zoom(ev.deltaY < 0 ? 1.4 : 1 / 1.4, ev.clientX - scroll.getBoundingClientRect().left);
  };
  new ResizeObserver(layout).observe(scroll);
  window.addEventListener('resize', schedule);
  new MutationObserver(schedule).observe(document.documentElement, {attributes: true});
  new MutationObserver(schedule).observe(document.body, {attributes: true});

  function hit(ev) {
    const box = scroll.getBoundingClientRect();
    const y = ev.clientY - box.top;
    const c = Math.floor((origin() + ev.clientX - box.left) / cellW);
    const row = y < rulerH ? null : rows[Math.floor((y - rulerH + scroll.scrollTop) / rowH)];
    return {row, c};
  }
  scroll.onclick = ev => {
    const {row, c} = hit(ev);
    if (!frames[c]) return;
    if (row) selectedRowKey = row.key;
    selectCycle(c);
  };
  function dismissCard() {
    card.hidden = $('guide').hidden = true;
  }
  scroll.onmouseleave = dismissCard;
  scroll.onmousemove = ev => {
    const {row, c} = hit(ev);
    if (!frames[c]) return dismissCard();
    $('guide').hidden = false;
    $('guide').style.left = (ev.clientX - scroll.getBoundingClientRect().left) + 'px';
    if (!row?.sig) {
      card.textContent = 'Cycle ' + c + (frames[c].rst ? ' · Reset' : '');
      positionCard(ev);
      return;
    }
    showValue(ev, row, c);
  };
  function showValue(ev, row, c) {
    const d = decodeRowAt(row, c);
    const source = c + (alignPipeline ? row.timingOffset : 0);
    const name = document.createElement('strong');
    name.textContent = row.fullPath;
    const summary = document.createElement('b');
    summary.textContent = d.missing ? 'Outside trace' : d.summary;
    card.replaceChildren(name, row.kind + ' · ' + shortTypeName(row.hwType) + ' · ' + hwWidth(row.hwType) + ' bits\\n',
      'Cycle ' + c + (source !== c ? ' → source ' + source : '') + (frames[source]?.rst ? ' · Reset' : ''), summary);
    if (d.rawHex !== undefined) {
      const raw = hexToBig(d.rawHex);
      card.append('Hex  0x' + d.rawHex + '   Dec  ' + (d.kind === 'int' ? toSigned(raw, d.width) : raw) +
        '\\nBin  ' + toBin(raw, d.width));
    }
    if (MODE === 'viewer' && !d.missing && !row.path.length) {
      const ticks = changes[row.sig.id].cycles;
      const index = upperBound(ticks, source);
      const from = ticks[index - 1] ?? 0;
      const until = ticks[index] ?? frames.length;
      if (until - from > 1) card.append('\\nStable at source ' + from + '–' + (until - 1) + ' · ' + (until - from) + ' cycles');
    }
    if (c !== cursor) card.append('\\nAt cursor (' + cursor + ')  ' + decodeRowAt(row, cursor).summary);
    positionCard(ev);
  }
  function positionCard(ev) {
    card.hidden = false;
    card.style.left = Math.max(4, ev.clientX + 16 + card.offsetWidth > innerWidth ? ev.clientX - card.offsetWidth - 12 : ev.clientX + 16) + 'px';
    card.style.top = Math.max(4, Math.min(innerHeight - card.offsetHeight - 6, ev.clientY + 14)) + 'px';
  }

  function selectCycle(c) {
    if (c < 0 || c >= frames.length) return;
    cursor = c;
    reveal();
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
      const nameSpan = document.createElement('span');
      nameSpan.textContent = inp.name + (inp.is_reset ? (inp.active_low ? ' (rst_n)' : ' (rst)') : '');
      const typeSpan = document.createElement('span');
      typeSpan.className = 'input-card-type';
      typeSpan.textContent = shortTypeName(inp.hw_type);
      head.appendChild(nameSpan);
      head.appendChild(typeSpan);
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
    if (ev.key === 'Escape') dismissCard();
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
      lastCursor = '';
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
      fitting = compact;
      cellW = 76;
      hidden.clear();
      scroll.scrollTop = scroll.scrollLeft = 0;
      render();
      reveal();
    } else if (msg.type === 'liveInit') {
      lastCursor = '';
      header = msg.header;
      inputsMeta = msg.inputs || [];
      inputState = {};
      applyFrames(msg.frame ? [msg.frame] : [], true);
      cursor = msg.cycle || 0;
      renderInputs();
      render();
    } else if (msg.type === 'liveUpdateFrame') {
      // Current cycle updated in-place (combinational update after setInput)
      const c = msg.cycle;
      if (c + 1 < frames.length) {
        timeline.length = frames.length = c + 1;
        resets.length = upperBound(resets, frames.length - 1);
      }
      if (msg.values) {
        timeline[c] = msg.values;
      }
      cursor = c;
      lastCursor = '';
      render();
    } else if (msg.type === 'liveAppendFrames') {
      const startCycle = msg.frames.length > 0 ? msg.frames[0].c : frames.length;
      if (startCycle < frames.length) {
        timeline.length = frames.length = startCycle;
        resets.length = upperBound(resets, frames.length - 1);
      }
      lastCursor = '';
      applyFrames(msg.frames, false);
      cursor = msg.cycle;
      render();
      // Auto-scroll timeline to reveal latest cycle
      const sc = $('timelineScroll');
      if (sc) sc.scrollLeft = sc.scrollWidth;
    } else if (msg.type === 'liveGoto') {
      cursor = msg.cycle;
      if (msg.values && cursor < frames.length) {
        timeline[cursor] = msg.values;
      }
      lastCursor = '';
      render();
      reveal();
    }
  });

  vscode.postMessage({ type: 'ready' });
})();
</script>
</body>
</html>`;
}
