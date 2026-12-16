<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, shallowRef, watch } from 'vue'
import { useData } from 'vitepress'
import { neowaveToVcd, parseNeoWave } from '../../../vscode-extension/src/hw_type_decode'
import {
  annotateSource,
  buildInlineValueIndex,
  type InlineAnnotation,
  type SignalInlineValue,
} from '../../../vscode-extension/src/inline_values'
import type { WaveViewOptions } from '../../../vscode-extension/src/wave_webview_html'
import { SIM_SHOWCASE_DEMOS, type SourceLineMeta } from './simDemos'
import { data as highlighted } from './simDemos.data.mts'
import { data as viewerHtml } from './waveViewer.data.mts'

// Hosts the VS Code extension's own waveform viewer, and shows the values it
// reports beside the source using the extension's own matching rules.
const props = withDefaults(defineProps<{ compact?: boolean }>(), {
  compact: false,
})

const { isDark } = useData()

const activeDemoId = ref(SIM_SHOWCASE_DEMOS[0].id)
const codePaneTab = ref<'neo' | 'rust'>('neo')
const failureTriggered = ref(false)
const hoveredLine = shallowRef<SourceLineMeta | null>(null)
const showFullControls = ref(!props.compact)

const viewer = ref<HTMLIFrameElement | null>(null)
const viewerReady = ref(false)
const cycle = ref(0)
const values = ref<SignalInlineValue[]>([])

const currentDemo = computed(
  () => SIM_SHOWCASE_DEMOS.find((d) => d.id === activeDemoId.value) ?? SIM_SHOWCASE_DEMOS[0],
)
const hoverLines = computed(() => currentDemo.value.neoLines.filter(line => line.lspHover))
const trace = computed(() => parseNeoWave(currentDemo.value.neowave))

const annotations = computed(() => {
  const found = annotateSource(
    currentDemo.value.neoLines.map((line) => line.code),
    buildInlineValueIndex(values.value),
    cycle.value,
    trace.value.header.top,
  )
  return new Map<number, InlineAnnotation>(found.map((a) => [a.line, a]))
})

function isFailing(line: number) {
  return (
    failureTriggered.value &&
    annotations.value.get(line)?.name === currentDemo.value.failureReplay.signal
  )
}

function post(message: unknown) {
  viewer.value?.contentWindow?.postMessage(message, '*')
}

function postTheme() {
  post({ type: 'theme', dark: isDark.value })
}

function openTrace(view: WaveViewOptions) {
  const { header, frames } = trace.value
  post({ type: 'loadWave', header, frames, view })
}

function openDemo() {
  failureTriggered.value = false
  hoveredLine.value = null
  openTrace({
    cursor: 2,
    expanded: currentDemo.value.expanded,
    compact: !showFullControls.value,
  })
}

function runFailingTest() {
  const { cycle, signal } = currentDemo.value.failureReplay
  failureTriggered.value = true
  openTrace({
    cursor: cycle,
    expanded: [...currentDemo.value.expanded, signal],
    compact: !showFullControls.value,
  })
}

function toggleCompactControls() {
  showFullControls.value = !showFullControls.value
  openTrace({
    cursor: cycle.value,
    expanded: currentDemo.value.expanded,
    compact: !showFullControls.value,
  })
}

function onMessage(event: MessageEvent) {
  if (!viewer.value || event.source !== viewer.value.contentWindow) return
  const message = event.data
  if (message.type === 'ready') {
    postTheme()
    openDemo()
    viewerReady.value = true
  } else if (message.type === 'cursorChanged') {
    cycle.value = message.cycle
    values.value = message.values
  } else if (message.type === 'exportVcd') {
    downloadFile(`${currentDemo.value.id}.vcd`, neowaveToVcd(trace.value), 'text/plain')
  }
}

onMounted(() => {
  window.addEventListener('message', onMessage)
  // Set here rather than in the template, so the page's HTML doesn't include a copy
  if (viewer.value) viewer.value.srcdoc = viewerHtml
})
onBeforeUnmount(() => window.removeEventListener('message', onMessage))

watch(activeDemoId, () => {
  // Don't match the previous trace's values against the new source
  values.value = []
  openDemo()
})
watch(isDark, postTheme)

function downloadFile(filename: string, content: string, mime: string) {
  const blob = new Blob([content], { type: mime })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = filename
  a.click()
  URL.revokeObjectURL(url)
}

function downloadNeoWave() {
  downloadFile(
    `${currentDemo.value.id}.neowave`,
    currentDemo.value.neowave + '\n',
    'application/x-ndjson',
  )
}
</script>

<template>
  <div class="sim-showcase" :class="{ 'is-compact': props.compact && !showFullControls }">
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

        <div class="top-actions">
          <button
            v-if="props.compact"
            type="button"
            class="ctrl-btn"
            @click="toggleCompactControls"
          >
            {{ showFullControls ? 'Compact toolbar' : 'All viewer controls' }}
          </button>
          <button type="button" class="ctrl-btn" @click="downloadNeoWave">
            Download .neowave
          </button>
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
                    'has-hover': line.lspHover,
                    'is-failing': isFailing(idx),
                  }"
                  @mouseenter="line.lspHover ? (hoveredLine = line) : null"
                  @mouseleave="hoveredLine === line ? (hoveredLine = null) : null"
                >
                  <span class="line-text" v-html="highlighted[activeDemoId].neoLines[idx] || ' '" />
                  <span
                    v-if="annotations.has(idx)"
                    class="inline-overlay"
                    :class="{ bubble: annotations.get(idx)?.isBubble, failing: isFailing(idx) }"
                    >{{ annotations.get(idx)?.text }}</span
                  >
                </div>
              </div>
            </div>
            <div class="pane-footer source-footer">
              <div
                v-for="line in hoverLines"
                :key="line.code"
                class="source-detail"
                :class="{ inactive: hoveredLine !== line }"
              >
                <code>{{ line.lspHover?.signature }}</code>
                <span>{{ line.lspHover?.detail }}</span>
              </div>
              <span :class="{ inactive: hoveredLine?.lspHover }">
                The highlighted values are a real editor feature: Neo's VS Code extension shows them
                in your source as you move through a waveform or live simulation.
                Hover a declaration to see its type and timing.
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
          <iframe
            ref="viewer"
            class="viewer"
            :class="{ ready: viewerReady }"
            sandbox="allow-scripts"
            title="Waveform viewer"
          />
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
  border-radius: 10px;
  background: var(--vp-c-bg);
  box-shadow: var(--vp-shadow-2);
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
  gap: 6px 20px;
  padding: 0 20px;
  border-bottom: 1px solid var(--vp-c-divider);
  background: var(--vp-c-bg-soft);
}

/* Same tabs as the hero example */
.tabs {
  display: flex;
  gap: 24px;
  max-width: 100%;
  overflow-x: auto;
}

.tab {
  flex: none;
  padding: 10px 0;
  border-bottom: 2px solid transparent;
  font-size: 14px;
  font-weight: 500;
  color: var(--vp-c-text-2);
  cursor: pointer;
  transition: color 0.15s ease, border-color 0.15s ease;
}

.tab:hover {
  color: var(--vp-c-text-1);
}

.tab[aria-pressed='true'] {
  border-bottom-color: var(--vp-c-brand-1);
  color: var(--vp-c-text-1);
}

.ctrl-btn {
  flex: none;
  padding: 3px 10px;
  border: 1px solid var(--vp-c-border);
  border-radius: 6px;
  background: var(--vp-c-bg);
  font-size: 13px;
  font-weight: 500;
  color: var(--vp-c-text-1);
  cursor: pointer;
  transition: border-color 0.15s ease, color 0.15s ease, background-color 0.15s ease;
}

.top-actions {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 8px;
}

.top-bar .ctrl-btn {
  margin: 6px 0;
}

.ctrl-btn:hover {
  border-color: var(--vp-c-brand-1);
  color: var(--vp-c-brand-1);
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

/* Share one grid cell so the tallest wrapped detail reserves space even when hidden. */
.source-footer {
  display: grid;
  grid-template-columns: minmax(0, 1fr);
  overflow-wrap: anywhere;
}

.source-footer > * {
  grid-area: 1 / 1;
}

.source-footer .inactive {
  visibility: hidden;
}

.source-detail {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 8px 16px;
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

/* Hidden until the theme is applied, so it doesn't flash white on a dark page */
.viewer {
  flex: 1;
  width: 100%;
  min-height: 440px;
  border: 0;
  visibility: hidden;
}

.viewer.ready {
  visibility: visible;
}

@container (max-width: 639px) {
  .top-bar,
  .pane-header {
    padding: 0 14px;
  }

  .tabs {
    gap: 16px;
  }

  .code-scroll {
    padding: 12px 0;
    font-size: 12px;
    line-height: 20px;
  }

  .code-line {
    min-height: 20px;
    padding: 0 14px;
  }

  .rust-code {
    padding: 12px 14px;
  }

  .pane-footer {
    padding: 10px 14px;
    font-size: 13px;
  }

  .panic-output {
    padding: 10px 14px;
    font-size: 12px;
  }

  .viewer {
    min-height: 380px;
  }

  .sim-showcase.is-compact .viewer {
    min-height: 320px;
  }
}
</style>
