<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { useData, useRouter, withBase } from 'vitepress'
import type * as Monaco from 'monaco-editor'
import { PLAYGROUND_EXAMPLES } from './examples'
import {
  BUG_PLAYGROUND_EXAMPLES,
  type BugPlaygroundExample,
} from '../theme/bugShowcaseExamples'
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
const CUSTOM_EXAMPLE_ID = '__custom__'
const DEFAULT_EXAMPLE_ID = 'alu-pipeline'
const COMPILE_DEBOUNCE_MS = 180

const { isDark } = useData()
const router = useRouter()

const selectedExampleId = ref<string>(DEFAULT_EXAMPLE_ID)
const selectedFormat = ref<OutputFormat>('sv')
const customSnippet = ref<{ title: string; code: string } | null>(null)
const isFixedVariant = ref(false)

const currentBuiltInExample = computed(() =>
  PLAYGROUND_EXAMPLES.find((ex) => ex.id === selectedExampleId.value),
)

const currentBugExample = computed<BugPlaygroundExample | undefined>(() =>
  BUG_PLAYGROUND_EXAMPLES.find((ex) => ex.id === selectedExampleId.value),
)

const selectedExampleModel = computed({
  get: () => selectedExampleId.value,
  set: (value: string) => {
    applyExample(value, { updateUrl: true })
  },
})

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
let isUnmounted = false
let lastAppliedSearch = ''
let prevAfterRouteChange: ((to: string) => void | Promise<void>) | undefined

const errorCount = computed(
  () =>
    lspDiagnostics.value.filter((d) => (d.severity ?? 1) === 1).length,
)

const warningCount = computed(
  () =>
    lspDiagnostics.value.filter((d) => d.severity === 2).length,
)

const idleNotice = computed<string | null>(() => {
  if (wasmStatus.value !== 'idle') return null
  if (selectedExampleId.value === CUSTOM_EXAMPLE_ID && customSnippet.value) {
    return 'Showing a custom snippet. Start the live compiler to check and compile it.'
  }
  if (currentBugExample.value) {
    if (isFixedVariant.value) {
      return 'Showing the fixed version of this example. Start the live compiler to verify with Z3 and inspect generated output.'
    }
    if (isEdited.value) {
      return 'The diagnostic still shows the original error. Start the live compiler to re-check your changes.'
    }
    return 'Showing the pre-checked compiler diagnostic. Start the live compiler to fix the bug and compile to SystemVerilog.'
  }
  if (isEdited.value) {
    return 'The output still shows the original example. Start the live compiler to compile your changes.'
  }
  return null
})

const activeOutputText = computed(() => {
  if (wasmStatus.value === 'ready') {
    const live = liveOutputs.value[selectedFormat.value]
    if (live !== undefined) return live
  }
  if (selectedExampleId.value === CUSTOM_EXAMPLE_ID && customSnippet.value) {
    return '// Click "Start live compiler" above to run Z3 checks\n// and inspect generated output for this snippet.\n'
  }
  if (currentBugExample.value) {
    if (isFixedVariant.value) {
      return '// Fixed version loaded. Click "Start live compiler" above\n// to verify with Z3 and inspect generated output.\n'
    }
    return ''
  }
  return currentBuiltInExample.value?.precompiled[selectedFormat.value] ?? ''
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
  if (isUnmounted || wasmStatus.value !== 'ready' || !client || !sourceModel) return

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
    if (isUnmounted || seq !== compileRequestSeq) return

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
    if (isUnmounted || seq !== compileRequestSeq) return
    compileErrorText.value =
      err instanceof Error ? err.message : String(err)
  } finally {
    if (!isUnmounted && seq === compileRequestSeq) {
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
  if (isUnmounted) return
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
        if (!isUnmounted) loadProgress.value = progress
      },
      (uri, diagnostics) => {
        if (!isUnmounted) handleDiagnostics(uri, diagnostics)
      },
    )

    if (isUnmounted || !monacoMod || !sourceModel || !client) return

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
    if (isUnmounted) return
    wasmStatus.value = 'error'
    wasmError.value =
      err instanceof Error ? err.message : 'Failed to initialize compiler.'
    client?.dispose()
    client = null
  }
}

function baselineCode(): string {
  if (selectedExampleId.value === CUSTOM_EXAMPLE_ID && customSnippet.value) {
    return customSnippet.value.code
  }
  if (currentBugExample.value) {
    return isFixedVariant.value
      ? currentBugExample.value.fixedCode
      : currentBugExample.value.code
  }
  return (
    currentBuiltInExample.value?.code ??
    PLAYGROUND_EXAMPLES[0]?.code ??
    ''
  )
}

function isPlaygroundPath(pathname: string): boolean {
  return /\/playground(?:\.html)?\/?$/.test(pathname)
}

function readUrlSelection(): void {
  if (typeof window === 'undefined') return
  const params = new URLSearchParams(window.location.search)
  const fmt = params.get('format')
  if (fmt && OUTPUT_FORMATS.some((f) => f.id === fmt)) {
    selectedFormat.value = fmt as OutputFormat
  }

  const codeParam = params.get('code')
  if (codeParam && codeParam.trim().length > 0) {
    const title = params.get('title')?.trim() || 'Custom snippet'
    customSnippet.value = { title, code: codeParam }
    selectedExampleId.value = CUSTOM_EXAMPLE_ID
    isFixedVariant.value = false
    isEdited.value = false
    compileErrorText.value = null
    liveOutputs.value = {}
  } else {
    customSnippet.value = null
    const ex = params.get('example')
    const bug = ex
      ? BUG_PLAYGROUND_EXAMPLES.find((item) => item.id === ex)
      : undefined
    if (bug) {
      selectedExampleId.value = bug.id
      isFixedVariant.value = params.get('fixed') === '1'
      isEdited.value = false
      compileErrorText.value = isFixedVariant.value
        ? null
        : bug.precompiledDiag
      liveOutputs.value = {}
    } else if (ex && PLAYGROUND_EXAMPLES.some((item) => item.id === ex)) {
      selectedExampleId.value = ex
      isFixedVariant.value = false
      isEdited.value = false
      compileErrorText.value = null
      liveOutputs.value = {}
    } else {
      selectedExampleId.value = DEFAULT_EXAMPLE_ID
      isFixedVariant.value = false
      isEdited.value = false
      compileErrorText.value = null
      liveOutputs.value = {}
    }
  }

  lastAppliedSearch = window.location.search
}

function updateUrlForSelection(): void {
  if (typeof window === 'undefined') return
  const url = new URL(window.location.href)
  url.searchParams.delete('code')
  url.searchParams.delete('title')
  url.searchParams.delete('fixed')
  if (selectedExampleId.value === CUSTOM_EXAMPLE_ID) {
    if (customSnippet.value) {
      url.searchParams.set('code', customSnippet.value.code)
      url.searchParams.set('title', customSnippet.value.title)
    }
    url.searchParams.delete('example')
  } else {
    url.searchParams.set('example', selectedExampleId.value)
    if (currentBugExample.value && isFixedVariant.value) {
      url.searchParams.set('fixed', '1')
    }
  }

  const nextRelative = url.pathname + url.search + url.hash
  const currentRelative =
    window.location.pathname + window.location.search + window.location.hash
  if (nextRelative !== currentRelative) {
    window.history.replaceState(window.history.state ?? {}, '', nextRelative)
  }
  lastAppliedSearch = window.location.search
}

function applyLoadedSelectionToEditors(): void {
  const code = baselineCode()
  if (sourceModel) {
    suppressModelChange = true
    sourceModel.setValue(code)
    suppressModelChange = false
    sourceEditor?.setScrollTop(0)

    if (wasmStatus.value === 'ready' && client) {
      compileErrorText.value = null
      docVersion += 1
      client.didChange(ACTIVE_DOC_URI, code, docVersion)
      void runLiveCompile()
    } else if (monacoMod) {
      lspDiagnostics.value = []
      monacoMod.editor.setModelMarkers(sourceModel, 'neo-lsp', [])
    }
  }

  syncOutputEditor()
}

function applyExample(
  exampleId: string,
  options: { updateUrl?: boolean } = {},
): void {
  if (exampleId === CUSTOM_EXAMPLE_ID) {
    if (!customSnippet.value) return
    selectedExampleId.value = CUSTOM_EXAMPLE_ID
    isFixedVariant.value = false
    isEdited.value = false
    compileErrorText.value = null
    liveOutputs.value = {}
  } else {
    const bug = BUG_PLAYGROUND_EXAMPLES.find((item) => item.id === exampleId)
    const builtIn = PLAYGROUND_EXAMPLES.find((item) => item.id === exampleId)
    if (!bug && !builtIn) return

    customSnippet.value = null
    selectedExampleId.value = exampleId
    isFixedVariant.value = false
    isEdited.value = false
    liveOutputs.value = {}
    compileErrorText.value =
      bug && wasmStatus.value !== 'ready' ? bug.precompiledDiag : null
  }

  if (options.updateUrl) {
    updateUrlForSelection()
  }

  applyLoadedSelectionToEditors()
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
  applyExample(selectedExampleId.value, { updateUrl: true })
}

function syncFromLocation(): void {
  if (isUnmounted || typeof window === 'undefined') return
  if (!isPlaygroundPath(window.location.pathname)) return
  if (window.location.search === lastAppliedSearch) return

  readUrlSelection()
  applyLoadedSelectionToEditors()
}

function handlePopState(): void {
  syncFromLocation()
}

async function handleAfterRouteChange(to: string): Promise<void> {
  syncFromLocation()
  await prevAfterRouteChange?.(to)
}

async function copyOutput(): Promise<void> {
  const text = compileErrorText.value ?? activeOutputText.value
  if (!text) return
  try {
    await navigator.clipboard.writeText(text)
    if (isUnmounted) return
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

watch(compileErrorText, (val) => {
  if (!val) {
    void nextTick(() => {
      outputEditor?.layout()
    })
  }
})

onMounted(async () => {
  if (!sourceContainerRef.value || !outputContainerRef.value) return

  readUrlSelection()

  const [monaco, editorWorkerMod, jsonWorkerMod] = await Promise.all([
    import('monaco-editor'),
    import('monaco-editor/editor/editor.worker.js?worker'),
    import('monaco-editor/language/json/json.worker.js?worker'),
  ])
  if (isUnmounted || !sourceContainerRef.value || !outputContainerRef.value) return

  if (
    typeof window !== 'undefined' &&
    window.location.search !== lastAppliedSearch
  ) {
    readUrlSelection()
  }

  monacoMod = monaco
  configureNeoMonaco(monaco, {
    EditorWorker: editorWorkerMod.default,
    JsonWorker: jsonWorkerMod.default,
  })

  const initialCode = baselineCode()
  const initialOutput = activeOutputText.value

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
      isEdited.value = text !== baselineCode()

      if (wasmStatus.value === 'ready' && client) {
        liveOutputs.value = {}
        docVersion += 1
        client.didChange(ACTIVE_DOC_URI, text, docVersion)
        scheduleLiveCompile()
      }
    }),
  )

  if (typeof window !== 'undefined') {
    window.addEventListener('popstate', handlePopState)
    prevAfterRouteChange = router.onAfterRouteChange
    router.onAfterRouteChange = handleAfterRouteChange
  }

  editorReady.value = true
})

onBeforeUnmount(() => {
  isUnmounted = true
  if (typeof window !== 'undefined') {
    window.removeEventListener('popstate', handlePopState)
  }
  if (router.onAfterRouteChange === handleAfterRouteChange) {
    router.onAfterRouteChange = prevAfterRouteChange
  }
  if (compileTimer !== null) clearTimeout(compileTimer)
  if (copyTimer !== null) clearTimeout(copyTimer)

  for (const d of editorDisposables) d.dispose()
  editorDisposables = []

  for (const d of lspProviderDisposables) d.dispose()
  lspProviderDisposables = []

  client?.dispose()
  client = null

  sourceEditor?.dispose()
  sourceEditor = null
  outputEditor?.dispose()
  outputEditor = null
  sourceModel?.dispose()
  sourceModel = null
  outputModel?.dispose()
  outputModel = null
})
</script>

<template>
  <section class="neo-playground-section" aria-label="Neo interactive playground">
    <div class="neo-playground-card">
      <!-- Gentle prompt if user edits or views pre-checked snippet before enabling live compilation -->
      <div
        v-if="idleNotice"
        class="neo-pg-notice"
        role="status"
      >
        {{ idleNotice }}
      </div>

      <!-- Side-by-side Split Editor & Output -->
      <div class="neo-pg-panes">
        <!-- Left Pane: Neo Source -->
        <div class="neo-pg-pane neo-pg-pane-source">
          <div class="neo-pg-pane-header">
            <div class="neo-pg-pane-title">
              <select
                id="neo-example-select"
                v-model="selectedExampleModel"
                class="neo-pg-select"
                aria-label="Example"
              >
                <option v-if="customSnippet" :value="CUSTOM_EXAMPLE_ID">
                  {{ customSnippet.title }}
                </option>
                <optgroup label="Examples">
                  <option
                    v-for="example in PLAYGROUND_EXAMPLES"
                    :key="example.id"
                    :value="example.id"
                  >
                    {{ example.title }}
                  </option>
                </optgroup>
                <optgroup label="Bugs Neo catches">
                  <option
                    v-for="bug in BUG_PLAYGROUND_EXAMPLES"
                    :key="bug.id"
                    :value="bug.id"
                  >
                    {{ bug.title }}
                  </option>
                </optgroup>
              </select>
              <button
                v-if="isEdited || isFixedVariant"
                type="button"
                class="neo-pg-btn neo-pg-btn-subtle neo-pg-btn-sm"
                @click="resetExample"
              >
                Reset
              </button>
            </div>
            <div class="neo-pg-pane-actions">
              <button
                v-if="wasmStatus === 'idle'"
                type="button"
                class="neo-pg-btn neo-pg-btn-sm neo-pg-btn-brand"
                title="Downloads and runs the Neo compiler and LSP locally in your browser (~4.2 MB)"
                @click="enableLiveWasm"
              >
                Start live compiler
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
                  {{ warningCount }} {{ warningCount === 1 ? 'warning' : 'warnings' }}
                </span>
                <span v-else>No errors</span>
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
              <select
                id="neo-format-select"
                class="neo-pg-select"
                aria-label="Output format"
                :value="selectedFormat"
                @change="handleFormatChange"
              >
                <option
                  v-for="fmt in OUTPUT_FORMATS"
                  :key="fmt.id"
                  :value="fmt.id"
                >
                  {{ fmt.label }}
                </option>
              </select>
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
  </section>
</template>

<style scoped>
.neo-playground-section {
  margin: 24px 0 32px;
}

.neo-playground-card {
  border: 1px solid var(--vp-c-divider);
  border-radius: 8px;
  background: var(--vp-c-bg);
  overflow: hidden;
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

.neo-pg-select:hover {
  border-color: var(--vp-c-brand-1);
}

.neo-pg-select:focus-visible,
.neo-pg-btn:focus-visible {
  outline: 2px solid var(--vp-c-brand-1);
  outline-offset: 1px;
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
  min-height: 44px;
  padding: 6px 12px;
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

.neo-pg-editor-wrap {
  position: relative;
  height: 380px;
  width: 100%;
}

@media (min-width: 900px) {
  .neo-pg-editor-wrap {
    height: clamp(480px, calc(100vh - 260px), 760px);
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
