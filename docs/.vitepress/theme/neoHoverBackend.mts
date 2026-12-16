import { execFileSync } from 'node:child_process'
import { accessSync, constants, existsSync, readFileSync, statSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'

export interface NeoDocLink {
  label: string
  href: string
  kind: string
}

export interface NeoHoverEntry {
  category: string
  signature: string
  excerpt: string
  links: NeoDocLink[]
}

export interface NeoSymbolHover {
  category: string
  signature: string
  meta?: string
  docKey?: string
}

export interface NeoAnnotatedSpan {
  line: number
  startCol: number
  endCol: number
  docKey?: string
  symbol?: NeoSymbolHover
}

interface NeoWasmHoverModule {
  _neo_playground_doc_catalog(): number
  _neo_playground_annotate_hovers(reqPtr: number): number
  _neo_playground_free_string(ptr: number): void
  _malloc(size: number): number
  _free(ptr: number): void
  UTF8ToString(ptr: number): string
  stringToUTF8(str: string, outPtr: number, maxBytesToWrite: number): void
  lengthBytesUTF8(str: string): number
}

interface NeoHoverBackend {
  kind: 'wasm' | 'cli'
  getCatalog(): Record<string, NeoHoverEntry>
  annotate(source: string, preamble?: string): NeoAnnotatedSpan[]
}

interface HoverBackendState {
  backend?: NeoHoverBackend
  initPromise?: Promise<void>
  catalog?: Record<string, NeoHoverEntry>
  cache: Map<string, NeoAnnotatedSpan[]>
}

const BACKEND_STATE_KEY = Symbol.for('neo.docs.hoverBackend')
const MAX_EXEC_BUFFER_BYTES = 16 * 1024 * 1024

function getBackendState(): HoverBackendState {
  const g = globalThis as Record<symbol, HoverBackendState | undefined>
  let state = g[BACKEND_STATE_KEY]
  if (!state) {
    state = { cache: new Map() }
    g[BACKEND_STATE_KEY] = state
  }
  return state
}

function isRepoRoot(dir: string): boolean {
  return (
    existsSync(resolve(dir, 'Cargo.toml')) &&
    existsSync(resolve(dir, 'docs'))
  )
}

/**
 * Finds the Neo repository root from known VitePress / module directories,
 * even when VitePress bundles `config.mts` into a temporary directory.
 */
export function findRepoRoot(): string {
  const vpConfig = (globalThis as { VITEPRESS_CONFIG?: { srcDir?: string } })
    .VITEPRESS_CONFIG
  const candidates = [
    dirname(fileURLToPath(import.meta.url)),
    process.cwd(),
    vpConfig?.srcDir,
  ].filter((d): d is string => Boolean(d))

  for (const start of candidates) {
    let dir = resolve(start)
    for (;;) {
      if (isRepoRoot(dir)) {
        return dir
      }
      const parent = dirname(dir)
      if (parent === dir) break
      dir = parent
    }
  }

  throw new Error(
    `Could not locate Neo repository root (Cargo.toml + docs/) from: ${candidates.join(', ')}`,
  )
}

function isExecutableFile(filePath: string): boolean {
  try {
    if (!existsSync(filePath) || !statSync(filePath).isFile()) {
      return false
    }
    if (process.platform !== 'win32') {
      accessSync(filePath, constants.X_OK)
    }
    return true
  } catch {
    return false
  }
}

function findCliBinary(repoRoot: string): string {
  const exeName = process.platform === 'win32' ? 'neo.exe' : 'neo'
  const candidates = [
    process.env.NEO_BIN?.trim() || undefined,
    resolve(repoRoot, 'target', 'release', exeName),
    resolve(repoRoot, 'target', 'debug', exeName),
  ].filter((c): c is string => Boolean(c))

  for (const candidate of candidates) {
    if (isExecutableFile(candidate)) {
      return candidate
    }
  }

  throw new Error(
    `Neo hover compiler backend unavailable: neither docs/public/wasm/neo_wasm.{mjs,wasm} nor a native \`neo\` binary was found (checked ${candidates.join(', ')}). Run \`cargo build --release --bin neo\` or \`./scripts/build-wasm.sh\` first.`,
  )
}

function createCliBackend(repoRoot: string): NeoHoverBackend {
  const bin = findCliBinary(repoRoot)
  return {
    kind: 'cli',
    getCatalog() {
      const stdout = execFileSync(bin, ['doc-hovers', '--catalog'], {
        encoding: 'utf8',
        maxBuffer: MAX_EXEC_BUFFER_BYTES,
      })
      return JSON.parse(stdout) as Record<string, NeoHoverEntry>
    },
    annotate(source: string, preamble?: string) {
      const payload = preamble ? { source, preamble } : { source }
      const stdout = execFileSync(bin, ['doc-hovers'], {
        input: JSON.stringify(payload),
        encoding: 'utf8',
        maxBuffer: MAX_EXEC_BUFFER_BYTES,
      })
      return JSON.parse(stdout) as NeoAnnotatedSpan[]
    },
  }
}

async function tryCreateWasmBackend(
  repoRoot: string,
): Promise<NeoHoverBackend | undefined> {
  const mjsPath = resolve(repoRoot, 'docs', 'public', 'wasm', 'neo_wasm.mjs')
  const wasmPath = resolve(repoRoot, 'docs', 'public', 'wasm', 'neo_wasm.wasm')
  if (!existsSync(mjsPath) || !existsSync(wasmPath)) {
    return undefined
  }

  const modUrl = pathToFileURL(mjsPath).href
  const factoryMod = (await import(/* @vite-ignore */ modUrl)) as {
    default?: (arg?: { wasmBinary?: Uint8Array }) => Promise<NeoWasmHoverModule>
  }
  if (typeof factoryMod.default !== 'function') {
    throw new Error(`Invalid Neo WASM module at ${mjsPath}: missing default export`)
  }

  const wasmBinary = readFileSync(wasmPath)
  const mod = await factoryMod.default({ wasmBinary })

  const requiredFns: Array<keyof NeoWasmHoverModule> = [
    '_neo_playground_doc_catalog',
    '_neo_playground_annotate_hovers',
    '_neo_playground_free_string',
    '_malloc',
    '_free',
    'UTF8ToString',
    'stringToUTF8',
    'lengthBytesUTF8',
  ]
  for (const fnName of requiredFns) {
    if (typeof mod[fnName] !== 'function') {
      throw new Error(
        `Neo WASM bundle at ${mjsPath} is missing required export \`${fnName}\`. Rebuild it with \`./scripts/build-wasm.sh\`.`,
      )
    }
  }

  return {
    kind: 'wasm',
    getCatalog() {
      const outPtr = mod._neo_playground_doc_catalog()
      if (!outPtr) {
        return {}
      }
      try {
        return JSON.parse(mod.UTF8ToString(outPtr)) as Record<string, NeoHoverEntry>
      } finally {
        mod._neo_playground_free_string(outPtr)
      }
    },
    annotate(source: string, preamble?: string) {
      const reqJson = JSON.stringify(preamble ? { source, preamble } : { source })
      const byteLen = mod.lengthBytesUTF8(reqJson) + 1
      const reqPtr = mod._malloc(byteLen)
      if (!reqPtr) {
        throw new Error(`Neo WASM _malloc(${byteLen}) failed`)
      }
      let outPtr = 0
      try {
        mod.stringToUTF8(reqJson, reqPtr, byteLen)
        outPtr = mod._neo_playground_annotate_hovers(reqPtr)
        if (!outPtr) {
          return []
        }
        return JSON.parse(mod.UTF8ToString(outPtr)) as NeoAnnotatedSpan[]
      } finally {
        mod._free(reqPtr)
        if (outPtr) {
          mod._neo_playground_free_string(outPtr)
        }
      }
    },
  }
}

/**
 * Initializes the shared Neo documentation hover backend (`neo_wasm.mjs` when
 * built, otherwise native `neo doc-hovers` CLI). Safe to call concurrently.
 */
export async function initNeoHoverBackend(): Promise<void> {
  const state = getBackendState()
  if (state.backend) return
  if (state.initPromise) {
    await state.initPromise
    return
  }

  state.initPromise = (async () => {
    const repoRoot = findRepoRoot()
    state.backend =
      (await tryCreateWasmBackend(repoRoot)) ?? createCliBackend(repoRoot)
  })()

  try {
    await state.initPromise
  } catch (err) {
    state.initPromise = undefined
    throw err
  }
}

function ensureBackendSync(): NeoHoverBackend {
  const state = getBackendState()
  if (!state.backend) {
    state.backend = createCliBackend(findRepoRoot())
  }
  return state.backend
}

/**
 * Returns the canonical compiler hover documentation catalog keyed by construct
 * key, cached for the lifetime of the VitePress build/dev process.
 */
export function getNeoDocCatalogSync(): Record<string, NeoHoverEntry> {
  const state = getBackendState()
  if (!state.catalog) {
    state.catalog = ensureBackendSync().getCatalog()
  }
  return state.catalog
}

/**
 * Annotates a Neo source snippet (with optional hidden preamble declarations)
 * using the compiler's typechecker and lexer, caching identical inputs.
 */
export function annotateNeoHoversSync(
  source: string,
  preamble?: string,
): NeoAnnotatedSpan[] {
  const state = getBackendState()
  const cacheKey = `${preamble ?? ''}\0${source}`
  const cached = state.cache.get(cacheKey)
  if (cached) {
    return cached
  }
  const spans = ensureBackendSync().annotate(source, preamble)
  state.cache.set(cacheKey, spans)
  return spans
}
