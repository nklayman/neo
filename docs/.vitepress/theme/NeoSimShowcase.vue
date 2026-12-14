<script setup lang="ts">
import { computed, onBeforeUnmount, ref, watch } from 'vue'
import {
  buildFullTimeline,
  decodeHwValue,
  getSchemaChildren,
  hwTypeWidth,
  isExpandableType,
  neowaveToVcd,
  parseNeoWave,
  shortTypeName,
  type DecodedValue,
  type HwType,
  type NeoWaveSignal,
  type RadixMode,
} from './hwTypeDecode'
import { SIM_SHOWCASE_DEMOS, type SourceLineMeta } from './simDemos'

const props = withDefaults(
  defineProps<{
    compact?: boolean
  }>(),
  { compact: false },
)

const activeDemoId = ref(SIM_SHOWCASE_DEMOS[0].id)
const codePaneTab = ref<'neo' | 'rust'>('neo')
const cursor = ref(2)
const alignPipeline = ref(false)
const radix = ref<RadixMode>('auto')
const isPlaying = ref(false)
const failureTriggered = ref(false)
const hoveredLine = ref<SourceLineMeta | null>(null)
const expanded = ref<Set<string>>(new Set())

let playTimer: ReturnType<typeof setInterval> | null = null

const currentDemo = computed(
  () => SIM_SHOWCASE_DEMOS.find((d) => d.id === activeDemoId.value) ?? SIM_SHOWCASE_DEMOS[0],
)

const parsed = computed(() => parseNeoWave(currentDemo.value.neowave))
const timeline = computed(() => buildFullTimeline(parsed.value))
const cycleCount = computed(() => timeline.value.length)

function initDemoState() {
  stopPlay()
  failureTriggered.value = false
  hoveredLine.value = null
  cursor.value = 2
  const nextExp = new Set<string>()
  for (const sig of parsed.value.header.signals) {
    if (currentDemo.value.defaultExpandedSignals.includes(sig.name)) {
      nextExp.add(String(sig.id))
    }
  }
  expanded.value = nextExp
}

watch(activeDemoId, initDemoState, { immediate: true })

function stopPlay() {
  isPlaying.value = false
  if (playTimer) {
    clearInterval(playTimer)
    playTimer = null
  }
}

function togglePlay() {
  if (isPlaying.value) {
    stopPlay()
    return
  }
  isPlaying.value = true
  playTimer = setInterval(() => {
    cursor.value = (cursor.value + 1) % Math.max(1, cycleCount.value)
  }, 950)
}

onBeforeUnmount(stopPlay)

interface WaveRow {
  key: string
  sig: NeoWaveSignal
  path: string[]
  depth: number
  label: string
  hwType: HwType
  kind: string
  timingOffset: number
  hasTiming: boolean
  expandable: boolean
}

const rows = computed<WaveRow[]>(() => {
  const visible = new Set(currentDemo.value.defaultVisibleSignals)
  const sigMap = new Map(parsed.value.header.signals.map((s) => [s.name, s]))
  const orderedSigs: NeoWaveSignal[] = []
  for (const name of currentDemo.value.defaultVisibleSignals) {
    const s = sigMap.get(name)
    if (s) orderedSigs.push(s)
  }
  for (const s of parsed.value.header.signals) {
    if (!visible.has(s.name)) continue
  }

  const out: WaveRow[] = []
  function pushKids(sig: NeoWaveSignal, path: string[], depth: number, ty: HwType) {
    for (const k of getSchemaChildren(ty)) {
      const nextPath = [...path, k.key]
      const key = `${sig.id}:${nextPath.join('/')}`
      out.push({
        key,
        sig,
        path: nextPath,
        depth,
        label: k.label,
        hwType: k.hwType,
        kind: 'Field',
        timingOffset:
          sig.timing?.kind === 'SingleCycle' ? (sig.timing.offset ?? 0) : 0,
        hasTiming: sig.timing?.kind === 'SingleCycle',
        expandable: isExpandableType(k.hwType),
      })
      if (expanded.value.has(key)) {
        pushKids(sig, nextPath, depth + 1, k.hwType)
      }
    }
  }

  for (const sig of orderedSigs) {
    const key = String(sig.id)
    out.push({
      key,
      sig,
      path: [],
      depth: 0,
      label: sig.name,
      hwType: sig.hw_type,
      kind: sig.kind,
      timingOffset: sig.timing?.kind === 'SingleCycle' ? (sig.timing.offset ?? 0) : 0,
      hasTiming: sig.timing?.kind === 'SingleCycle',
      expandable: isExpandableType(sig.hw_type),
    })
    if (expanded.value.has(key)) {
      pushKids(sig, [], 1, sig.hw_type)
    }
  }
  return out
})

function toggleExpand(key: string) {
  const next = new Set(expanded.value)
  if (next.has(key)) next.delete(key)
  else next.add(key)
  expanded.value = next
}

function decodeRowAt(row: WaveRow, cycleIdx: number): DecodedValue {
  const eff = alignPipeline.value ? cycleIdx + row.timingOffset : cycleIdx
  if (eff < 0 || eff >= timeline.value.length) {
    return { kind: 'bits', summary: '·', rawHex: '0', width: 0, isBubble: true, missing: true }
  }
  const hex = timeline.value[eff][row.sig.id] ?? '0'
  let cur = decodeHwValue(hex, row.sig.hw_type, radix.value)
  for (const step of row.path) {
    if (cur.isBubble || !cur.children || cur.children.length === 0) {
      return { kind: 'union', summary: '—', rawHex: '0', width: hwTypeWidth(row.hwType), isBubble: true }
    }
    const child = cur.children.find((c) => c.label === step)
    if (!child) {
      return { kind: 'union', summary: '—', rawHex: '0', width: hwTypeWidth(row.hwType), isBubble: true }
    }
    cur = child.value
  }
  return cur
}

interface WaveSpan {
  start: number
  span: number
  dec: DecodedValue
  cssClass: string
}

function rowSpans(row: WaveRow): WaveSpan[] {
  const n = cycleCount.value
  const spans: WaveSpan[] = []
  let c = 0
  while (c < n) {
    const d0 = decodeRowAt(row, c)
    let span = 1
    while (c + span < n) {
      const dn = decodeRowAt(row, c + span)
      if (
        dn.summary === d0.summary &&
        Boolean(dn.missing) === Boolean(d0.missing) &&
        Boolean(dn.isBubble) === Boolean(d0.isBubble)
      ) {
        span++
      } else {
        break
      }
    }
    const is1Bit = !d0.missing && d0.width === 1 && (d0.kind === 'bits' || d0.kind === 'clock')
    let cssClass = 'cell-scalar'
    if (d0.missing) cssClass = 'cell-empty'
    else if (d0.isBubble) cssClass = 'cell-bubble'
    else if (is1Bit) cssClass = d0.summary === '1' ? 'cell-bit1' : 'cell-bit0'
    else if (d0.tagIndex !== undefined) cssClass = `cell-tag-${d0.tagIndex % 5}`
    spans.push({ start: c, span, dec: d0, cssClass })
    c += span
  }
  return spans
}

const inlineValuesBySignal = computed(() => {
  const map = new Map<string, DecodedValue>()
  for (const sig of parsed.value.header.signals) {
    const off = alignPipeline.value && sig.timing?.kind === 'SingleCycle' ? (sig.timing.offset ?? 0) : 0
    const eff = cursor.value + off
    if (eff < 0 || eff >= timeline.value.length) {
      map.set(sig.name, { kind: 'bits', summary: '·', rawHex: '0', width: 0, isBubble: true, missing: true })
    } else {
      map.set(sig.name, decodeHwValue(timeline.value[eff][sig.id] ?? '0', sig.hw_type, radix.value))
    }
  }
  return map
})

function triggerFailureReplay() {
  stopPlay()
  alignPipeline.value = false
  failureTriggered.value = true
  cursor.value = currentDemo.value.failureReplay.cycle
  // Expand the failing output signal if composite
  const failSig = parsed.value.header.signals.find(
    (s) => s.name === currentDemo.value.failureReplay.signal,
  )
  if (failSig && isExpandableType(failSig.hw_type)) {
    const next = new Set(expanded.value)
    next.add(String(failSig.id))
    expanded.value = next
  }
}

function downloadFile(filename: string, content: string, mime: string) {
  const blob = new Blob([content], { type: mime })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = filename
  a.click()
  URL.revokeObjectURL(url)
}

function downloadVcd() {
  const vcd = neowaveToVcd(parsed.value)
  downloadFile(`${currentDemo.value.id}.vcd`, vcd, 'text/plain')
}

function downloadNeoWave() {
  downloadFile(`${currentDemo.value.id}.neowave`, currentDemo.value.neowave + '\n', 'application/x-ndjson')
}

function stepCursor(delta: number) {
  stopPlay()
  const next = cursor.value + delta
  if (next >= 0 && next < cycleCount.value) {
    cursor.value = next
  }
}
</script>

<template>
  <section
    id="neo-sim-showcase"
    class="sim-showcase"
    :class="{ 'is-compact': props.compact }"
  >
    <div class="sim-showcase-inner">
      <div v-if="!props.compact" class="section-header">
        <span class="eyebrow">Native Simulation · Typed Waveforms · Rust Unit Tests</span>
        <h2>Simulate at native speed. Debug with real hardware types.</h2>
        <p class="section-lead">
          Neo compiles verified <code>SingleCycle</code> pipelines into fused C++20 simulators,
          writes rich typed <code>.neowave</code> traces (and standard <code>.vcd</code>), and
          generates type-safe Rust testbenches with automatic failure-replay waveforms.
          Click any cycle below — or toggle <strong>Align Pipeline</strong> — to inspect a real
          precompiled trace.
        </p>
      </div>

      <div class="showcase-card">
        <!-- Top Bar: Demo Picker + Controls -->
        <div class="top-bar">
          <div class="demo-tabs" role="tablist">
            <button
              v-for="demo in SIM_SHOWCASE_DEMOS"
              :key="demo.id"
              type="button"
              role="tab"
              class="demo-tab"
              :class="{ active: demo.id === activeDemoId }"
              :aria-selected="demo.id === activeDemoId"
              @click="activeDemoId = demo.id"
            >
              {{ demo.tab }}
            </button>
          </div>

          <div class="bar-controls">
            <button
              type="button"
              class="ctrl-btn align-btn"
              :class="{ active: alignPipeline }"
              title="Shift SingleCycle(+N) pipeline stages left by -N so each transaction lines up vertically"
              @click="alignPipeline = !alignPipeline"
            >
              <span class="dot-indicator" />
              Align Pipeline (SingleCycle)
            </button>

            <div class="step-group">
              <button
                type="button"
                class="ctrl-btn"
                :disabled="cursor <= 0"
                title="Previous cycle"
                @click="stepCursor(-1)"
              >
                ◀
              </button>
              <span class="cycle-pill">c = {{ cursor }} / {{ cycleCount - 1 }}</span>
              <button
                type="button"
                class="ctrl-btn"
                :disabled="cursor >= cycleCount - 1"
                title="Next cycle"
                @click="stepCursor(1)"
              >
                ▶
              </button>
              <button type="button" class="ctrl-btn" @click="togglePlay">
                {{ isPlaying ? 'Pause' : 'Play' }}
              </button>
            </div>

            <select v-model="radix" class="radix-select" aria-label="Numeric radix">
              <option value="auto">Radix: Auto</option>
              <option value="dec">Dec</option>
              <option value="hex">Hex</option>
              <option value="bin">Bin</option>
            </select>

            <button type="button" class="ctrl-btn subtle" @click="downloadNeoWave">
              .neowave
            </button>
            <button type="button" class="ctrl-btn subtle" @click="downloadVcd">
              .vcd
            </button>
          </div>
        </div>

        <p class="demo-subtitle">{{ currentDemo.subtitle }}</p>

        <!-- Split Pane: Source/Rust Test on left, Typed Waveform on right -->
        <div class="split-body">
          <!-- Left Pane: Neo Source with Live Inline Overlays & LSP Hover OR Rust neo-test -->
          <div class="code-pane">
            <div class="pane-tabs">
              <button
                type="button"
                class="pane-tab"
                :class="{ active: codePaneTab === 'neo' }"
                @click="codePaneTab = 'neo'"
              >
                .neo Source · Inline Overlays
              </button>
              <button
                type="button"
                class="pane-tab"
                :class="{ active: codePaneTab === 'rust' }"
                @click="codePaneTab = 'rust'"
              >
                Rust <code>neo-test</code>
              </button>
              <button
                type="button"
                class="replay-trigger"
                :class="{ triggered: failureTriggered }"
                @click="
                  codePaneTab = 'rust';
                  triggerFailureReplay()
                "
              >
                {{ failureTriggered ? 'Failure Replayed @ c=' + currentDemo.failureReplay.cycle : 'Simulate Test Failure →' }}
              </button>
            </div>

            <!-- .neo Source with live inline value annotations synced to cycle cursor -->
            <div v-if="codePaneTab === 'neo'" class="code-scroll">
              <div
                v-for="(line, idx) in currentDemo.neoLines"
                :key="idx"
                class="code-line"
                :class="{
                  'has-signal': Boolean(line.signal),
                  'is-failing':
                    failureTriggered && line.signal === currentDemo.failureReplay.signal,
                }"
                @mouseenter="line.lspHover ? (hoveredLine = line) : null"
                @mouseleave="hoveredLine === line ? (hoveredLine = null) : null"
              >
                <span class="line-no">{{ idx + 1 }}</span>
                <span class="line-text">{{ line.code || ' ' }}</span>
                <span
                  v-if="line.signal && inlineValuesBySignal.get(line.signal)"
                  class="inline-overlay"
                  :class="{
                    bubble: inlineValuesBySignal.get(line.signal)?.isBubble,
                    failing:
                      failureTriggered && line.signal === currentDemo.failureReplay.signal,
                  }"
                >
                  [c={{ cursor }}{{ alignPipeline ? ' aligned' : '' }}] =
                  {{ inlineValuesBySignal.get(line.signal)?.summary }}
                </span>
              </div>
              <div class="lsp-hover-bar">
                <template v-if="hoveredLine?.lspHover">
                  <span class="lsp-badge">LSP Hover</span>
                  <code class="lsp-sig">{{ hoveredLine.lspHover.signature }}</code>
                  <span class="lsp-detail">{{ hoveredLine.lspHover.detail }}</span>
                </template>
                <template v-else>
                  <span class="lsp-badge">VS Code</span>
                  <span class="lsp-detail">
                    Hover any port or register line to preview LSP type + timing info · Scrub cycles
                    to watch inline values update live
                  </span>
                </template>
              </div>
            </div>

            <!-- Rust neo-test tab -->
            <div v-else class="rust-pane">
              <pre class="rust-code"><code>{{ currentDemo.rustTestCode }}</code></pre>
              <div v-if="failureTriggered" class="panic-output">
                <div class="panic-title">
                  assertion `left == right` failed at cycle {{ currentDemo.failureReplay.cycle }}
                </div>
                <div class="panic-diff">
                  <span>  left: <strong>{{ currentDemo.failureReplay.actual }}</strong></span>
                  <span> right: {{ currentDemo.failureReplay.expected }}</span>
                </div>
                <div class="panic-wave-note">
                  [neo-test] Replayed through unfused TraceSim →
                  <code>{{ currentDemo.failureReplay.waveFile }}</code>
                </div>
              </div>
              <div v-else class="rust-hint">
                Passing runs execute on fused C++20 with zero waveform overhead. Click
                <strong>Simulate Test Failure →</strong> to see automatic panic-triggered replay.
              </div>
            </div>
          </div>

          <!-- Right Pane: Interactive .neowave Viewer -->
          <div class="wave-pane">
            <div class="wave-grid">
              <!-- Signal Tree Header + Rows -->
              <div class="sig-col">
                <div class="wave-header-cell sig-header">
                  <span>Signal</span>
                  <span class="cursor-tag">
                    @ c={{ cursor }}{{ alignPipeline ? ' (aligned)' : '' }}
                  </span>
                </div>
                <div
                  v-for="row in rows"
                  :key="row.key"
                  class="sig-row"
                  :class="{
                    'is-failing':
                      failureTriggered && row.depth === 0 && row.label === currentDemo.failureReplay.signal,
                  }"
                  :style="{ paddingLeft: 8 + row.depth * 14 + 'px' }"
                >
                  <button
                    v-if="row.expandable"
                    type="button"
                    class="exp-btn"
                    :aria-label="'Toggle ' + row.label"
                    @click="toggleExpand(row.key)"
                  >
                    {{ expanded.has(row.key) ? '▾' : '▸' }}
                  </button>
                  <span v-else class="exp-spacer" />

                  <span class="kind-dot" :class="'kind-' + row.kind" />
                  <span class="sig-label" :title="row.label + ': ' + shortTypeName(row.hwType)">
                    {{ row.label }}
                  </span>
                  <span v-if="row.depth === 0 && row.hasTiming" class="stage-tag">
                    +{{ row.timingOffset }}
                  </span>
                  <span
                    class="sig-cur-val"
                    :class="{ bubble: decodeRowAt(row, cursor).isBubble }"
                    :title="decodeRowAt(row, cursor).summary"
                  >
                    {{ decodeRowAt(row, cursor).summary }}
                  </span>
                </div>
              </div>

              <!-- Timeline Header + Waveform Lanes -->
              <div class="tl-col">
                <div class="tl-inner" :style="{ minWidth: cycleCount * 86 + 'px' }">
                  <div class="tl-ruler">
                    <button
                      v-for="c in cycleCount"
                      :key="c - 1"
                      type="button"
                      class="ruler-cell"
                      :class="{
                        active: c - 1 === cursor,
                        failing: failureTriggered && c - 1 === currentDemo.failureReplay.cycle,
                      }"
                      @click="
                        stopPlay();
                        cursor = c - 1
                      "
                    >
                      c{{ c - 1 }}
                    </button>
                  </div>

                  <div
                    v-for="row in rows"
                    :key="row.key"
                    class="tl-row"
                    :class="{
                      'is-failing':
                        failureTriggered && row.depth === 0 && row.label === currentDemo.failureReplay.signal,
                    }"
                  >
                    <div
                      v-for="sp in rowSpans(row)"
                      :key="sp.start"
                      class="wave-cell"
                      :class="sp.cssClass"
                      :style="{
                        left: (sp.start / cycleCount) * 100 + '%',
                        width: (sp.span / cycleCount) * 100 + '%',
                      }"
                      :title="row.label + ' @ c' + sp.start + ': ' + sp.dec.summary"
                      @click="
                        stopPlay();
                        cursor = sp.start
                      "
                    >
                      <span class="cell-text">
                        {{ sp.cssClass === 'cell-bit0' ? '' : sp.dec.summary }}
                      </span>
                    </div>
                  </div>

                  <!-- Active Cycle Cursor Bar -->
                  <div
                    class="cursor-bar"
                    :class="{ failing: failureTriggered && cursor === currentDemo.failureReplay.cycle }"
                    :style="{ left: ((cursor + 0.5) / cycleCount) * 100 + '%' }"
                  />
                </div>
              </div>
            </div>
          </div>
        </div>
      </div>

      <div v-if="!props.compact" class="showcase-links">
        <a href="/guide/simulation-and-testing" class="learn-link">
          Read the Simulation, Waveforms &amp; Rust Testing Guide →
        </a>
        <span class="link-sep">·</span>
        <a href="/guide/installation#neo-sim" class="learn-link">
          CLI Reference (<code>neo sim</code> &amp; <code>neo wave</code>)
        </a>
      </div>
    </div>
  </section>
</template>

<style scoped>
.sim-showcase {
  padding: 56px 24px 16px;
}

.sim-showcase.is-compact {
  padding: 16px 0;
}

.sim-showcase-inner {
  max-width: 1152px;
  margin: 0 auto;
}

.section-header {
  margin-bottom: 24px;
}

.eyebrow {
  display: inline-block;
  font-size: 12px;
  font-weight: 600;
  letter-spacing: 0.06em;
  text-transform: uppercase;
  color: var(--vp-c-brand-1);
  margin-bottom: 6px;
}

.section-header h2 {
  margin: 0 0 10px;
  font-size: 28px;
  line-height: 1.25;
  font-weight: 700;
  letter-spacing: -0.02em;
  border: none;
  padding: 0;
}

.section-lead {
  margin: 0;
  max-width: 74ch;
  font-size: 15.5px;
  line-height: 1.65;
  color: var(--vp-c-text-2);
}

.section-lead code {
  padding: 1px 5px;
  border-radius: 4px;
  background: var(--vp-code-bg);
  font-family: var(--vp-font-family-mono);
  font-size: 0.9em;
  color: var(--vp-code-color);
}

.showcase-card {
  border: 1px solid var(--vp-c-divider);
  border-radius: 10px;
  overflow: hidden;
  background: var(--vp-c-bg-soft);
}

.top-bar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  flex-wrap: wrap;
  gap: 10px;
  padding: 8px 14px;
  border-bottom: 1px solid var(--vp-c-divider);
  background: var(--vp-c-bg-elv);
}

.demo-tabs {
  display: flex;
  gap: 6px;
}

.demo-tab {
  padding: 5px 12px;
  border-radius: 6px;
  border: 1px solid transparent;
  font-size: 13px;
  font-weight: 500;
  color: var(--vp-c-text-2);
  background: transparent;
  cursor: pointer;
}

.demo-tab:hover {
  color: var(--vp-c-text-1);
  background: var(--vp-c-default-soft);
}

.demo-tab.active {
  color: var(--vp-c-brand-1);
  border-color: var(--vp-c-brand-1);
  background: var(--vp-c-brand-soft);
}

.bar-controls {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 8px;
}

.ctrl-btn {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  padding: 4px 10px;
  border-radius: 6px;
  border: 1px solid var(--vp-c-divider);
  background: var(--vp-c-bg);
  color: var(--vp-c-text-1);
  font-size: 12px;
  font-weight: 500;
  cursor: pointer;
}

.ctrl-btn:hover:not(:disabled) {
  border-color: var(--vp-c-brand-1);
  color: var(--vp-c-brand-1);
}

.ctrl-btn:disabled {
  opacity: 0.45;
  cursor: default;
}

.align-btn.active {
  border-color: var(--vp-c-brand-1);
  background: var(--vp-c-brand-soft);
  color: var(--vp-c-brand-1);
}

.dot-indicator {
  width: 7px;
  height: 7px;
  border-radius: 50%;
  background: var(--vp-c-text-3);
}

.align-btn.active .dot-indicator {
  background: var(--vp-c-brand-1);
}

.step-group {
  display: inline-flex;
  align-items: center;
  gap: 4px;
}

.cycle-pill {
  font-family: var(--vp-font-family-mono);
  font-size: 12px;
  padding: 2px 8px;
  border-radius: 4px;
  background: var(--vp-c-default-soft);
  color: var(--vp-c-text-1);
}

.radix-select {
  padding: 4px 8px;
  border-radius: 6px;
  border: 1px solid var(--vp-c-divider);
  background: var(--vp-c-bg);
  color: var(--vp-c-text-1);
  font-size: 12px;
}

.ctrl-btn.subtle {
  font-family: var(--vp-font-family-mono);
  font-size: 11.5px;
  color: var(--vp-c-text-2);
}

.demo-subtitle {
  margin: 0;
  padding: 9px 14px;
  font-size: 13px;
  color: var(--vp-c-text-2);
  border-bottom: 1px solid var(--vp-c-divider);
  background: var(--vp-c-bg);
}

.split-body {
  display: grid;
  grid-template-columns: 1fr;
}

@media (min-width: 960px) {
  .split-body {
    grid-template-columns: minmax(0, 1.02fr) minmax(0, 1.18fr);
  }
}

.code-pane {
  display: flex;
  flex-direction: column;
  border-bottom: 1px solid var(--vp-c-divider);
  background: var(--vp-code-block-bg);
  min-width: 0;
}

@media (min-width: 960px) {
  .code-pane {
    border-bottom: none;
    border-right: 1px solid var(--vp-c-divider);
  }
}

.pane-tabs {
  display: flex;
  align-items: center;
  gap: 6px;
  padding: 6px 10px;
  border-bottom: 1px solid var(--vp-c-divider);
  background: var(--vp-c-bg-elv);
  flex-wrap: wrap;
}

.pane-tab {
  padding: 3px 9px;
  border-radius: 5px;
  border: 1px solid transparent;
  font-size: 12px;
  font-weight: 500;
  color: var(--vp-c-text-2);
  background: transparent;
  cursor: pointer;
}

.pane-tab.active {
  color: var(--vp-c-text-1);
  background: var(--vp-c-default-soft);
}

.replay-trigger {
  margin-left: auto;
  padding: 3px 10px;
  border-radius: 5px;
  border: 1px solid var(--vp-c-danger-1);
  background: var(--vp-c-danger-soft);
  color: var(--vp-c-danger-1);
  font-size: 11.5px;
  font-weight: 600;
  cursor: pointer;
}

.replay-trigger.triggered {
  background: var(--vp-c-danger-1);
  color: #fff;
}

.code-scroll {
  display: flex;
  flex-direction: column;
  overflow-x: auto;
  padding: 10px 0 0;
  font-family: var(--vp-font-family-mono);
  font-size: 12px;
  line-height: 1.65;
  flex: 1;
}

.code-line {
  display: flex;
  align-items: baseline;
  white-space: pre;
  padding: 0 12px;
}

.code-line.has-signal {
  cursor: help;
}

.code-line.has-signal:hover {
  background: var(--vp-c-brand-soft);
}

.code-line.is-failing {
  background: var(--vp-c-danger-soft);
}

.line-no {
  width: 24px;
  text-align: right;
  margin-right: 12px;
  color: var(--vp-c-text-3);
  user-select: none;
  flex-shrink: 0;
  font-size: 11px;
}

.line-text {
  color: var(--vp-c-text-1);
}

.inline-overlay {
  margin-left: 14px;
  padding: 0 7px;
  border-radius: 4px;
  font-size: 11px;
  background: var(--vp-c-brand-soft);
  color: var(--vp-c-brand-1);
  white-space: nowrap;
}

.inline-overlay.bubble {
  background: var(--vp-c-default-soft);
  color: var(--vp-c-text-3);
  font-style: italic;
}

.inline-overlay.failing {
  background: var(--vp-c-danger-soft);
  color: var(--vp-c-danger-1);
  font-weight: 600;
}

.lsp-hover-bar {
  margin-top: auto;
  padding: 8px 12px;
  border-top: 1px solid var(--vp-c-divider);
  background: var(--vp-c-bg-elv);
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 8px;
  font-family: var(--vp-font-family-base);
  font-size: 12px;
}

.lsp-badge {
  font-size: 10.5px;
  font-weight: 600;
  padding: 1px 6px;
  border-radius: 4px;
  background: var(--vp-c-brand-soft);
  color: var(--vp-c-brand-1);
}

.lsp-sig {
  font-family: var(--vp-font-family-mono);
  font-size: 11.5px;
  color: var(--vp-c-text-1);
}

.lsp-detail {
  color: var(--vp-c-text-2);
  font-size: 11.5px;
}

.rust-pane {
  display: flex;
  flex-direction: column;
  flex: 1;
}

.rust-code {
  margin: 0;
  padding: 12px 14px;
  overflow-x: auto;
  font-family: var(--vp-font-family-mono);
  font-size: 12px;
  line-height: 1.55;
  color: var(--vp-c-text-1);
  flex: 1;
}

.panic-output {
  padding: 10px 14px;
  border-top: 2px solid var(--vp-c-danger-1);
  background: var(--vp-c-danger-soft);
  font-family: var(--vp-font-family-mono);
  font-size: 11.5px;
  line-height: 1.55;
}

.panic-title {
  font-weight: 700;
  color: var(--vp-c-danger-1);
}

.panic-diff {
  display: flex;
  flex-direction: column;
  margin: 4px 0;
  color: var(--vp-c-text-1);
}

.panic-wave-note {
  color: var(--vp-c-text-2);
  font-size: 11px;
}

.rust-hint {
  padding: 9px 14px;
  border-top: 1px solid var(--vp-c-divider);
  background: var(--vp-c-bg-elv);
  font-size: 12px;
  color: var(--vp-c-text-2);
}

/* Right Pane: Waveform Viewer */
.wave-pane {
  background: var(--vp-c-bg);
  min-width: 0;
  display: flex;
  flex-direction: column;
}

.wave-grid {
  display: flex;
  flex: 1;
  min-height: 300px;
}

.sig-col {
  width: 235px;
  flex-shrink: 0;
  border-right: 1px solid var(--vp-c-divider);
  background: var(--vp-c-bg-soft);
}

.wave-header-cell {
  height: 30px;
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 0 8px;
  border-bottom: 1px solid var(--vp-c-divider);
  background: var(--vp-c-bg-elv);
  font-size: 11px;
  font-weight: 600;
  color: var(--vp-c-text-2);
}

.cursor-tag {
  font-family: var(--vp-font-family-mono);
  color: var(--vp-c-brand-1);
  font-size: 10.5px;
}

.sig-row {
  height: 30px;
  display: flex;
  align-items: center;
  padding-right: 8px;
  border-bottom: 1px solid var(--vp-c-divider);
  font-family: var(--vp-font-family-mono);
  font-size: 11.5px;
  white-space: nowrap;
  overflow: hidden;
}

.sig-row.is-failing {
  background: var(--vp-c-danger-soft);
}

.exp-btn {
  width: 16px;
  height: 16px;
  padding: 0;
  border: none;
  background: transparent;
  color: var(--vp-c-text-2);
  cursor: pointer;
  flex-shrink: 0;
  font-size: 11px;
}

.exp-spacer {
  width: 16px;
  flex-shrink: 0;
}

.kind-dot {
  width: 6px;
  height: 6px;
  border-radius: 50%;
  margin-right: 5px;
  flex-shrink: 0;
}

.kind-PortInput {
  background: #38bdf8;
}
.kind-PortOutput {
  background: #22c55e;
}
.kind-Reg {
  background: #f59e0b;
}
.kind-Wire {
  background: #94a3b8;
}
.kind-Field {
  background: #a855f7;
}

.sig-label {
  overflow: hidden;
  text-overflow: ellipsis;
  color: var(--vp-c-text-1);
}

.stage-tag {
  margin-left: 4px;
  padding: 0 4px;
  border-radius: 3px;
  font-size: 9.5px;
  background: rgba(168, 85, 247, 0.16);
  color: #a855f7;
  flex-shrink: 0;
}

.sig-cur-val {
  margin-left: auto;
  padding-left: 6px;
  max-width: 96px;
  overflow: hidden;
  text-overflow: ellipsis;
  color: var(--vp-c-brand-1);
  font-size: 10.5px;
}

.sig-cur-val.bubble {
  color: var(--vp-c-text-3);
  font-style: italic;
}

.tl-col {
  flex: 1;
  overflow-x: auto;
  position: relative;
}

.tl-inner {
  position: relative;
}

.tl-ruler {
  height: 30px;
  display: flex;
  border-bottom: 1px solid var(--vp-c-divider);
  background: var(--vp-c-bg-elv);
}

.ruler-cell {
  flex: 1;
  border: none;
  border-right: 1px solid var(--vp-c-divider);
  background: transparent;
  font-family: var(--vp-font-family-mono);
  font-size: 11px;
  color: var(--vp-c-text-2);
  cursor: pointer;
}

.ruler-cell:hover {
  background: var(--vp-c-default-soft);
}

.ruler-cell.active {
  background: var(--vp-c-brand-soft);
  color: var(--vp-c-brand-1);
  font-weight: 700;
}

.ruler-cell.failing {
  border-bottom: 2px solid var(--vp-c-danger-1);
  color: var(--vp-c-danger-1);
}

.tl-row {
  height: 30px;
  position: relative;
  border-bottom: 1px solid var(--vp-c-divider);
}

.tl-row.is-failing {
  background: var(--vp-c-danger-soft);
}

.wave-cell {
  position: absolute;
  top: 4px;
  height: 22px;
  padding: 0 6px;
  display: flex;
  align-items: center;
  border-radius: 4px;
  font-family: var(--vp-font-family-mono);
  font-size: 10.5px;
  overflow: hidden;
  white-space: nowrap;
  cursor: pointer;
  border: 1px solid var(--vp-c-divider);
  box-sizing: border-box;
}

.cell-text {
  overflow: hidden;
  text-overflow: ellipsis;
}

.cell-scalar {
  background: rgba(14, 165, 233, 0.14);
  border-color: rgba(14, 165, 233, 0.45);
  color: var(--vp-c-text-1);
}

.cell-bit0 {
  top: 20px;
  height: 6px;
  border: none;
  border-bottom: 2px solid #0ea5e9;
  border-radius: 0;
  background: transparent;
  padding: 0;
}

.cell-bit1 {
  top: 5px;
  height: 20px;
  border: none;
  border-top: 2px solid #22c55e;
  border-left: 1px solid rgba(34, 197, 94, 0.45);
  border-radius: 0;
  background: rgba(34, 197, 94, 0.14);
  color: #16a34a;
  font-size: 10px;
}

.dark .cell-bit1 {
  color: #4ade80;
}

.cell-bubble {
  background: repeating-linear-gradient(
    -45deg,
    rgba(128, 128, 128, 0.06),
    rgba(128, 128, 128, 0.06) 4px,
    rgba(128, 128, 128, 0.14) 4px,
    rgba(128, 128, 128, 0.14) 8px
  );
  border-style: dashed;
  border-color: rgba(128, 128, 128, 0.35);
  color: var(--vp-c-text-3);
  font-style: italic;
}

.cell-empty {
  background: transparent;
  border: 1px dotted rgba(128, 128, 128, 0.22);
  color: var(--vp-c-text-3);
}

.cell-tag-0 {
  background: rgba(59, 130, 246, 0.16);
  border-color: rgba(59, 130, 246, 0.55);
}
.cell-tag-1 {
  background: rgba(34, 197, 94, 0.16);
  border-color: rgba(34, 197, 94, 0.55);
}
.cell-tag-2 {
  background: rgba(245, 158, 11, 0.18);
  border-color: rgba(245, 158, 11, 0.6);
}
.cell-tag-3 {
  background: rgba(168, 85, 247, 0.18);
  border-color: rgba(168, 85, 247, 0.55);
}
.cell-tag-4 {
  background: rgba(236, 72, 153, 0.16);
  border-color: rgba(236, 72, 153, 0.55);
}

.cursor-bar {
  position: absolute;
  top: 0;
  bottom: 0;
  width: 2px;
  background: var(--vp-c-brand-1);
  pointer-events: none;
  z-index: 4;
}

.cursor-bar.failing {
  background: var(--vp-c-danger-1);
}

.showcase-links {
  margin-top: 14px;
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 10px;
  font-size: 14px;
}

.learn-link {
  color: var(--vp-c-brand-1);
  font-weight: 500;
  text-decoration: none;
}

.learn-link:hover {
  text-decoration: underline;
}

.link-sep {
  color: var(--vp-c-text-3);
}
</style>
