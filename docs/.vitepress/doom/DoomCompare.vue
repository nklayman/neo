<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, reactive, ref } from 'vue'
import { withBase } from 'vitepress'
import { ALT_ALLOWED_CODES, mapKeyboardCodeToDoomKey, PREVENT_DEFAULT_CODES } from './doomKeys'
import {
  emptyDoomStats,
  type DoomStats,
  type DoomWorkerRequest,
  type DoomWorkerResponse,
  type EngineId,
} from './types'

type ViewMode = 'both' | 'neo' | 'verilator'
type EngineStatus = 'idle' | 'downloading' | 'initializing' | 'ready' | 'running' | 'paused' | 'halted' | 'error'

interface EngineState {
  id: EngineId
  label: string
  badge: string
  subtitle: string
  status: EngineStatus
  error: string | null
  stats: DoomStats
  uartLines: string[]
  uartPartial: string
  hasFrame: boolean
}

const FB_WIDTH = 320
const FB_HEIGHT = 200
const BOOT_ESTIMATE_CYCLES = 16_400_000
const CYCLES_PER_MS = 45_000
const MAX_UART_LINES = 8

const viewMode = ref<ViewMode>('both')
const isPlaying = ref(true)
const syncKeys = ref(true)
const focusedEngine = ref<EngineId | null>(null)
const activeWadName = ref('freedoom_demo.wad')

const assetLoading = ref(true)
const assetError = ref<string | null>(null)
const assetLoadedBytes = ref(0)
const assetTotalBytes = ref<number | null>(null)

const wadInputRef = ref<HTMLInputElement | null>(null)
const canvasEls: Record<EngineId, HTMLCanvasElement | null> = { neo: null, verilator: null }
const viewportEls: Record<EngineId, HTMLElement | null> = { neo: null, verilator: null }

function setCanvasRef(id: EngineId, el: unknown): void {
  canvasEls[id] = el instanceof HTMLCanvasElement ? el : null
  if (!canvasEls[id]) {
    ctx2d[id] = null
  }
}

function setViewportRef(id: EngineId, el: unknown): void {
  viewportEls[id] = el instanceof HTMLElement ? el : null
}

const engines = reactive<Record<EngineId, EngineState>>({
  neo: {
    id: 'neo',
    label: 'neo-sim',
    badge: 'neo-sim',
    subtitle: 'Neo C++20 → Emscripten WASM',
    status: 'idle',
    error: null,
    stats: emptyDoomStats(),
    uartLines: [],
    uartPartial: '',
    hasFrame: false,
  },
  verilator: {
    id: 'verilator',
    label: 'Verilator 5.020',
    badge: 'Verilator 5.020',
    subtitle: 'SystemVerilog → Verilator → WASM',
    status: 'idle',
    error: null,
    stats: emptyDoomStats(),
    uartLines: [],
    uartPartial: '',
    hasFrame: false,
  },
})

const engineOrder: EngineId[] = ['neo', 'verilator']

let workers: Record<EngineId, Worker | null> = { neo: null, verilator: null }
let ctx2d: Record<EngineId, CanvasRenderingContext2D | null> = { neo: null, verilator: null }
let romCache: Uint8Array | null = null
let wadCache: Uint8Array | null = null
let defaultWadCache: Uint8Array | null = null
let baseUrlCache = ''
let disposed = false
const heldKeys = new Map<string, { doomKey: number; targets: EngineId[] }>()

const assetProgressPercent = computed(() => {
  if (!assetTotalBytes.value || assetTotalBytes.value <= 0) return null
  return Math.min(100, Math.round((assetLoadedBytes.value / assetTotalBytes.value) * 100))
})

const assetProgressLabel = computed(() => {
  const loadedMb = (assetLoadedBytes.value / (1024 * 1024)).toFixed(1)
  if (assetTotalBytes.value && assetTotalBytes.value > 0) {
    const totalMb = (assetTotalBytes.value / (1024 * 1024)).toFixed(1)
    return `Downloading RV32IM Doom firmware & Freedoom WAD… ${loadedMb} / ${totalMb} MB (${assetProgressPercent.value}%)`
  }
  return `Downloading RV32IM Doom firmware & Freedoom WAD… ${loadedMb} MB`
})

const speedupRatio = computed(() => {
  const neoRate = engines.neo.stats.mcyclesPerSec
  const verRate = engines.verilator.stats.mcyclesPerSec
  if (neoRate > 0.05 && verRate > 0.01) {
    return neoRate / verRate
  }
  return null
})

const formattedSpeedup = computed(() => {
  if (speedupRatio.value === null) return null
  return speedupRatio.value >= 10
    ? `${speedupRatio.value.toFixed(1)}×`
    : `${speedupRatio.value.toFixed(2)}×`
})

function isEngineVisible(id: EngineId): boolean {
  return viewMode.value === 'both' || viewMode.value === id
}

function shouldEngineRun(id: EngineId): boolean {
  if (!isPlaying.value) return false
  if (viewMode.value === 'both') return true
  return viewMode.value === id
}

function getCanvas(id: EngineId): HTMLCanvasElement | null {
  return canvasEls[id]
}

function getContext(id: EngineId): CanvasRenderingContext2D | null {
  if (!ctx2d[id]) {
    const canvas = getCanvas(id)
    if (canvas) {
      ctx2d[id] = canvas.getContext('2d', { alpha: false })
    }
  }
  return ctx2d[id]
}

function clearCanvas(id: EngineId): void {
  const ctx = getContext(id)
  if (ctx) {
    ctx.fillStyle = '#000000'
    ctx.fillRect(0, 0, FB_WIDTH, FB_HEIGHT)
  }
}

function appendUart(state: EngineState, chunk: string): void {
  if (!chunk) return
  const combined = state.uartPartial + chunk.replace(/\r/g, '')
  const parts = combined.split('\n')
  state.uartPartial = parts.pop() ?? ''
  for (const line of parts) {
    const trimmed = line.trimEnd()
    if (trimmed.length > 0) {
      state.uartLines.push(trimmed)
    }
  }
  if (state.uartLines.length > MAX_UART_LINES) {
    state.uartLines.splice(0, state.uartLines.length - MAX_UART_LINES)
  }
}

function postWorker(id: EngineId, msg: DoomWorkerRequest, transfer?: Transferable[]): void {
  const worker = workers[id]
  if (!worker) return
  if (transfer && transfer.length > 0) {
    worker.postMessage(msg, transfer)
  } else {
    worker.postMessage(msg)
  }
}

function syncWorkerRunStates(): void {
  for (const id of engineOrder) {
    const state = engines[id]
    if (state.status === 'ready' || state.status === 'running' || state.status === 'paused') {
      if (shouldEngineRun(id)) {
        if (state.status !== 'running') {
          state.status = 'running'
          postWorker(id, { type: 'start' })
        }
      } else {
        if (state.status === 'running') {
          state.status = 'paused'
          postWorker(id, { type: 'pause' })
        }
      }
    }
  }
}

function handleWorkerMessage(id: EngineId, msg: DoomWorkerResponse): void {
  if (disposed) return
  const state = engines[id]

  switch (msg.type) {
    case 'status':
      state.status = msg.stage
      break

    case 'ready':
      state.error = null
      state.stats = msg.stats
      state.status = 'ready'
      if (shouldEngineRun(id)) {
        state.status = 'running'
        postWorker(id, { type: 'start' })
      } else {
        state.status = 'paused'
      }
      break

    case 'frame': {
      state.stats = msg.stats
      state.hasFrame = true
      appendUart(state, msg.uart)
      const ctx = getContext(id)
      if (ctx) {
        const pixels = new Uint8ClampedArray(msg.buffer)
        const img = new ImageData(pixels, FB_WIDTH, FB_HEIGHT)
        ctx.putImageData(img, 0, 0)
      }
      break
    }

    case 'stats':
      state.stats = msg.stats
      appendUart(state, msg.uart)
      break

    case 'halted':
      state.stats = msg.stats
      state.status = 'halted'
      appendUart(state, msg.uart)
      break

    case 'error':
      state.status = 'error'
      state.error = msg.message
      break
  }
}

function terminateWorker(id: EngineId): void {
  const worker = workers[id]
  if (!worker) return
  workers[id] = null
  worker.onmessage = null
  worker.onerror = null
  try {
    worker.postMessage({ type: 'dispose' } satisfies DoomWorkerRequest)
  } catch {
    // Ignore post errors while shutting down
  }
  worker.terminate()
}

function terminateWorkers(): void {
  for (const id of engineOrder) {
    terminateWorker(id)
  }
}

function spawnEngineWorker(id: EngineId): void {
  if (!romCache || !wadCache) return
  terminateWorker(id)
  const state = engines[id]
  state.status = 'downloading'
  state.error = null
  state.stats = emptyDoomStats()
  state.uartLines = []
  state.uartPartial = ''
  state.hasFrame = false
  clearCanvas(id)

  const worker = new Worker(new URL('./doom.worker.ts', import.meta.url), {
    type: 'module',
  })

  worker.onmessage = (event: MessageEvent<DoomWorkerResponse>) => {
    if (workers[id] !== worker) return
    handleWorkerMessage(id, event.data)
  }

  worker.onerror = (event: ErrorEvent) => {
    if (workers[id] !== worker) return
    state.status = 'error'
    state.error = event.message || `Worker crashed (${id})`
  }

  workers[id] = worker

  const romBuf = romCache.slice().buffer
  const wadBuf = wadCache.slice().buffer
  postWorker(
    id,
    {
      type: 'init',
      engine: id,
      baseUrl: baseUrlCache,
      romBytes: romBuf,
      wadBytes: wadBuf,
      cyclesPerMs: CYCLES_PER_MS,
    },
    [romBuf, wadBuf],
  )
}

async function fetchBinaryWithProgress(
  url: string,
  onBytes: (delta: number) => void,
  onTotal: (total: number) => void,
): Promise<Uint8Array> {
  const res = await fetch(url)
  if (!res.ok) {
    throw new Error(`Failed to fetch ${url} (${res.status} ${res.statusText})`)
  }

  const lenHeader = res.headers.get('content-length')
  const parsed = lenHeader ? Number(lenHeader) : NaN
  if (Number.isFinite(parsed) && parsed > 0) {
    onTotal(parsed)
  }

  if (!res.body) {
    const data = new Uint8Array(await res.arrayBuffer())
    onBytes(data.byteLength)
    return data
  }

  const reader = res.body.getReader()
  const chunks: Uint8Array[] = []
  let totalLen = 0

  for (;;) {
    const { done, value } = await reader.read()
    if (done) break
    if (value && value.byteLength > 0) {
      chunks.push(value)
      totalLen += value.byteLength
      onBytes(value.byteLength)
    }
  }

  const merged = new Uint8Array(totalLen)
  let offset = 0
  for (const chunk of chunks) {
    merged.set(chunk, offset)
    offset += chunk.byteLength
  }
  return merged
}

async function bootAll(): Promise<void> {
  terminateWorkers()
  releaseAllHeldKeys()

  assetLoading.value = true
  assetError.value = null
  assetLoadedBytes.value = 0
  assetTotalBytes.value = null

  const base = new URL(withBase('/doom/'), window.location.origin).toString()
  baseUrlCache = base

  let knownTotal = 0
  const addTotal = (n: number) => {
    knownTotal += n
    assetTotalBytes.value = knownTotal
  }
  const addLoaded = (delta: number) => {
    assetLoadedBytes.value += delta
  }

  try {
    const [rom, wad] = await Promise.all([
      fetchBinaryWithProgress(`${base}doom.bin`, addLoaded, addTotal),
      fetchBinaryWithProgress(`${base}freedoom_demo.wad`, addLoaded, addTotal),
    ])

    if (disposed) return

    romCache = rom
    wadCache = wad
    defaultWadCache = wad
    activeWadName.value = 'freedoom_demo.wad'
    assetLoading.value = false
    isPlaying.value = true

    spawnEngineWorker('neo')
    spawnEngineWorker('verilator')
  } catch (err: unknown) {
    if (disposed) return
    assetLoading.value = false
    assetError.value = err instanceof Error ? err.message : String(err)
  }
}

function setMode(mode: ViewMode): void {
  if (viewMode.value === mode) return
  releaseAllHeldKeys()
  viewMode.value = mode
  if (mode !== 'both') {
    focusedEngine.value = mode
  }
  syncWorkerRunStates()
}

function togglePlay(): void {
  isPlaying.value = !isPlaying.value
  if (!isPlaying.value) {
    releaseAllHeldKeys()
  }
  syncWorkerRunStates()
}

function resetSimulators(customWad?: Uint8Array, customName?: string): void {
  releaseAllHeldKeys()
  if (customWad) {
    wadCache = customWad
    activeWadName.value = customName ?? 'custom.wad'
  }

  for (const id of engineOrder) {
    const state = engines[id]
    state.stats = emptyDoomStats()
    state.uartLines = []
    state.uartPartial = ''
    state.hasFrame = false
    state.error = null
    clearCanvas(id)

    if (workers[id] && state.status !== 'error') {
      if (customWad) {
        const copy = customWad.slice().buffer
        postWorker(
          id,
          { type: 'reset', wadBytes: copy, cyclesPerMs: CYCLES_PER_MS },
          [copy],
        )
      } else {
        postWorker(id, { type: 'reset', cyclesPerMs: CYCLES_PER_MS })
      }
    } else if (romCache && wadCache) {
      spawnEngineWorker(id)
    }
  }
}

function triggerWadUpload(): void {
  wadInputRef.value?.click()
}

async function onWadSelected(event: Event): Promise<void> {
  const input = event.target as HTMLInputElement
  const file = input.files?.[0]
  input.value = ''
  if (!file) return

  try {
    const buf = await file.arrayBuffer()
    if (buf.byteLength < 12) {
      assetError.value = `Selected file "${file.name}" is too small to be a valid Doom WAD.`
      return
    }
    const header = String.fromCharCode(...new Uint8Array(buf, 0, 4))
    if (header !== 'IWAD' && header !== 'PWAD') {
      assetError.value = `Selected file "${file.name}" does not have an IWAD/PWAD header.`
      return
    }
    assetError.value = null
    isPlaying.value = true
    resetSimulators(new Uint8Array(buf), file.name)
  } catch (err: unknown) {
    assetError.value = err instanceof Error ? err.message : String(err)
  }
}

function restoreDefaultWad(): void {
  if (!defaultWadCache) return
  assetError.value = null
  isPlaying.value = true
  resetSimulators(defaultWadCache, 'freedoom_demo.wad')
}

function toggleSyncKeys(): void {
  releaseAllHeldKeys()
  syncKeys.value = !syncKeys.value
}

function keyTargetsFor(sourceEngine: EngineId): EngineId[] {
  if (viewMode.value !== 'both') {
    return [viewMode.value]
  }
  return syncKeys.value ? ['neo', 'verilator'] : [sourceEngine]
}

function releaseAllHeldKeys(): void {
  for (const entry of heldKeys.values()) {
    for (const id of entry.targets) {
      postWorker(id, { type: 'key', key: entry.doomKey, pressed: false })
    }
  }
  heldKeys.clear()
}

function onViewportFocus(id: EngineId): void {
  focusedEngine.value = id
}

function onViewportBlur(id: EngineId): void {
  if (focusedEngine.value === id) {
    focusedEngine.value = null
  }
  releaseAllHeldKeys()
}

function focusViewport(id: EngineId): void {
  viewportEls[id]?.focus({ preventScroll: true })
  focusedEngine.value = id
}

function onViewportKeyDown(id: EngineId, event: KeyboardEvent): void {
  if (event.metaKey) return
  if (event.altKey && !ALT_ALLOWED_CODES.has(event.code)) return
  const doomKey = mapKeyboardCodeToDoomKey(event.code)
  if (doomKey === null) return

  if (PREVENT_DEFAULT_CODES.has(event.code)) {
    event.preventDefault()
  }
  if (event.repeat) return

  const targets = keyTargetsFor(id)
  heldKeys.set(event.code, { doomKey, targets })
  for (const target of targets) {
    postWorker(target, { type: 'key', key: doomKey, pressed: true })
  }
}

function onViewportKeyUp(event: KeyboardEvent): void {
  const existing = heldKeys.get(event.code)
  if (existing) {
    heldKeys.delete(event.code)
    for (const target of existing.targets) {
      postWorker(target, { type: 'key', key: existing.doomKey, pressed: false })
    }
    if (PREVENT_DEFAULT_CODES.has(event.code)) {
      event.preventDefault()
    }
    return
  }

  const doomKey = mapKeyboardCodeToDoomKey(event.code)
  if (doomKey !== null && focusedEngine.value) {
    for (const target of keyTargetsFor(focusedEngine.value)) {
      postWorker(target, { type: 'key', key: doomKey, pressed: false })
    }
  }
}

function onWindowBlur(): void {
  focusedEngine.value = null
  releaseAllHeldKeys()
}

function bootProgressPct(cycles: number): number {
  return Math.min(99, Math.round((cycles / BOOT_ESTIMATE_CYCLES) * 100))
}

function formatFps(fps: number, frames: number): string {
  if (frames < 2 || fps <= 0) return '—'
  if (fps >= 10) return fps.toFixed(1)
  return fps.toFixed(2)
}

function formatMcycles(rate: number): string {
  if (rate <= 0.001) return '—'
  return rate >= 10 ? rate.toFixed(1) : rate.toFixed(2)
}

function formatIpc(ipc: number, cycles: number): string {
  if (cycles <= 0 || ipc <= 0) return '—'
  return ipc.toFixed(2)
}

function formatCompactCount(n: number): string {
  if (n >= 1_000_000_000) return `${(n / 1_000_000_000).toFixed(2)}B`
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(2)}M`
  if (n >= 1_000) return `${(n / 1_000).toFixed(1)}k`
  return String(Math.round(n))
}

function formatPc(pc: number): string {
  return `0x${(pc >>> 0).toString(16).padStart(8, '0')}`
}

function statusOverlayHeadline(state: EngineState): string {
  switch (state.status) {
    case 'downloading':
      return `Downloading ${state.id === 'neo' ? 'doom_neo_sim.wasm' : 'doom_verilator.wasm'}…`
    case 'initializing':
      return 'Instantiating WebAssembly RTL simulator…'
    case 'paused':
      return 'Paused during boot'
    default:
      return 'Booting Doom on RV32IM RTL…'
  }
}

onMounted(() => {
  window.addEventListener('blur', onWindowBlur)
  void bootAll()
})

onBeforeUnmount(() => {
  disposed = true
  window.removeEventListener('blur', onWindowBlur)
  releaseAllHeldKeys()
  terminateWorkers()
})
</script>

<template>
  <div class="doom-compare">
    <div class="doom-shell">
      <!-- Top Control Bar -->
      <div class="top-bar">
        <div class="tabs" role="tablist" aria-label="Simulator display mode">
          <button
            type="button"
            role="tab"
            class="tab"
            :aria-selected="viewMode === 'both'"
            :aria-pressed="viewMode === 'both'"
            @click="setMode('both')"
          >
            Side-by-Side
          </button>
          <button
            type="button"
            role="tab"
            class="tab"
            :aria-selected="viewMode === 'neo'"
            :aria-pressed="viewMode === 'neo'"
            @click="setMode('neo')"
          >
            Neo-Sim Only
          </button>
          <button
            type="button"
            role="tab"
            class="tab"
            :aria-selected="viewMode === 'verilator'"
            :aria-pressed="viewMode === 'verilator'"
            @click="setMode('verilator')"
          >
            Verilator Only
          </button>
        </div>

        <div class="bar-right">
          <div
            v-if="viewMode === 'both'"
            class="speedup-pill"
            :class="{ active: formattedSpeedup !== null }"
            aria-live="polite"
          >
            <span class="speedup-label">neo-sim vs Verilator</span>
            <strong class="speedup-val">
              {{ formattedSpeedup ? `${formattedSpeedup} faster` : 'measuring…' }}
            </strong>
          </div>

          <div class="controls">
            <button
              type="button"
              class="ctrl-btn primary"
              :disabled="assetLoading"
              @click="togglePlay"
            >
              {{ isPlaying ? 'Pause' : 'Start' }}
            </button>
            <button
              type="button"
              class="ctrl-btn"
              :disabled="assetLoading"
              @click="resetSimulators()"
            >
              Reset {{ viewMode === 'both' ? 'Both' : '' }}
            </button>
            <button
              type="button"
              class="ctrl-btn"
              :disabled="assetLoading"
              title="Load a custom Doom IWAD (e.g. DOOM1.WAD or DOOM.WAD)"
              @click="triggerWadUpload"
            >
              Load Custom WAD
            </button>
            <button
              v-if="viewMode === 'both'"
              type="button"
              class="ctrl-btn toggle"
              :class="{ on: syncKeys }"
              :aria-pressed="syncKeys"
              title="When enabled, keyboard input drives both CPUs identically"
              @click="toggleSyncKeys"
            >
              Sync Keys: {{ syncKeys ? 'ON' : 'OFF' }}
            </button>
          </div>
        </div>

        <input
          ref="wadInputRef"
          type="file"
          accept=".wad,.WAD"
          class="sr-only"
          @change="onWadSelected"
        />
      </div>

      <!-- Asset download progress or custom WAD bar -->
      <div v-if="assetLoading" class="asset-banner" role="status">
        <div class="asset-banner-text">
          <span>{{ assetProgressLabel }}</span>
        </div>
        <div class="progress-track">
          <div
            class="progress-fill"
            :class="{ indeterminate: assetProgressPercent === null }"
            :style="assetProgressPercent !== null ? { width: `${assetProgressPercent}%` } : undefined"
          />
        </div>
      </div>

      <div v-if="assetError" class="error-banner" role="alert">
        <span>{{ assetError }}</span>
        <button type="button" class="ctrl-btn" @click="bootAll">
          Retry
        </button>
      </div>

      <div v-if="!assetLoading && activeWadName !== 'freedoom_demo.wad'" class="wad-banner">
        <span>
          Loaded custom WAD: <code>{{ activeWadName }}</code>
        </span>
        <button type="button" class="ctrl-btn" @click="restoreDefaultWad">
          Restore Freedoom WAD
        </button>
      </div>

      <!-- Side-by-Side / Single Simulator Grid -->
      <div class="sim-grid" :class="{ single: viewMode !== 'both' }">
        <section
          v-for="id in engineOrder"
          :key="id"
          v-show="isEngineVisible(id)"
          class="sim-card"
          :class="{
            'is-neo': id === 'neo',
            'is-verilator': id === 'verilator',
            'is-focused': focusedEngine === id || (syncKeys && viewMode === 'both' && focusedEngine !== null),
          }"
        >
          <!-- Card Header -->
          <div class="card-header">
            <div class="card-title-group">
              <span class="engine-badge" :class="id">{{ engines[id].badge }}</span>
              <span class="engine-sub">{{ engines[id].subtitle }}</span>
            </div>

            <div class="live-pills">
              <span class="metric-pill">
                <span class="pill-val">{{ formatMcycles(engines[id].stats.mcyclesPerSec) }}</span>
                <span class="pill-unit">Mcyc/s</span>
              </span>
              <span class="metric-pill accent" :class="id">
                <span class="pill-val">{{ formatFps(engines[id].stats.fps, engines[id].stats.frames) }}</span>
                <span class="pill-unit">FPS</span>
              </span>
            </div>
          </div>

          <!-- 320x200 Canvas Viewport -->
          <div
            :ref="(el) => setViewportRef(id, el)"
            class="viewport"
            :class="{
              focused: focusedEngine === id || (syncKeys && viewMode === 'both' && focusedEngine !== null),
            }"
            tabindex="0"
            role="application"
            :aria-label="`${engines[id].label} Doom viewport — click to focus keyboard controls`"
            @click="focusViewport(id)"
            @focus="onViewportFocus(id)"
            @blur="onViewportBlur(id)"
            @keydown="onViewportKeyDown(id, $event)"
            @keyup="onViewportKeyUp"
          >
            <canvas
              :ref="(el) => setCanvasRef(id, el)"
              class="doom-canvas"
              :width="FB_WIDTH"
              :height="FB_HEIGHT"
            />

            <!-- Focus hint pill once Frame 1 is rendered -->
            <div
              v-if="engines[id].hasFrame && engines[id].status !== 'error'"
              class="viewport-badge"
              :class="{
                active: focusedEngine === id || (syncKeys && viewMode === 'both' && focusedEngine !== null),
              }"
            >
              <template v-if="engines[id].status === 'paused'">
                Paused
              </template>
              <template v-else-if="engines[id].status === 'halted'">
                CPU Halted
              </template>
              <template v-else-if="focusedEngine === id || (syncKeys && viewMode === 'both' && focusedEngine !== null)">
                {{ syncKeys && viewMode === 'both' ? 'Keys synced (both CPUs)' : 'Controls active' }}
              </template>
              <template v-else>
                Click to play
              </template>
            </div>

            <!-- Boot Terminal Overlay (disappears automatically on Frame 1) -->
            <div
              v-if="!engines[id].hasFrame && engines[id].status !== 'error'"
              class="boot-overlay"
            >
              <div class="boot-header">
                <span class="boot-dot" :class="id" />
                <span class="boot-title">{{ statusOverlayHeadline(engines[id]) }}</span>
              </div>

              <div class="boot-meta">
                <span>
                  {{ formatCompactCount(engines[id].stats.cycles) }} / {{ formatCompactCount(BOOT_ESTIMATE_CYCLES) }} cycles
                  ({{ bootProgressPct(engines[id].stats.cycles) }}%)
                </span>
                <span>PC {{ formatPc(engines[id].stats.pc) }}</span>
              </div>

              <div class="boot-progress-track">
                <div
                  class="boot-progress-fill"
                  :class="[id, { indeterminate: engines[id].stats.cycles === 0 }]"
                  :style="
                    engines[id].stats.cycles > 0
                      ? { width: `${bootProgressPct(engines[id].stats.cycles)}%` }
                      : undefined
                  "
                />
              </div>

              <div class="uart-log" aria-label="Doom serial UART output">
                <div
                  v-for="(line, idx) in engines[id].uartLines"
                  :key="idx"
                  class="uart-line"
                >
                  {{ line }}
                </div>
                <div v-if="engines[id].uartPartial" class="uart-line">
                  {{ engines[id].uartPartial }}
                </div>
                <div
                  v-if="engines[id].uartLines.length === 0 && !engines[id].uartPartial"
                  class="uart-line muted"
                >
                  Waiting for RV32IM UART output…
                </div>
              </div>
            </div>

            <!-- Worker Error Overlay -->
            <div v-if="engines[id].status === 'error'" class="boot-overlay error-state">
              <div class="boot-header">
                <span class="boot-title error-title">Simulator failed to initialize</span>
              </div>
              <p class="error-detail">{{ engines[id].error }}</p>
              <button type="button" class="ctrl-btn" @click.stop="spawnEngineWorker(id)">
                Reload {{ engines[id].badge }}
              </button>
            </div>
          </div>

          <!-- Compact Telemetry Strip -->
          <div class="telemetry-strip">
            <div class="stat-cell">
              <span class="stat-label">FPS</span>
              <span class="stat-value">
                {{ formatFps(engines[id].stats.fps, engines[id].stats.frames) }}
              </span>
            </div>
            <div class="stat-cell">
              <span class="stat-label">Mcycles/s</span>
              <span class="stat-value">
                {{ formatMcycles(engines[id].stats.mcyclesPerSec) }}
              </span>
            </div>
            <div class="stat-cell">
              <span class="stat-label">IPC</span>
              <span class="stat-value">
                {{ formatIpc(engines[id].stats.ipc, engines[id].stats.cycles) }}
              </span>
            </div>
            <div class="stat-cell">
              <span class="stat-label">Frames</span>
              <span class="stat-value">{{ engines[id].stats.frames.toLocaleString() }}</span>
            </div>
            <div class="stat-cell">
              <span class="stat-label">Cycles</span>
              <span class="stat-value">{{ formatCompactCount(engines[id].stats.cycles) }}</span>
            </div>
            <div class="stat-cell">
              <span class="stat-label">Dual-Issue</span>
              <span class="stat-value">
                {{
                  engines[id].stats.cycles > 0
                    ? `${engines[id].stats.dualIssuePct.toFixed(1)}%`
                    : '—'
                }}
              </span>
            </div>
            <div class="stat-cell">
              <span class="stat-label">Mispredicts</span>
              <span class="stat-value">{{ formatCompactCount(engines[id].stats.redirects) }}</span>
            </div>
          </div>
        </section>
      </div>

      <!-- Controls & Architecture Footer -->
      <div class="doom-footer">
        <div class="key-legend">
          <span class="legend-item"><kbd>W</kbd><kbd>A</kbd><kbd>S</kbd><kbd>D</kbd> / <kbd>Arrows</kbd> move &amp; turn</span>
          <span class="legend-item"><kbd>E</kbd> / <kbd>Space</kbd> use</span>
          <span class="legend-item"><kbd>Ctrl</kbd> / <kbd>F</kbd> fire</span>
          <span class="legend-item"><kbd>Shift</kbd> run</span>
          <span class="legend-item"><kbd>Enter</kbd> / <kbd>Esc</kbd> menu</span>
          <span class="legend-item"><kbd>Tab</kbd> automap</span>
          <span class="legend-item"><kbd>1</kbd>–<kbd>7</kbd> weapons</span>
        </div>
        <p class="arch-note">
          Both Web Workers simulate the exact same synthesizable Neo RV32IM Out-of-Order CPU RTL
          (<code>Depth = 16</code> ROB, 64-entry BHT + 8-entry RAS + 16-entry iBTB, dual-issue ALU + 3-stage Mul/Div)
          executing the identical bare-metal RV32IM Doom binary and BSD-licensed Freedoom WAD.
        </p>
      </div>
    </div>
  </div>
</template>

<style scoped>
.doom-compare {
  container-type: inline-size;
  margin: 20px 0 28px;
}

.doom-shell {
  overflow: hidden;
  border: 1px solid var(--vp-c-divider);
  border-radius: 10px;
  background: var(--vp-c-bg);
  font-size: 13px;
  line-height: 1.5;
}

.doom-compare p {
  margin: 0;
  line-height: inherit;
}

.doom-compare button:focus-visible {
  outline: 2px solid var(--vp-c-brand-1);
  outline-offset: -2px;
}

.sr-only {
  position: absolute;
  width: 1px;
  height: 1px;
  padding: 0;
  margin: -1px;
  overflow: hidden;
  clip: rect(0, 0, 0, 0);
  white-space: nowrap;
  border: 0;
}

/* Top bar */
.top-bar {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 8px 20px;
  padding: 0 18px;
  border-bottom: 1px solid var(--vp-c-divider);
  background: var(--vp-c-bg-soft);
}

.tabs {
  display: flex;
  gap: 20px;
}

.tab {
  padding: 11px 0;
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

.bar-right {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 10px 14px;
  padding: 7px 0;
}

.speedup-pill {
  display: inline-flex;
  align-items: center;
  gap: 8px;
  padding: 4px 11px;
  border: 1px solid var(--vp-c-divider);
  border-radius: 999px;
  background: var(--vp-c-bg);
  font-size: 12px;
  color: var(--vp-c-text-2);
  font-variant-numeric: tabular-nums;
}

.speedup-pill.active {
  border-color: var(--vp-c-brand-1);
  background: var(--vp-c-brand-soft);
  color: var(--vp-c-brand-1);
}

.speedup-val {
  font-family: var(--vp-font-family-mono);
  font-weight: 700;
  font-size: 13px;
}

.controls {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 7px;
}

.ctrl-btn {
  flex: none;
  padding: 4px 11px;
  border: 1px solid var(--vp-c-border);
  border-radius: 6px;
  background: var(--vp-c-bg);
  font-size: 12.5px;
  font-weight: 500;
  color: var(--vp-c-text-1);
  cursor: pointer;
  transition: border-color 0.15s ease, color 0.15s ease, background-color 0.15s ease;
}

.ctrl-btn:hover:not(:disabled) {
  border-color: var(--vp-c-brand-1);
  color: var(--vp-c-brand-1);
}

.ctrl-btn:disabled {
  opacity: 0.55;
  cursor: not-allowed;
}

.ctrl-btn.primary {
  border-color: var(--vp-c-brand-1);
  background: var(--vp-c-brand-1);
  color: #ffffff;
}

.dark .ctrl-btn.primary {
  color: #091d20;
  font-weight: 600;
}

.ctrl-btn.primary:hover:not(:disabled) {
  opacity: 0.9;
  color: #ffffff;
}

.dark .ctrl-btn.primary:hover:not(:disabled) {
  color: #091d20;
}

.ctrl-btn.toggle.on {
  border-color: var(--vp-c-brand-1);
  background: var(--vp-c-brand-soft);
  color: var(--vp-c-brand-1);
}

/* Status banners */
.asset-banner,
.wad-banner,
.error-banner {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 10px 16px;
  padding: 10px 18px;
  border-bottom: 1px solid var(--vp-c-divider);
  font-size: 13px;
}

.asset-banner {
  flex-direction: column;
  align-items: stretch;
  gap: 7px;
  background: var(--vp-c-bg);
  color: var(--vp-c-text-2);
}

.asset-banner-text {
  font-family: var(--vp-font-family-mono);
  font-size: 12px;
}

.wad-banner {
  background: var(--vp-c-brand-soft);
  color: var(--vp-c-text-1);
}

.error-banner {
  background: var(--vp-c-danger-soft);
  color: var(--vp-c-danger-1);
}

.progress-track {
  width: 100%;
  height: 5px;
  overflow: hidden;
  border-radius: 999px;
  background: var(--vp-c-default-soft);
}

.progress-fill {
  height: 100%;
  border-radius: 999px;
  background: var(--vp-c-brand-1);
  transition: width 0.15s ease;
}

.progress-fill.indeterminate,
.boot-progress-fill.indeterminate {
  width: 35%;
  animation: neo-indeterminate 1.2s ease-in-out infinite;
}

@keyframes neo-indeterminate {
  0% {
    transform: translateX(-100%);
  }
  100% {
    transform: translateX(300%);
  }
}

/* Simulator grid */
.sim-grid {
  display: grid;
  grid-template-columns: minmax(0, 1fr);
  gap: 0;
}

@container (min-width: 860px) {
  .sim-grid:not(.single) {
    grid-template-columns: repeat(2, minmax(0, 1fr));
  }

  .sim-grid:not(.single) .sim-card.is-neo {
    border-right: 1px solid var(--vp-c-divider);
  }
}

.sim-grid.single {
  padding: 16px;
  background: var(--vp-c-bg-soft);
}

.sim-grid.single .sim-card {
  width: 100%;
  max-width: 860px;
  margin: 0 auto;
  border: 1px solid var(--vp-c-divider);
  border-radius: 8px;
  overflow: hidden;
  background: var(--vp-c-bg);
}

.sim-card {
  display: flex;
  flex-direction: column;
  min-width: 0;
  border-bottom: 1px solid var(--vp-c-divider);
}

@container (min-width: 860px) {
  .sim-grid:not(.single) .sim-card {
    border-bottom: 0;
  }
}

.card-header {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 8px 12px;
  padding: 10px 16px;
  border-bottom: 1px solid var(--vp-c-divider);
  background: var(--vp-c-bg);
}

.card-title-group {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 8px;
  min-width: 0;
}

.engine-badge {
  display: inline-flex;
  align-items: center;
  padding: 2px 9px;
  border-radius: 999px;
  font-family: var(--vp-font-family-mono);
  font-size: 12.5px;
  font-weight: 700;
  letter-spacing: -0.01em;
}

.engine-badge.neo {
  background: var(--vp-c-brand-soft);
  color: var(--vp-c-brand-1);
}

.engine-badge.verilator {
  background: rgba(217, 119, 6, 0.14);
  color: #b45309;
}

.dark .engine-badge.verilator {
  background: rgba(251, 191, 36, 0.15);
  color: #fbbf24;
}

.engine-sub {
  font-size: 12px;
  color: var(--vp-c-text-2);
}

.live-pills {
  display: flex;
  align-items: center;
  gap: 6px;
}

.metric-pill {
  display: inline-flex;
  align-items: baseline;
  gap: 4px;
  padding: 2px 8px;
  border: 1px solid var(--vp-c-divider);
  border-radius: 6px;
  background: var(--vp-c-bg-soft);
  font-family: var(--vp-font-family-mono);
  font-variant-numeric: tabular-nums;
}

.metric-pill.accent.neo {
  border-color: rgba(11, 102, 112, 0.35);
  background: var(--vp-c-brand-soft);
  color: var(--vp-c-brand-1);
}

.dark .metric-pill.accent.neo {
  border-color: rgba(108, 201, 210, 0.35);
}

.metric-pill.accent.verilator {
  border-color: rgba(217, 119, 6, 0.3);
  background: rgba(217, 119, 6, 0.08);
  color: #b45309;
}

.dark .metric-pill.accent.verilator {
  border-color: rgba(251, 191, 36, 0.3);
  background: rgba(251, 191, 36, 0.1);
  color: #fbbf24;
}

.pill-val {
  font-size: 13px;
  font-weight: 700;
}

.pill-unit {
  font-size: 11px;
  opacity: 0.8;
}

/* Canvas Viewport */
.viewport {
  position: relative;
  width: 100%;
  aspect-ratio: 16 / 10;
  background: #080c10;
  overflow: hidden;
  cursor: pointer;
  outline: none;
}

.viewport.focused::after {
  content: '';
  position: absolute;
  inset: 0;
  pointer-events: none;
  box-shadow: inset 0 0 0 2px var(--vp-c-brand-1);
}

.doom-canvas {
  display: block;
  width: 100%;
  height: 100%;
  image-rendering: pixelated;
  image-rendering: crisp-edges;
}

.viewport-badge {
  position: absolute;
  right: 10px;
  bottom: 10px;
  padding: 3px 9px;
  border-radius: 999px;
  background: rgba(8, 12, 16, 0.72);
  border: 1px solid rgba(255, 255, 255, 0.18);
  color: rgba(255, 255, 255, 0.85);
  font-size: 11.5px;
  font-weight: 500;
  pointer-events: none;
  backdrop-filter: blur(4px);
}

.viewport-badge.active {
  border-color: rgba(108, 201, 210, 0.65);
  background: rgba(11, 102, 112, 0.82);
  color: #ffffff;
}

/* Boot Terminal Overlay */
.boot-overlay {
  position: absolute;
  inset: 0;
  display: flex;
  flex-direction: column;
  justify-content: center;
  gap: 10px;
  padding: 18px 20px;
  background: #0b1015;
  color: #d6e2eb;
  font-family: var(--vp-font-family-mono);
  font-size: 12px;
}

.boot-overlay.error-state {
  align-items: flex-start;
  justify-content: center;
}

.boot-header {
  display: flex;
  align-items: center;
  gap: 8px;
}

.boot-dot {
  width: 8px;
  height: 8px;
  border-radius: 50%;
  flex: none;
  animation: neo-pulse 1.3s ease-in-out infinite;
}

.boot-dot.neo {
  background: #6cc9d2;
}

.boot-dot.verilator {
  background: #fbbf24;
}

@keyframes neo-pulse {
  0%,
  100% {
    opacity: 1;
  }
  50% {
    opacity: 0.35;
  }
}

.boot-title {
  font-size: 13px;
  font-weight: 600;
  color: #f0f6fc;
}

.error-title {
  color: #f87171;
}

.error-detail {
  color: #fca5a5;
  font-size: 12px;
  word-break: break-word;
}

.boot-meta {
  display: flex;
  flex-wrap: wrap;
  justify-content: space-between;
  gap: 4px 12px;
  font-size: 11.5px;
  color: #8ea2b3;
  font-variant-numeric: tabular-nums;
}

.boot-progress-track {
  width: 100%;
  height: 5px;
  overflow: hidden;
  border-radius: 999px;
  background: rgba(255, 255, 255, 0.1);
}

.boot-progress-fill {
  height: 100%;
  border-radius: 999px;
  transition: width 0.12s linear;
}

.boot-progress-fill.neo {
  background: #6cc9d2;
}

.boot-progress-fill.verilator {
  background: #fbbf24;
}

.uart-log {
  margin-top: 2px;
  padding: 9px 11px;
  border: 1px solid rgba(255, 255, 255, 0.08);
  border-radius: 6px;
  background: rgba(0, 0, 0, 0.35);
  min-height: 92px;
  max-height: 130px;
  overflow: hidden;
  display: flex;
  flex-direction: column;
  justify-content: flex-end;
  gap: 2px;
}

.uart-line {
  font-size: 11px;
  line-height: 1.4;
  color: #9dd4da;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}

.uart-line.muted {
  color: #677a8a;
}

/* Telemetry Strip */
.telemetry-strip {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(80px, 1fr));
  gap: 1px;
  border-top: 1px solid var(--vp-c-divider);
  background: var(--vp-c-divider);
}

.stat-cell {
  display: flex;
  flex-direction: column;
  gap: 2px;
  padding: 8px 10px;
  background: var(--vp-c-bg-soft);
  min-width: 0;
}

.stat-label {
  font-size: 10.5px;
  font-weight: 600;
  text-transform: uppercase;
  letter-spacing: 0.04em;
  color: var(--vp-c-text-3);
  white-space: nowrap;
}

.stat-value {
  font-family: var(--vp-font-family-mono);
  font-size: 13px;
  font-weight: 600;
  color: var(--vp-c-text-1);
  font-variant-numeric: tabular-nums;
  white-space: nowrap;
}

/* Footer */
.doom-footer {
  display: flex;
  flex-direction: column;
  gap: 10px;
  padding: 13px 18px;
  border-top: 1px solid var(--vp-c-divider);
  background: var(--vp-c-bg);
}

.key-legend {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 6px 16px;
  font-size: 12.5px;
  color: var(--vp-c-text-2);
}

.legend-item {
  display: inline-flex;
  align-items: center;
  gap: 3px;
}

.key-legend kbd {
  display: inline-block;
  padding: 1px 5px;
  border: 1px solid var(--vp-c-border);
  border-bottom-width: 2px;
  border-radius: 4px;
  background: var(--vp-c-bg-soft);
  font-family: var(--vp-font-family-mono);
  font-size: 11px;
  font-weight: 600;
  color: var(--vp-c-text-1);
  line-height: 1.3;
}

.arch-note {
  font-size: 12.5px;
  color: var(--vp-c-text-2);
}

.arch-note code {
  font-size: 12px;
}
</style>
