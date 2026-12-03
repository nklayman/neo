<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { useData, withBase } from 'vitepress'
import type * as Monaco from 'monaco-editor'
import { PLAYGROUND_EXAMPLES } from './examples'
import {
  OUTPUT_FORMATS,
  type CompileResult,
  type LspDiagnostic,
  type OutputFormat,
  type WasmLoadProgress,
} from './types'
import {
  NEO_DARK_THEME,
  NEO_LANGUAGE_ID,
  NEO_LIGHT_THEME,
  configureNeoMonaco,
} from './monacoNeo'
import {
  NeoWasmClient,
  applyLspDiagnostics,
  registerNeoLspProviders,
} from './lspClient'

const ACTIVE_DOC_URI = 'file:///playground/main.neo'
const COMPILE_DEBOUNCE_MS = 180

const { isDark } = useData()

const selectedExampleId = ref<string>(PLAYGROUND_EXAMPLES[0]?.id ?? '')
const selectedFormat = ref<OutputFormat>('sv')

const currentExample = computed(
  () =>
    PLAYGROUND_EXAMPLES.find((ex) => ex.id === selectedExampleId.value) ??
    PLAYGROUND_EXAMPLES[0],
)

const currentFormatInfo = computed(
  () =>
    OUTPUT_FORMATS.find((fmt) => fmt.id === selectedFormat.value) ??
    OUTPUT_FORMATS[0],
)

const wasmStatus = ref<'idle' | 'loading' | 'ready' | 'error'>('idle')
const wasmError = ref<string | null>(null)
const loadProgress = ref<WasmLoadProgress | null>(null)

const isEdited = ref(false)
const isCompiling = ref(false)
const copied = ref(false)
const lspDiagnostics = ref<LspDiagnostic[]>([])
const compileErrorText = ref<string | null>(null)
const liveOutputs = ref<Partial<Record<OutputFormat, string>>>({})
const editorReady = ref(false)

const sourceContainerRef = ref<HTMLElement | null>(null)
const outputContainerRef = ref<HTMLElement | null>(null)

let monacoMod: typeof Monaco | null = null
let sourceEditor: Monaco.editor.IStandaloneCodeEditor | null = null
let outputEditor: Monaco.editor.IStandaloneCodeEditor | null = null
let sourceModel: Monaco.editor.ITextModel | null = null
let outputModel: Monaco.editor.ITextModel | null = null
let client: NeoWasmClient | null = null
let lspProviderDisposables: Monaco.IDisposable[] = []
let editorDisposables: Monaco.IDisposable[] = []
let docVersion = 1
let compileTimer: ReturnType<typeof setTimeout> | null = null
let compileRequestSeq = 0
let suppressModelChange = false
let copyTimer: ReturnType<typeof setTimeout> | null = null

const errorCount = computed(
  () =>
    lspDiagnostics.value.filter((d) => (d.severity ?? 1) === 1).length,
)

const warningCount = computed(
  () =>
    lspDiagnostics.value.filter((d) => d.severity === 2).length,
)

const activeOutputText = computed(() => {
  if (wasmStatus.value === 'ready') {
    const live = liveOutputs.value[selectedFormat.value]
    if (live !== undefined) return live
  }
  return currentExample.value?.precompiled[selectedFormat.value] ?? ''
})

const progressLabel = computed(() => {
  const prog = loadProgress.value
  if (!prog) return 'Loading…'
  if (prog.stage === 'initializing') return 'Initializing…'
  if (prog.total && prog.total > 0) {
    const pct = Math.min(100, Math.round((prog.loaded / prog.total) * 100))
    return `Downloading ${pct}%`
  }
  const loadedMb = (prog.loaded / (1024 * 1024)).toFixed(1)
  return `Downloading ${loadedMb} MB`
})

const progressPercent = computed(() => {
  const prog = loadProgress.value
  if (!prog) return null
  if (prog.stage === 'initializing') return 100
  if (prog.total && prog.total > 0) {
    return Math.min(100, Math.round((prog.loaded / prog.total) * 100))
  }
  return null
})

function currentTheme(): string {
  return isDark.value ? NEO_DARK_THEME : NEO_LIGHT_THEME
}

function syncOutputEditor(): void {
  if (!monacoMod || !outputModel) return
  const lang = currentFormatInfo.value.monacoLanguage
  if (outputModel.getLanguageId() !== lang) {
    monacoMod.editor.setModelLanguage(outputModel, lang)
  }
  const text = activeOutputText.value
  if (outputModel.getValue() !== text) {
    outputModel.setValue(text)
    outputEditor?.setScrollTop(0)
  }
}

function handleDiagnostics(uri: string, diagnostics: LspDiagnostic[]): void {
  if (uri !== ACTIVE_DOC_URI) return
  lspDiagnostics.value = diagnostics
  if (monacoMod && sourceModel) {
    applyLspDiagnostics(monacoMod, sourceModel, diagnostics, ACTIVE_DOC_URI)
  }
}

async function runLiveCompile(formatOverride?: OutputFormat): Promise<void> {
  if (wasmStatus.value !== 'ready' || !client || !sourceModel) return

  const format = formatOverride ?? selectedFormat.value
  const source = sourceModel.getValue()
  const seq = ++compileRequestSeq
  isCompiling.value = true

  try {
    const result: CompileResult = await client.compile(
      ACTIVE_DOC_URI,
      source,
      format,
    )
    if (seq !== compileRequestSeq) return

    if (result.ok) {
      compileErrorText.value = null
      liveOutputs.value = {
        ...liveOutputs.value,
        [format]: result.output,
      }
      syncOutputEditor()
    } else {
      compileErrorText.value =
        result.formattedDiagnostics?.trim() ||
        result.diagnostics.map((d) => d.message).join('\n') ||
        'Compilation failed.'
    }
  } catch (err) {
    if (seq !== compileRequestSeq) return
    compileErrorText.value =
      err instanceof Error ? err.message : String(err)
  } finally {
    if (seq === compileRequestSeq) {
      isCompiling.value = false
    }
  }
}

function scheduleLiveCompile(): void {
  if (compileTimer !== null) {
    clearTimeout(compileTimer)
  }
  compileTimer = setTimeout(() => {
    compileTimer = null
    void runLiveCompile()
  }, COMPILE_DEBOUNCE_MS)
}

async function enableLiveWasm(): Promise<void> {
  if (wasmStatus.value === 'loading' || wasmStatus.value === 'ready') return
  if (!monacoMod || !sourceModel) return

  wasmStatus.value = 'loading'
  wasmError.value = null
  loadProgress.value = { loaded: 0, total: null, stage: 'downloading' }

  try {
    if (!client) {
      client = new NeoWasmClient()
    }

    const wasmBaseUrl = new URL(
      withBase('/wasm/'),
      window.location.origin,
    ).toString()

    await client.enable(
      wasmBaseUrl,
      (progress) => {
        loadProgress.value = progress
      },
      (uri, diagnostics) => {
        handleDiagnostics(uri, diagnostics)
      },
    )

    if (lspProviderDisposables.length === 0) {
      lspProviderDisposables = registerNeoLspProviders(
        monacoMod,
        client,
        (model) => (model === sourceModel ? ACTIVE_DOC_URI : null),
      )
    }

    wasmStatus.value = 'ready'
    docVersion += 1
    client.didOpen(ACTIVE_DOC_URI, sourceModel.getValue(), docVersion)
    await runLiveCompile()
  } catch (err) {
    wasmStatus.value = 'error'
    wasmError.value =
      err instanceof Error ? err.message : 'Failed to initialize compiler.'
    client?.dispose()
    client = null
  }
}

function applyExample(exampleId: string): void {
  selectedExampleId.value = exampleId
  const example = currentExample.value
  if (!example) return

  isEdited.value = false
  compileErrorText.value = null
  liveOutputs.value = {}

  if (sourceModel) {
    suppressModelChange = true
    sourceModel.setValue(example.code)
    suppressModelChange = false
    sourceEditor?.setScrollTop(0)

    if (wasmStatus.value === 'ready' && client) {
      docVersion += 1
      client.didChange(ACTIVE_DOC_URI, example.code, docVersion)
      void runLiveCompile()
    } else if (monacoMod) {
      lspDiagnostics.value = []
      monacoMod.editor.setModelMarkers(sourceModel, 'neo-lsp', [])
    }
  }

  syncOutputEditor()
}

function handleExampleChange(event: Event): void {
  const value = (event.target as HTMLSelectElement).value
  applyExample(value)
}

function handleFormatChange(event: Event): void {
  const value = (event.target as HTMLSelectElement).value as OutputFormat
  selectedFormat.value = value
  if (wasmStatus.value === 'ready') {
    if (liveOutputs.value[value] !== undefined && !compileErrorText.value) {
      syncOutputEditor()
    } else {
      void runLiveCompile(value)
    }
  } else {
    syncOutputEditor()
  }
}

function resetExample(): void {
  applyExample(selectedExampleId.value)
}

async function copyOutput(): Promise<void> {
  const text = compileErrorText.value ?? activeOutputText.value
  if (!text) return
  try {
    await navigator.clipboard.writeText(text)
    copied.value = true
    if (copyTimer !== null) clearTimeout(copyTimer)
    copyTimer = setTimeout(() => {
      copied.value = false
    }, 1500)
  } catch {
    // Clipboard unavailable
  }
}

watch(isDark, () => {
  if (monacoMod) {
    monacoMod.editor.setTheme(currentTheme())
  }
})

onMounted(async () => {
  if (!sourceContainerRef.value || !outputContainerRef.value) return

  const [monaco, editorWorkerMod, jsonWorkerMod] = await Promise.all([
    import('monaco-editor'),
    import('monaco-editor/editor/editor.worker.js?worker'),
    import('monaco-editor/language/json/json.worker.js?worker'),
  ])
  monacoMod = monaco
  configureNeoMonaco(monaco, {
    EditorWorker: editorWorkerMod.default,
    JsonWorker: jsonWorkerMod.default,
  })

  const initialCode = currentExample.value?.code ?? ''
  const initialOutput =
    currentExample.value?.precompiled[selectedFormat.value] ?? ''

  const docUri = monaco.Uri.parse(ACTIVE_DOC_URI)
  const existingModel = monaco.editor.getModel(docUri)
  if (existingModel) {
    existingModel.dispose()
  }

  sourceModel = monaco.editor.createModel(
    initialCode,
    NEO_LANGUAGE_ID,
    docUri,
  )
  outputModel = monaco.editor.createModel(
    initialOutput,
    currentFormatInfo.value.monacoLanguage,
  )

  const sharedOptions: Monaco.editor.IStandaloneEditorConstructionOptions = {
    theme: currentTheme(),
    automaticLayout: true,
    minimap: { enabled: false },
    scrollBeyondLastLine: false,
    fontSize: 13,
    lineHeight: 20,
    fontFamily:
      'var(--vp-font-family-mono, ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace)',
    tabSize: 2,
    renderLineHighlight: 'line',
    padding: { top: 12, bottom: 12 },
    overviewRulerLanes: 2,
    scrollbar: {
      verticalScrollbarSize: 10,
      horizontalScrollbarSize: 10,
      alwaysConsumeMouseWheel: false,
    },
  }

  sourceEditor = monaco.editor.create(sourceContainerRef.value, {
    ...sharedOptions,
    model: sourceModel,
    inlayHints: { enabled: 'on' },
    quickSuggestions: { other: true, comments: false, strings: false },
    fixedOverflowWidgets: true,
  })

  outputEditor = monaco.editor.create(outputContainerRef.value, {
    ...sharedOptions,
    model: outputModel,
    readOnly: true,
    domReadOnly: true,
    renderLineHighlight: 'none',
    folding: true,
    lineNumbersMinChars: 3,
  })

  editorDisposables.push(
    sourceModel.onDidChangeContent(() => {
      if (suppressModelChange || !sourceModel) return
      const text = sourceModel.getValue()
      isEdited.value = text !== (currentExample.value?.code ?? '')

      if (wasmStatus.value === 'ready' && client) {
        liveOutputs.value = {}
        docVersion += 1
        client.didChange(ACTIVE_DOC_URI, text, docVersion)
        scheduleLiveCompile()
      }
    }),
  )

  editorReady.value = true
})

onBeforeUnmount(() => {
  if (compileTimer !== null) clearTimeout(compileTimer)
  if (copyTimer !== null) clearTimeout(copyTimer)

  for (const d of editorDisposables) d.dispose()
  editorDisposables = []

  for (const d of lspProviderDisposables) d.dispose()
  lspProviderDisposables = []

  client?.dispose()
  client = null

  sourceEditor?.dispose()
  outputEditor?.dispose()
  sourceModel?.dispose()
  outputModel?.dispose()
})
</script>

<template>
  <section class="neo-playground-section" aria-labelledby="neo-playground-heading">
    <div class="neo-pg-container">
    <div class="neo-pg-intro">
      <h2 id="neo-playground-heading" class="neo-pg-heading">
        Try Neo in Your Browser
      </h2>
      <p class="neo-pg-subheading">
        Explore examples and inspect generated SystemVerilog, FIRRTL, or HW-IR
        side by side. Enable the live compiler &amp; LSP to edit code with
        real-time verification, hover types, and autocomplete.
      </p>
    </div>

    <div class="neo-playground-card">
      <!-- Top Control Bar -->
      <div class="neo-pg-toolbar">
        <div class="neo-pg-toolbar-left">
          <label class="neo-pg-control" for="neo-example-select">
            <span class="neo-pg-label">Example</span>
            <select
              id="neo-example-select"
              class="neo-pg-select"
              :value="selectedExampleId"
              @change="handleExampleChange"
            >
              <option
                v-for="example in PLAYGROUND_EXAMPLES"
                :key="example.id"
                :value="example.id"
              >
                {{ example.title }}
              </option>
            </select>
          </label>
          <span v-if="currentExample" class="neo-pg-description">
            {{ currentExample.description }}
          </span>
        </div>

        <div class="neo-pg-toolbar-right">
          <button
            v-if="wasmStatus === 'idle'"
            type="button"
            class="neo-pg-btn neo-pg-btn-brand"
            title="Downloads and runs the Neo compiler and LSP locally in your browser (~4.2 MB)"
            @click="enableLiveWasm"
          >
            <span class="neo-pg-dot neo-pg-dot-idle" aria-hidden="true" />
            Enable Live Compiler &amp; LSP
          </button>

          <div
            v-else-if="wasmStatus === 'loading'"
            class="neo-pg-status neo-pg-status-loading"
            role="status"
          >
            <span class="neo-pg-spinner" aria-hidden="true" />
            <span>{{ progressLabel }}</span>
            <span
              v-if="progressPercent !== null"
              class="neo-pg-progress-track"
              aria-hidden="true"
            >
              <span
                class="neo-pg-progress-fill"
                :style="{ width: `${progressPercent}%` }"
              />
            </span>
          </div>

          <div
            v-else-if="wasmStatus === 'ready'"
            class="neo-pg-status"
            :class="
              errorCount > 0 || compileErrorText
                ? 'neo-pg-status-error'
                : 'neo-pg-status-ok'
            "
            role="status"
          >
            <span
              v-if="isCompiling"
              class="neo-pg-spinner"
              aria-hidden="true"
            />
            <span
              v-else
              class="neo-pg-dot"
              :class="
                errorCount > 0 || compileErrorText
                  ? 'neo-pg-dot-error'
                  : 'neo-pg-dot-ok'
              "
              aria-hidden="true"
            />
            <span v-if="isCompiling">Compiling…</span>
            <span v-else-if="errorCount > 0">
              {{ errorCount }} {{ errorCount === 1 ? 'error' : 'errors' }}
            </span>
            <span v-else-if="compileErrorText">Compile error</span>
            <span v-else-if="warningCount > 0">
              LSP Active ({{ warningCount }}
              {{ warningCount === 1 ? 'warning' : 'warnings' }})
            </span>
            <span v-else>LSP Active</span>
          </div>

          <div
            v-else
            class="neo-pg-status neo-pg-status-error"
            role="alert"
          >
            <span>{{ wasmError || 'Failed to load compiler' }}</span>
            <button
              type="button"
              class="neo-pg-btn neo-pg-btn-subtle"
              @click="enableLiveWasm"
            >
              Retry
            </button>
          </div>
        </div>
      </div>

      <!-- Gentle prompt if user edits before enabling live compilation -->
      <div
        v-if="isEdited && wasmStatus === 'idle'"
        class="neo-pg-notice"
        role="status"
      >
        <span>
          Showing pre-compiled output for the unmodified example. Click
          <strong>Enable Live Compiler &amp; LSP</strong> above to verify and
          compile your edits.
        </span>
      </div>

      <!-- Side-by-side Split Editor & Output -->
      <div class="neo-pg-panes">
        <!-- Left Pane: Neo Source -->
        <div class="neo-pg-pane neo-pg-pane-source">
          <div class="neo-pg-pane-header">
            <div class="neo-pg-pane-title">
              <span class="neo-pg-filename">main.neo</span>
              <span v-if="wasmStatus === 'ready'" class="neo-pg-hint">
                Hover · Ctrl+Space · F12
              </span>
              <span v-else class="neo-pg-hint">
                Neo HDL
              </span>
            </div>
            <div class="neo-pg-pane-actions">
              <button
                v-if="isEdited"
                type="button"
                class="neo-pg-btn neo-pg-btn-subtle neo-pg-btn-sm"
                @click="resetExample"
              >
                Reset
              </button>
            </div>
          </div>
          <div class="neo-pg-editor-wrap">
            <div ref="sourceContainerRef" class="neo-pg-monaco" />
            <div v-if="!editorReady" class="neo-pg-fallback">
              Loading editor…
            </div>
          </div>
        </div>

        <!-- Right Pane: Compiled Hardware Output -->
        <div class="neo-pg-pane neo-pg-pane-output">
          <div class="neo-pg-pane-header">
            <div class="neo-pg-pane-title">
              <label class="neo-pg-control" for="neo-format-select">
                <span class="neo-pg-label">Output</span>
                <select
                  id="neo-format-select"
                  class="neo-pg-select neo-pg-select-sm"
                  :value="selectedFormat"
                  @change="handleFormatChange"
                >
                  <option
                    v-for="fmt in OUTPUT_FORMATS"
                    :key="fmt.id"
                    :value="fmt.id"
                  >
                    {{ fmt.label }} (.{{ fmt.extension }})
                  </option>
                </select>
              </label>
              <span v-if="wasmStatus !== 'ready'" class="neo-pg-badge">
                Pre-compiled
              </span>
              <span v-else class="neo-pg-badge neo-pg-badge-live">
                Live
              </span>
            </div>
            <div class="neo-pg-pane-actions">
              <button
                type="button"
                class="neo-pg-btn neo-pg-btn-subtle neo-pg-btn-sm"
                @click="copyOutput"
              >
                {{ copied ? 'Copied!' : 'Copy' }}
              </button>
            </div>
          </div>

          <div class="neo-pg-editor-wrap">
            <div
              v-show="!compileErrorText"
              ref="outputContainerRef"
              class="neo-pg-monaco"
            />
            <div v-if="compileErrorText" class="neo-pg-diagnostics-panel">
              <div class="neo-pg-diagnostics-title">
                Compiler &amp; Verification Diagnostics
              </div>
              <pre class="neo-pg-diagnostics-pre">{{ compileErrorText }}</pre>
            </div>
            <div
              v-if="!editorReady && !compileErrorText"
              class="neo-pg-fallback"
            >
              Loading output…
            </div>
          </div>
        </div>
      </div>
    </div>
    </div>
  </section>
</template>

<style scoped>
.neo-playground-section {
  margin: 48px 0 64px;
  padding: 0 24px;
}

.neo-pg-container {
  margin: 0 auto;
  max-width: 1152px;
}

.neo-pg-intro {
  margin-bottom: 20px;
}

.neo-pg-heading {
  margin: 0;
  font-size: 24px;
  font-weight: 700;
  line-height: 1.3;
  letter-spacing: -0.02em;
  color: var(--vp-c-text-1);
}

.neo-pg-subheading {
  margin: 8px 0 0;
  font-size: 15px;
  line-height: 1.55;
  color: var(--vp-c-text-2);
  max-width: 720px;
}

@media (min-width: 640px) {
  .neo-playground-section {
    padding: 0 48px;
  }
}

@media (min-width: 960px) {
  .neo-playground-section {
    padding: 0 64px;
  }
}

.neo-playground-card {
  border: 1px solid var(--vp-c-divider);
  border-radius: 12px;
  background: var(--vp-c-bg-soft);
  overflow: hidden;
  box-shadow: 0 8px 28px rgba(0, 0, 0, 0.06);
}

.dark .neo-playground-card {
  box-shadow: 0 8px 32px rgba(0, 0, 0, 0.28);
}

.neo-pg-toolbar {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 12px 16px;
  background: var(--vp-c-bg-soft);
  border-bottom: 1px solid var(--vp-c-divider);
}

.neo-pg-toolbar-left {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 12px;
  min-width: 0;
}

.neo-pg-toolbar-right {
  display: flex;
  align-items: center;
  gap: 10px;
  flex-shrink: 0;
}

@media (min-width: 768px) {
  .neo-pg-toolbar {
    flex-wrap: nowrap;
  }

  .neo-pg-toolbar-left {
    flex: 1 1 0;
    flex-wrap: nowrap;
    overflow: hidden;
  }

  .neo-pg-description {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
}

.neo-pg-control {
  display: inline-flex;
  align-items: center;
  gap: 8px;
  flex-shrink: 0;
}

.neo-pg-label {
  font-size: 12px;
  font-weight: 600;
  text-transform: uppercase;
  letter-spacing: 0.04em;
  color: var(--vp-c-text-2);
}

.neo-pg-select {
  appearance: auto;
  height: 32px;
  padding: 0 10px;
  border-radius: 7px;
  border: 1px solid var(--vp-c-border);
  background: var(--vp-c-bg);
  color: var(--vp-c-text-1);
  font-size: 13px;
  font-weight: 500;
  cursor: pointer;
  transition: border-color 0.15s ease;
}

.neo-pg-select:hover,
.neo-pg-select:focus {
  border-color: var(--vp-c-brand-1);
  outline: none;
}

.neo-pg-select-sm {
  height: 28px;
  font-size: 12.5px;
  padding: 0 8px;
}

.neo-pg-description {
  font-size: 13px;
  color: var(--vp-c-text-2);
}

.neo-pg-btn {
  display: inline-flex;
  align-items: center;
  gap: 7px;
  height: 32px;
  padding: 0 13px;
  border-radius: 7px;
  border: 1px solid transparent;
  font-size: 13px;
  font-weight: 600;
  cursor: pointer;
  white-space: nowrap;
  transition: background-color 0.15s ease, border-color 0.15s ease, opacity 0.15s ease;
}

.neo-pg-btn-sm {
  height: 26px;
  padding: 0 10px;
  font-size: 12px;
}

.neo-pg-btn-brand {
  background: var(--vp-c-brand-3);
  color: var(--vp-button-brand-text, #ffffff);
}

.neo-pg-btn-brand:hover {
  background: var(--vp-button-brand-hover-bg);
}

.neo-pg-btn-subtle {
  background: var(--vp-c-bg);
  border-color: var(--vp-c-border);
  color: var(--vp-c-text-1);
}

.neo-pg-btn-subtle:hover {
  border-color: var(--vp-c-brand-1);
  color: var(--vp-c-brand-1);
}

.neo-pg-status {
  display: inline-flex;
  align-items: center;
  gap: 8px;
  height: 32px;
  padding: 0 12px;
  border-radius: 7px;
  font-size: 12.5px;
  font-weight: 500;
  white-space: nowrap;
  font-variant-numeric: tabular-nums;
  border: 1px solid var(--vp-c-divider);
  background: var(--vp-c-bg);
  color: var(--vp-c-text-2);
}

.neo-pg-status-ok {
  border-color: var(--vp-c-green-soft, rgba(16, 185, 129, 0.35));
  color: var(--vp-c-green-1, #10b981);
}

.neo-pg-status-error {
  border-color: var(--vp-c-danger-soft, rgba(239, 68, 68, 0.35));
  color: var(--vp-c-danger-1, #ef4444);
}

.neo-pg-status-loading {
  color: var(--vp-c-brand-1);
  border-color: var(--vp-c-brand-soft);
}

.neo-pg-dot {
  width: 8px;
  height: 8px;
  border-radius: 999px;
  flex-shrink: 0;
}

.neo-pg-dot-idle {
  background: currentColor;
  opacity: 0.85;
}

.neo-pg-dot-ok {
  background: var(--vp-c-green-1, #10b981);
}

.neo-pg-dot-error {
  background: var(--vp-c-danger-1, #ef4444);
}

.neo-pg-spinner {
  width: 13px;
  height: 13px;
  border: 2px solid currentColor;
  border-right-color: transparent;
  border-radius: 50%;
  animation: neo-pg-spin 0.75s linear infinite;
  flex-shrink: 0;
}

@keyframes neo-pg-spin {
  to {
    transform: rotate(360deg);
  }
}

.neo-pg-progress-track {
  width: 64px;
  height: 5px;
  border-radius: 999px;
  background: var(--vp-c-divider);
  overflow: hidden;
}

.neo-pg-progress-fill {
  display: block;
  height: 100%;
  background: var(--vp-c-brand-1);
  transition: width 0.15s ease;
}

.neo-pg-notice {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
  padding: 8px 16px;
  font-size: 12.5px;
  color: var(--vp-c-text-1);
  background: var(--vp-c-brand-soft);
  border-bottom: 1px solid var(--vp-c-divider);
}

.neo-pg-panes {
  display: grid;
  grid-template-columns: 1fr;
}

@media (min-width: 900px) {
  .neo-pg-panes {
    grid-template-columns: 1fr 1fr;
  }
}

.neo-pg-pane {
  display: flex;
  flex-direction: column;
  min-width: 0;
  background: var(--vp-c-bg);
}

.neo-pg-pane-source {
  border-bottom: 1px solid var(--vp-c-divider);
}

@media (min-width: 900px) {
  .neo-pg-pane-source {
    border-bottom: none;
    border-right: 1px solid var(--vp-c-divider);
  }
}

.neo-pg-pane-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
  height: 42px;
  padding: 0 14px;
  background: var(--vp-c-bg-alt);
  border-bottom: 1px solid var(--vp-c-divider);
}

.neo-pg-pane-title {
  display: flex;
  align-items: center;
  gap: 10px;
  min-width: 0;
}

.neo-pg-pane-actions {
  display: flex;
  align-items: center;
  gap: 8px;
}

.neo-pg-filename {
  font-family: var(--vp-font-family-mono);
  font-size: 12.5px;
  font-weight: 600;
  color: var(--vp-c-text-1);
}

.neo-pg-hint {
  font-size: 11.5px;
  color: var(--vp-c-text-3);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}

.neo-pg-badge {
  font-size: 11px;
  font-weight: 600;
  padding: 2px 7px;
  border-radius: 999px;
  background: var(--vp-c-default-soft);
  color: var(--vp-c-text-2);
  white-space: nowrap;
}

.neo-pg-badge-live {
  background: var(--vp-c-green-soft, rgba(16, 185, 129, 0.14));
  color: var(--vp-c-green-1, #10b981);
}

.neo-pg-editor-wrap {
  position: relative;
  height: 380px;
  width: 100%;
}

@media (min-width: 900px) {
  .neo-pg-editor-wrap {
    height: 520px;
  }
}

.neo-pg-monaco {
  width: 100%;
  height: 100%;
}

.neo-pg-fallback {
  position: absolute;
  inset: 0;
  display: flex;
  align-items: center;
  justify-content: center;
  font-size: 13px;
  color: var(--vp-c-text-3);
  background: var(--vp-c-bg);
}

.neo-pg-diagnostics-panel {
  height: 100%;
  overflow: auto;
  padding: 16px;
  background: var(--vp-c-bg);
}

.neo-pg-diagnostics-title {
  font-size: 12px;
  font-weight: 700;
  text-transform: uppercase;
  letter-spacing: 0.04em;
  color: var(--vp-c-danger-1, #ef4444);
  margin-bottom: 10px;
}

.neo-pg-diagnostics-pre {
  margin: 0;
  font-family: var(--vp-font-family-mono);
  font-size: 12.5px;
  line-height: 1.55;
  color: var(--vp-c-text-1);
  white-space: pre-wrap;
  word-break: break-word;
}
</style>
