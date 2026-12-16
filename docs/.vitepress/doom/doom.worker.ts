import {
  type DoomStats,
  type DoomWorkerRequest,
  type DoomWorkerResponse,
  type EngineId,
} from './types'

const FB_WIDTH = 320
const FB_HEIGHT = 200
const FB_BYTE_LENGTH = FB_WIDTH * FB_HEIGHT * 4 // 256,000 bytes RGBA
const UART_BUF_SIZE = 4096
const STATS_INTERVAL_MS = 100
const CYCLE_WINDOW_MS = 900
const FPS_WINDOW_MS = 1500
const TARGET_SLICE_MS = 16
const MIN_SLICE_CYCLES = 2_000
const MAX_SLICE_CYCLES = 2_000_000

interface DoomWasmModule {
  _doom_get_rom_buf(maxBytes: number): number
  _doom_get_wad_buf(maxBytes: number): number
  _doom_init(romSize: number, wadSize: number, cyclesPerMs: number): number
  _doom_step(maxCycles: number): number
  _doom_get_fb_ptr(): number
  _doom_push_key(doomKey: number, pressed: number): void
  _doom_get_cycles(): number
  _doom_get_retired(): number
  _doom_get_frames(): number
  _doom_get_redirects(): number
  _doom_get_dual_issues(): number
  _doom_get_ooo_issues(): number
  _doom_get_pc(): number
  _doom_read_uart(dstPtr: number, maxLen: number): number
  _malloc(size: number): number
  _free(ptr: number): void
  HEAPU8?: Uint8Array
  wasmMemory?: WebAssembly.Memory
  wasmExports?: { memory?: WebAssembly.Memory }
  asm?: { memory?: WebAssembly.Memory }
}

type DoomWasmFactory = (moduleArg?: {
  wasmBinary?: Uint8Array
  locateFile?: (path: string, prefix: string) => string
}) => Promise<DoomWasmModule>

interface WorkerScope {
  postMessage(message: DoomWorkerResponse, transfer?: Transferable[]): void
  onmessage: ((ev: MessageEvent<DoomWorkerRequest>) => void) | null
}

const workerScope = self as unknown as WorkerScope
const textDecoder = new TextDecoder('utf-8', { fatal: false })

let engine: EngineId = 'neo'
let mod: DoomWasmModule | null = null
let uartScratchPtr = 0
let romData: Uint8Array | null = null
let wadData: Uint8Array | null = null
let cyclesPerMs = 45_000

let running = false
let halted = false
let disposed = false
let stepTimer: ReturnType<typeof setTimeout> | null = null
let sliceCycles = 250_000
let lastStatsPostMs = 0

interface CycleSample {
  t: number
  cycles: number
}

let cycleSamples: CycleSample[] = []
let frameTimestamps: number[] = []
let lastFrameMs: number | null = null
let lastFrameIntervalMs: number | null = null

function post(msg: DoomWorkerResponse, transfer?: Transferable[]): void {
  if (disposed) return
  if (transfer && transfer.length > 0) {
    workerScope.postMessage(msg, transfer)
  } else {
    workerScope.postMessage(msg)
  }
}

function normalizeBaseUrl(baseUrl: string): string {
  if (!baseUrl) return '/'
  return baseUrl.endsWith('/') ? baseUrl : `${baseUrl}/`
}

function getHeapU8(instance: DoomWasmModule): Uint8Array {
  if (instance.HEAPU8 && instance.HEAPU8.buffer.byteLength > 0) {
    return instance.HEAPU8
  }
  const memory =
    instance.wasmMemory ??
    instance.wasmExports?.memory ??
    instance.asm?.memory
  if (memory) {
    return new Uint8Array(memory.buffer)
  }
  throw new Error('WASM module did not expose linear memory (HEAPU8 / wasmMemory)')
}

function clearStepTimer(): void {
  if (stepTimer !== null) {
    clearTimeout(stepTimer)
    stepTimer = null
  }
}

function resetTimingWindows(clearLastInterval: boolean): void {
  cycleSamples = []
  frameTimestamps = []
  lastFrameMs = null
  if (clearLastInterval) {
    lastFrameIntervalMs = null
  }
}

function recordCycleSample(now: number, cycles: number): void {
  cycleSamples.push({ t: now, cycles })
  const cutoff = now - CYCLE_WINDOW_MS
  while (cycleSamples.length > 2 && cycleSamples[0].t < cutoff) {
    cycleSamples.shift()
  }
}

function computeMcyclesPerSec(): number {
  if (cycleSamples.length < 2) return 0
  const oldest = cycleSamples[0]
  const newest = cycleSamples[cycleSamples.length - 1]
  const dtMs = newest.t - oldest.t
  if (dtMs < 40) return 0
  const dCycles = newest.cycles - oldest.cycles
  if (dCycles <= 0) return 0
  // cycles / (ms * 1000) == Mcycles/s
  return dCycles / (dtMs * 1000)
}

function computeFps(now: number): number {
  const cutoff = now - FPS_WINDOW_MS
  while (frameTimestamps.length > 0 && frameTimestamps[0] < cutoff) {
    frameTimestamps.shift()
  }

  if (frameTimestamps.length >= 2) {
    const oldest = frameTimestamps[0]
    const newest = frameTimestamps[frameTimestamps.length - 1]
    const spanMs = newest - oldest
    if (spanMs > 0) {
      let fps = ((frameTimestamps.length - 1) * 1000) / spanMs
      const sinceLast = now - newest
      if (lastFrameIntervalMs !== null && sinceLast > lastFrameIntervalMs * 1.5) {
        fps = Math.min(fps, 1000 / sinceLast)
      }
      return fps
    }
  }

  if (lastFrameIntervalMs !== null && lastFrameIntervalMs > 0 && lastFrameMs !== null) {
    const sinceLast = now - lastFrameMs
    const denomMs = Math.max(lastFrameIntervalMs, sinceLast)
    return 1000 / denomMs
  }

  return 0
}

function drainUart(instance: DoomWasmModule): string {
  if (uartScratchPtr === 0) return ''
  let out = ''
  for (let i = 0; i < 16; i++) {
    const n = instance._doom_read_uart(uartScratchPtr, UART_BUF_SIZE) >>> 0
    if (n === 0) break
    const heap = getHeapU8(instance)
    const slice = heap.subarray(uartScratchPtr, uartScratchPtr + n)
    out += textDecoder.decode(slice, { stream: true })
    if (n < UART_BUF_SIZE) break
  }
  return out
}

function readStats(instance: DoomWasmModule, now: number): DoomStats {
  const cycles = instance._doom_get_cycles()
  const retired = instance._doom_get_retired()
  const frames = instance._doom_get_frames() >>> 0
  const redirects = instance._doom_get_redirects() >>> 0
  const dualIssues = instance._doom_get_dual_issues() >>> 0
  const oooIssues = instance._doom_get_ooo_issues() >>> 0
  const pc = instance._doom_get_pc() >>> 0

  recordCycleSample(now, cycles)

  return {
    cycles,
    retired,
    frames,
    redirects,
    dualIssues,
    oooIssues,
    pc,
    mcyclesPerSec: computeMcyclesPerSec(),
    fps: computeFps(now),
    ipc: cycles > 0 ? retired / cycles : 0,
    dualIssuePct: cycles > 0 ? (dualIssues / cycles) * 100 : 0,
  }
}

function loadRomAndWad(instance: DoomWasmModule): void {
  if (!romData || !wadData) {
    throw new Error('ROM or WAD data is missing')
  }

  const romPtr = instance._doom_get_rom_buf(romData.byteLength) >>> 0
  if (romPtr === 0) {
    throw new Error(`Failed to allocate ROM buffer (${romData.byteLength} bytes)`)
  }
  getHeapU8(instance).set(romData, romPtr)

  const wadPtr = instance._doom_get_wad_buf(wadData.byteLength) >>> 0
  if (wadPtr === 0) {
    throw new Error(`Failed to allocate WAD buffer (${wadData.byteLength} bytes)`)
  }
  getHeapU8(instance).set(wadData, wadPtr)

  const ok = instance._doom_init(romData.byteLength, wadData.byteLength, cyclesPerMs)
  if (ok !== 1) {
    throw new Error(`_doom_init failed (returned ${ok})`)
  }
}

async function handleInit(
  req: Extract<DoomWorkerRequest, { type: 'init' }>,
): Promise<void> {
  clearStepTimer()
  running = false
  halted = false

  engine = req.engine
  cyclesPerMs = req.cyclesPerMs
  romData = new Uint8Array(req.romBytes)
  wadData = new Uint8Array(req.wadBytes)
  sliceCycles = engine === 'neo' ? 250_000 : 25_000
  resetTimingWindows(true)

  const base = normalizeBaseUrl(req.baseUrl)
  const stem = engine === 'neo' ? 'doom_neo_sim' : 'doom_verilator'
  const wasmUrl = `${base}${stem}.wasm`
  const jsUrl = `${base}${stem}.mjs`

  post({ type: 'status', stage: 'downloading' })

  const wasmRes = await fetch(wasmUrl)
  if (!wasmRes.ok) {
    throw new Error(`Failed to fetch ${stem}.wasm (${wasmRes.status} ${wasmRes.statusText})`)
  }
  const wasmBinary = new Uint8Array(await wasmRes.arrayBuffer())

  if (disposed) return
  post({ type: 'status', stage: 'initializing' })

  const imported = (await import(/* @vite-ignore */ jsUrl)) as {
    default?: DoomWasmFactory
  } & DoomWasmFactory

  const factory: DoomWasmFactory =
    typeof imported.default === 'function' ? imported.default : imported
  if (typeof factory !== 'function') {
    throw new Error(`Invalid Emscripten ES6 module export at ${jsUrl}`)
  }

  const instance = await factory({
    wasmBinary,
    locateFile: (path: string) => `${base}${path}`,
  })

  if (disposed) return

  mod = instance
  uartScratchPtr = instance._malloc(UART_BUF_SIZE) >>> 0
  if (uartScratchPtr === 0) {
    throw new Error('Failed to allocate UART scratch buffer')
  }

  loadRomAndWad(instance)
  drainUart(instance)

  const now = performance.now()
  lastStatsPostMs = now
  const stats = readStats(instance, now)
  post({ type: 'ready', stats })
}

function stepLoop(): void {
  stepTimer = null
  if (!running || halted || disposed || !mod) return

  const instance = mod
  const t0 = performance.now()
  const rc = instance._doom_step(sliceCycles)
  const now = performance.now()
  const dtMs = now - t0

  if (rc === 1) {
    // Frame ready: copy 320x200 RGBA into a fresh transferable buffer
    if (lastFrameMs !== null) {
      lastFrameIntervalMs = now - lastFrameMs
    }
    lastFrameMs = now
    frameTimestamps.push(now)

    const fbPtr = instance._doom_get_fb_ptr() >>> 0
    const heap = getHeapU8(instance)
    const frame = new Uint8ClampedArray(FB_BYTE_LENGTH)
    frame.set(heap.subarray(fbPtr, fbPtr + FB_BYTE_LENGTH))

    const uart = drainUart(instance)
    const stats = readStats(instance, now)
    lastStatsPostMs = now

    if (dtMs > 28) {
      sliceCycles = Math.max(
        MIN_SLICE_CYCLES,
        Math.round(sliceCycles * (TARGET_SLICE_MS / dtMs)),
      )
    }

    post(
      {
        type: 'frame',
        buffer: frame.buffer,
        stats,
        uart,
      },
      [frame.buffer],
    )
  } else if (rc === 2) {
    halted = true
    running = false
    const uart = drainUart(instance)
    const stats = readStats(instance, now)
    post({ type: 'halted', stats, uart })
    return
  } else {
    // Adapt slice size to keep each step around ~16ms so keys/pause are immediate
    if (dtMs < 1) {
      sliceCycles = Math.min(MAX_SLICE_CYCLES, Math.round(sliceCycles * 1.6))
    } else {
      const factor = Math.max(0.5, Math.min(1.6, TARGET_SLICE_MS / dtMs))
      sliceCycles = Math.max(
        MIN_SLICE_CYCLES,
        Math.min(MAX_SLICE_CYCLES, Math.round(sliceCycles * factor)),
      )
    }

    if (now - lastStatsPostMs >= STATS_INTERVAL_MS) {
      const uart = drainUart(instance)
      const stats = readStats(instance, now)
      lastStatsPostMs = now
      post({ type: 'stats', stats, uart })
    }
  }

  if (running && !halted && !disposed) {
    stepTimer = setTimeout(stepLoop, 0)
  }
}

function handleStart(): void {
  if (!mod || halted || running) return
  running = true
  resetTimingWindows(false)
  const now = performance.now()
  lastStatsPostMs = now
  recordCycleSample(now, mod._doom_get_cycles())
  stepTimer = setTimeout(stepLoop, 0)
}

function handlePause(): void {
  running = false
  clearStepTimer()
  resetTimingWindows(false)
}

function handleReset(req: Extract<DoomWorkerRequest, { type: 'reset' }>): void {
  running = false
  halted = false
  clearStepTimer()
  if (req.wadBytes) {
    wadData = new Uint8Array(req.wadBytes)
  }
  if (typeof req.cyclesPerMs === 'number' && req.cyclesPerMs > 0) {
    cyclesPerMs = req.cyclesPerMs
  }
  sliceCycles = engine === 'neo' ? 250_000 : 25_000
  resetTimingWindows(true)

  if (!mod) {
    // In-flight handleInit will call loadRomAndWad(instance) with the updated
    // wadData/cyclesPerMs and emit the single 'ready' once WASM is initialized.
    return
  }

  loadRomAndWad(mod)
  drainUart(mod)
  const now = performance.now()
  lastStatsPostMs = now
  const stats = readStats(mod, now)
  post({ type: 'ready', stats })
}

function handleDispose(): void {
  disposed = true
  running = false
  clearStepTimer()
  if (mod && uartScratchPtr !== 0) {
    try {
      mod._free(uartScratchPtr)
    } catch {
      // Ignore cleanup errors during teardown
    }
    uartScratchPtr = 0
  }
  mod = null
  romData = null
  wadData = null
}

workerScope.onmessage = (event: MessageEvent<DoomWorkerRequest>) => {
  const req = event.data
  try {
    switch (req.type) {
      case 'init':
        void handleInit(req).catch((err: unknown) => {
          const message = err instanceof Error ? err.message : String(err)
          post({ type: 'error', message })
        })
        break
      case 'start':
        handleStart()
        break
      case 'pause':
        handlePause()
        break
      case 'reset':
        handleReset(req)
        break
      case 'key':
        if (mod && !halted) {
          mod._doom_push_key(req.key & 0xff, req.pressed ? 1 : 0)
        }
        break
      case 'dispose':
        handleDispose()
        break
    }
  } catch (err: unknown) {
    const message = err instanceof Error ? err.message : String(err)
    post({ type: 'error', message })
  }
}
