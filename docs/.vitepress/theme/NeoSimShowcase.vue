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
import { data as highlighted } from './simDemos.data.mts'

defineProps<{
  /** Adds playback, radix, export, and type-hover controls (used in the guide). */
  detailed?: boolean
}>()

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

function runFailingTest() {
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
  <div class="sim-showcase" :class="{ detailed }">
    <div class="showcase-card">
      <div class="top-bar">
        <div class="tabs" role="group" aria-label="Example design">
          <button
            v-for="demo in SIM_SHOWCASE_DEMOS"
            :key="demo.id"
            type="button"
            class="tab"
            :aria-pressed="demo.id === activeDemoId"
            @click="activeDemoId = demo.id"
          >
            {{ demo.tab }}
          </button>
        </div>

        <div class="bar-controls">
          <template v-if="detailed">
            <div class="step-group">
              <button
                type="button"
                class="ctrl-btn"
                :disabled="cursor <= 0"
                aria-label="Previous cycle"
                @click="stepCursor(-1)"
              >
                ◀
              </button>
              <button type="button" class="ctrl-btn" @click="togglePlay">
                {{ isPlaying ? 'Pause' : 'Play' }}
              </button>
              <button
                type="button"
                class="ctrl-btn"
                :disabled="cursor >= cycleCount - 1"
                aria-label="Next cycle"
                @click="stepCursor(1)"
              >
                ▶
              </button>
            </div>

            <select v-model="radix" class="radix-select" aria-label="Number format">
              <option value="auto">Auto</option>
              <option value="dec">Decimal</option>
              <option value="hex">Hex</option>
              <option value="bin">Binary</option>
            </select>

            <button type="button" class="ctrl-btn" @click="downloadNeoWave">
              Download .neowave
            </button>
            <button type="button" class="ctrl-btn" @click="downloadVcd">
              Download .vcd
            </button>
          </template>

          <label class="align-toggle">
            <input v-model="alignPipeline" type="checkbox" />
            Align pipeline stages
          </label>
        </div>
      </div>

      <div class="split-body">
        <!-- Neo source with the value of each signal at the selected cycle, or its Rust test -->
        <div class="code-pane">
          <div class="pane-header tabs" role="group" aria-label="Source file">
            <button
              type="button"
              class="tab"
              :aria-pressed="codePaneTab === 'neo'"
              @click="codePaneTab = 'neo'"
            >
              Neo source
            </button>
            <button
              type="button"
              class="tab"
              :aria-pressed="codePaneTab === 'rust'"
              @click="codePaneTab = 'rust'"
            >
              Rust test
            </button>
          </div>

          <template v-if="codePaneTab === 'neo'">
            <div class="code-scroll" tabindex="0" role="region" aria-label="Neo source code">
              <div class="code-lines">
                <div
                  v-for="(line, idx) in currentDemo.neoLines"
                  :key="idx"
                  class="code-line"
                  :class="{
                    'has-hover': detailed && line.lspHover,
                    'is-failing':
                      failureTriggered && line.signal === currentDemo.failureReplay.signal,
                  }"
                  @mouseenter="line.lspHover ? (hoveredLine = line) : null"
                  @mouseleave="hoveredLine === line ? (hoveredLine = null) : null"
                >
                  <span class="line-text" v-html="highlighted[activeDemoId].neoLines[idx] || ' '" />
                  <span
                    v-if="line.signal && inlineValuesBySignal.get(line.signal)"
                    class="inline-overlay"
                    :class="{
                      bubble: inlineValuesBySignal.get(line.signal)?.isBubble,
                      failing:
                        failureTriggered && line.signal === currentDemo.failureReplay.signal,
                    }"
                  >
                    [{{ parsed.header.top }} c={{ cursor }}] = {{ inlineValuesBySignal.get(line.signal)?.summary }}
                  </span>
                </div>
              </div>
            </div>
            <div class="pane-footer">
              <template v-if="detailed && hoveredLine?.lspHover">
                <code>{{ hoveredLine.lspHover.signature }}</code>
                <span>{{ hoveredLine.lspHover.detail }}</span>
              </template>
              <span v-else>
                The highlighted values are a real editor feature: Neo's VS Code extension shows them
                in your source as you move through a waveform or live simulation.
                <template v-if="detailed">Hover a declaration to see its type and timing.</template>
              </span>
            </div>
          </template>

          <template v-else>
            <div
              class="code-scroll rust-code"
              tabindex="0"
              role="region"
              aria-label="Rust test code"
              v-html="highlighted[activeDemoId].rust"
            />
            <div v-if="failureTriggered" class="panic-output" role="status">
              <p class="panic-title">
                assertion `left == right` failed at cycle {{ currentDemo.failureReplay.cycle }}
              </p>
              <p>&nbsp;left: {{ currentDemo.failureReplay.actual }}</p>
              <p>right: {{ currentDemo.failureReplay.expected }}</p>
              <p>waveform: {{ currentDemo.failureReplay.waveFile }}</p>
            </div>
            <div v-else class="pane-footer">
              <span>The last assertion is wrong. A failing test saves its waveform.</span>
              <button type="button" class="ctrl-btn" @click="runFailingTest">
                Show the failure
              </button>
            </div>
          </template>
        </div>

        <div class="wave-pane">
        <div class="wave-grid">
          <!-- Signal Tree Header + Rows -->
          <div class="sig-col">
            <div class="wave-header-cell sig-header">
              <span>Signal</span>
            </div>
            <div
              v-for="row in rows"
              :key="row.key"
              class="sig-row"
              :class="{
                'is-failing':
                  failureTriggered && row.depth === 0 && row.label === currentDemo.failureReplay.signal,
              }"
              :style="{ paddingLeft: 12 + row.depth * 14 + 'px' }"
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

              <span class="sig-label" :title="row.label + ': ' + shortTypeName(row.hwType)">
                {{ row.label }}
              </span>
              <span
                v-if="row.depth === 0 && row.hasTiming"
                class="stage-tag"
                :title="`Pipeline stage t + ${row.timingOffset}`"
              >
                +{{ row.timingOffset }}
              </span>
              <span
                v-if="detailed"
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
            <div class="tl-inner" :style="{ minWidth: cycleCount * 76 + 'px' }">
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
                :style="{ left: (cursor / cycleCount) * 100 + '%', width: 100 / cycleCount + '%' }"
              />
            </div>
          </div>
        </div>
          <p class="pane-footer">{{ currentDemo.caption }}</p>
        </div>
      </div>
    </div>
  </div>
</template>

<style scoped>
/* Layout follows the card's own width: the guide column is much narrower than the home page */
.sim-showcase {
  container-type: inline-size;
}

.showcase-card {
  overflow: hidden;
  border: 1px solid var(--vp-c-divider);
  border-radius: 8px;
  background: var(--vp-c-bg);
  font-size: 13px;
  line-height: 1.5;
}

.sim-showcase p {
  margin: 0;
  line-height: inherit;
}

.sim-showcase button:focus-visible,
.code-scroll:focus-visible {
  outline: 2px solid var(--vp-c-brand-1);
  outline-offset: -2px;
}

.top-bar {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 0 24px;
  padding: 0 20px;
  border-bottom: 1px solid var(--vp-c-divider);
}

/* Same tabs as the hero example */
.tabs {
  display: flex;
  gap: 24px;
}

.tab {
  padding: 10px 0;
  border-bottom: 2px solid transparent;
  font-size: 14px;
  font-weight: 500;
  color: var(--vp-c-text-2);
}

.tab:hover {
  color: var(--vp-c-text-1);
}

.tab[aria-pressed='true'] {
  border-bottom-color: var(--vp-c-brand-1);
  color: var(--vp-c-text-1);
}

.bar-controls {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 8px 12px;
  padding: 6px 0;
}

.step-group {
  display: flex;
  gap: 4px;
}

.align-toggle {
  display: flex;
  align-items: center;
  gap: 8px;
  font-size: 14px;
  font-weight: 500;
  cursor: pointer;
}

.align-toggle input {
  width: 16px;
  height: 16px;
  accent-color: var(--vp-c-brand-3);
}

.ctrl-btn,
.radix-select {
  flex: none;
  padding: 3px 10px;
  border: 1px solid var(--vp-c-border);
  border-radius: 6px;
  background: var(--vp-c-bg);
  font-size: 13px;
  font-weight: 500;
  color: var(--vp-c-text-1);
}

.ctrl-btn:hover:not(:disabled) {
  border-color: var(--vp-c-brand-1);
  color: var(--vp-c-brand-1);
}

.ctrl-btn:disabled {
  opacity: 0.45;
}

.split-body {
  display: grid;
  grid-template-columns: minmax(0, 1fr);
}

.code-pane,
.wave-pane {
  display: flex;
  flex-direction: column;
  min-width: 0;
}

.code-pane {
  border-bottom: 1px solid var(--vp-c-divider);
  background: var(--vp-code-block-bg);
}

@container (min-width: 900px) {
  .split-body {
    grid-template-columns: minmax(0, 5fr) minmax(0, 7fr);
  }

  .code-pane {
    border-right: 1px solid var(--vp-c-divider);
    border-bottom: 0;
  }
}

.pane-header {
  padding: 0 20px;
  border-bottom: 1px solid var(--vp-c-divider);
}

.pane-header .tab {
  padding: 7px 0;
  font-size: 13px;
}

.code-scroll {
  flex: 1;
  overflow-x: auto;
  padding: 14px 0;
  font-family: var(--vp-font-family-mono);
  font-size: 13px;
  line-height: 22px;
}

.code-lines {
  width: max-content;
  min-width: 100%;
}

.code-line {
  min-height: 22px;
  padding: 0 20px;
  white-space: pre;
}

.code-line.has-hover:hover {
  background: var(--vp-c-default-soft);
}

.code-line.is-failing {
  background: var(--vp-c-danger-soft);
}

.code-scroll :deep(.line span) {
  color: var(--shiki-light);
}

.dark .code-scroll :deep(.line span) {
  color: var(--shiki-dark);
}

.rust-code {
  padding: 14px 20px;
}

.rust-code :deep(pre) {
  margin: 0;
  background: transparent !important;
}

.rust-code :deep(code) {
  padding: 0;
  background: transparent;
  font: inherit;
}

.inline-overlay {
  display: inline-block;
  white-space: nowrap;
  margin-left: 16px;
  padding: 0 7px;
  line-height: 18px;
  border-radius: 4px;
  background: var(--vp-c-brand-soft);
  font-size: 12px;
  color: var(--vp-c-brand-1);
}

.inline-overlay.bubble {
  background: var(--vp-c-default-soft);
  color: var(--vp-c-text-2);
}

.inline-overlay.failing {
  background: var(--vp-c-danger-soft);
  color: var(--vp-c-danger-1);
}

.pane-footer {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 8px 16px;
  padding: 12px 20px;
  border-top: 1px solid var(--vp-c-divider);
  font-size: 14px;
  color: var(--vp-c-text-2);
}

.panic-output {
  padding: 12px 20px;
  border-top: 1px solid var(--vp-c-divider);
  background: var(--vp-c-danger-soft);
  font-family: var(--vp-font-family-mono);
  font-size: 13px;
  line-height: 1.6;
  overflow-wrap: anywhere;
}

.panic-title {
  font-weight: 600;
  color: var(--vp-c-danger-1);
}

/* Waveform viewer */
.wave-grid {
  display: flex;
  flex: 1;
}

.sig-col {
  width: 176px;
  flex-shrink: 0;
  border-right: 1px solid var(--vp-c-divider);
}

.wave-header-cell {
  height: 36px;
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 0 12px;
  border-bottom: 1px solid var(--vp-c-divider);
  background: var(--vp-code-block-bg);
  font-size: 13px;
  font-weight: 500;
  color: var(--vp-c-text-2);
}

.sig-row {
  height: 36px;
  display: flex;
  align-items: center;
  padding-right: 8px;
  border-bottom: 1px solid var(--vp-c-divider);
  font-family: var(--vp-font-family-mono);
  font-size: 13px;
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
  font-size: 12px;
}

.exp-spacer {
  width: 16px;
  flex-shrink: 0;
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
  font-size: 12px;
  background: var(--vp-c-default-soft);
  color: var(--vp-c-text-2);
  flex-shrink: 0;
}

.detailed .sig-col {
  width: 235px;
}

@container (max-width: 600px) {
  .detailed .sig-col {
    width: 150px;
  }

  .sig-cur-val {
    display: none;
  }
}

.sig-cur-val {
  margin-left: auto;
  padding-left: 6px;
  max-width: 96px;
  overflow: hidden;
  text-overflow: ellipsis;
  color: var(--vp-c-brand-1);
  font-size: 12px;
}

.sig-cur-val.bubble {
  color: var(--vp-c-text-3);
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
  height: 36px;
  display: flex;
  border-bottom: 1px solid var(--vp-c-divider);
  background: var(--vp-code-block-bg);
}

.ruler-cell {
  flex: 1;
  border: none;
  border-right: 1px solid var(--vp-c-divider);
  background: transparent;
  font-family: var(--vp-font-family-mono);
  font-size: 12px;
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
  height: 36px;
  position: relative;
  border-bottom: 1px solid var(--vp-c-divider);
}

.tl-row.is-failing {
  background: var(--vp-c-danger-soft);
}

.wave-cell {
  position: absolute;
  top: 5px;
  height: 25px;
  padding: 0 6px;
  display: flex;
  align-items: center;
  border-radius: 4px;
  font-family: var(--vp-font-family-mono);
  font-size: 12px;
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
  top: 24px;
  height: 6px;
  border: none;
  border-bottom: 2px solid #0ea5e9;
  border-radius: 0;
  background: transparent;
  padding: 0;
}

.cell-bit1 {
  top: 5px;
  height: 25px;
  border: none;
  border-top: 2px solid #22c55e;
  border-left: 1px solid rgba(34, 197, 94, 0.45);
  border-radius: 0;
  background: rgba(34, 197, 94, 0.14);
  color: #16a34a;
  font-size: 12px;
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
  background: var(--vp-c-brand-soft);
  pointer-events: none;
}

.cursor-bar.failing {
  background: var(--vp-c-danger-soft);
}
</style>
