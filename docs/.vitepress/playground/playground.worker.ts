import type {
  CompileResult,
  LspDiagnostic,
  LspJsonRpcMessage,
  OutputFormat,
  WorkerRequest,
  WorkerResponse,
} from './types'

interface NeoWasmModule {
  _neo_playground_create(): number
  _neo_playground_destroy(ptr: number): void
  _neo_playground_lsp_message(ptr: number, jsonPtr: number): number
  _neo_playground_compile(
    ptr: number,
    uriPtr: number,
    sourcePtr: number,
    formatPtr: number,
  ): number
  _neo_playground_free_string(ptr: number): void
  _malloc(size: number): number
  _free(ptr: number): void
  UTF8ToString(ptr: number): string
  stringToUTF8(str: string, outPtr: number, maxBytesToWrite: number): void
  lengthBytesUTF8(str: string): number
}

type NeoWasmFactory = (moduleArg?: {
  wasmBinary?: Uint8Array
  locateFile?: (path: string, prefix: string) => string
}) => Promise<NeoWasmModule>

const workerScope = self as unknown as {
  postMessage(message: WorkerResponse): void
  onmessage: ((ev: MessageEvent<WorkerRequest>) => void) | null
}

let wasmMod: NeoWasmModule | null = null
let playgroundPtr = 0
let initPromise: Promise<void> | null = null

function post(msg: WorkerResponse): void {
  workerScope.postMessage(msg)
}

function normalizeBaseUrl(baseUrl: string): string {
  if (!baseUrl) return '/'
  return baseUrl.endsWith('/') ? baseUrl : `${baseUrl}/`
}

function allocUtf8(mod: NeoWasmModule, value: string): number {
  const byteLength = mod.lengthBytesUTF8(value) + 1
  const ptr = mod._malloc(byteLength)
  if (ptr === 0) {
    throw new Error(`WASM _malloc(${byteLength}) failed`)
  }
  mod.stringToUTF8(value, ptr, byteLength)
  return ptr
}

async function fetchWasmWithProgress(wasmUrl: string): Promise<Uint8Array> {
  const response = await fetch(wasmUrl)
  if (!response.ok) {
    throw new Error(
      `Failed to fetch Neo WASM (${response.status} ${response.statusText}) from ${wasmUrl}`,
    )
  }

  const contentLengthHeader = response.headers.get('content-length')
  const parsedTotal = contentLengthHeader ? Number(contentLengthHeader) : NaN
  const total =
    Number.isFinite(parsedTotal) && parsedTotal > 0 ? parsedTotal : null

  if (!response.body) {
    const buffer = new Uint8Array(await response.arrayBuffer())
    post({
      type: 'progress',
      loaded: buffer.byteLength,
      total: total ?? buffer.byteLength,
      stage: 'downloading',
    })
    return buffer
  }

  const reader = response.body.getReader()
  const chunks: Uint8Array[] = []
  let loaded = 0
  let lastReportTime = 0

  post({ type: 'progress', loaded: 0, total, stage: 'downloading' })

  for (;;) {
    const { done, value } = await reader.read()
    if (done) break
    if (value && value.byteLength > 0) {
      chunks.push(value)
      loaded += value.byteLength
      const now = performance.now()
      if (now - lastReportTime >= 32) {
        lastReportTime = now
        post({ type: 'progress', loaded, total, stage: 'downloading' })
      }
    }
  }

  post({
    type: 'progress',
    loaded,
    total: total ?? loaded,
    stage: 'downloading',
  })

  const combined = new Uint8Array(loaded)
  let offset = 0
  for (const chunk of chunks) {
    combined.set(chunk, offset)
    offset += chunk.byteLength
  }
  return combined
}

function invokeLspRaw(payload: Record<string, unknown>): LspJsonRpcMessage[] {
  if (!wasmMod || playgroundPtr === 0) {
    throw new Error('Neo WASM playground is not initialized')
  }

  const json = JSON.stringify(payload)
  const jsonPtr = allocUtf8(wasmMod, json)
  let resPtr = 0
  try {
    resPtr = wasmMod._neo_playground_lsp_message(playgroundPtr, jsonPtr)
    if (resPtr === 0) {
      return []
    }
    const raw = wasmMod.UTF8ToString(resPtr)
    if (!raw) {
      return []
    }
    const parsed: unknown = JSON.parse(raw)
    if (Array.isArray(parsed)) {
      return parsed as LspJsonRpcMessage[]
    }
    if (parsed && typeof parsed === 'object') {
      return [parsed as LspJsonRpcMessage]
    }
    return []
  } finally {
    wasmMod._free(jsonPtr)
    if (resPtr !== 0) {
      wasmMod._neo_playground_free_string(resPtr)
    }
  }
}

function emitDiagnosticsNotifications(messages: LspJsonRpcMessage[]): void {
  for (const msg of messages) {
    if (
      msg.method === 'textDocument/publishDiagnostics' &&
      msg.params &&
      typeof msg.params === 'object'
    ) {
      const params = msg.params as {
        uri?: string
        diagnostics?: LspDiagnostic[]
        version?: number
      }
      if (typeof params.uri === 'string' && Array.isArray(params.diagnostics)) {
        post({
          type: 'diagnostics',
          uri: params.uri,
          diagnostics: params.diagnostics,
          version: params.version,
        })
      }
    }
  }
}

function invokeCompile(
  uri: string,
  source: string,
  format: OutputFormat,
): CompileResult {
  if (!wasmMod || playgroundPtr === 0) {
    throw new Error('Neo WASM playground is not initialized')
  }

  let uriPtr = 0
  let sourcePtr = 0
  let formatPtr = 0
  let resPtr = 0

  try {
    uriPtr = allocUtf8(wasmMod, uri)
    sourcePtr = allocUtf8(wasmMod, source)
    formatPtr = allocUtf8(wasmMod, format)

    resPtr = wasmMod._neo_playground_compile(
      playgroundPtr,
      uriPtr,
      sourcePtr,
      formatPtr,
    )
    if (resPtr === 0) {
      throw new Error('Neo compiler returned a null result pointer')
    }

    const raw = wasmMod.UTF8ToString(resPtr)
    return JSON.parse(raw) as CompileResult
  } finally {
    if (uriPtr !== 0) wasmMod._free(uriPtr)
    if (sourcePtr !== 0) wasmMod._free(sourcePtr)
    if (formatPtr !== 0) wasmMod._free(formatPtr)
    if (resPtr !== 0) wasmMod._neo_playground_free_string(resPtr)
  }
}

async function initializeWasm(wasmBaseUrl: string): Promise<void> {
  if (wasmMod && playgroundPtr !== 0) {
    post({ type: 'ready' })
    return
  }

  if (initPromise) {
    await initPromise
    post({ type: 'ready' })
    return
  }

  initPromise = (async () => {
    const base = normalizeBaseUrl(wasmBaseUrl)
    const wasmUrl = `${base}neo_wasm.wasm`
    const jsUrl = `${base}neo_wasm.mjs`

    const wasmBinary = await fetchWasmWithProgress(wasmUrl)

    post({
      type: 'progress',
      loaded: wasmBinary.byteLength,
      total: wasmBinary.byteLength,
      stage: 'initializing',
    })

    const imported = (await import(/* @vite-ignore */ jsUrl)) as {
      default?: NeoWasmFactory
    } & NeoWasmFactory
    const factory: NeoWasmFactory =
      typeof imported.default === 'function' ? imported.default : imported

    if (typeof factory !== 'function') {
      throw new Error(`Invalid Emscripten ES6 module export at ${jsUrl}`)
    }

    const mod = await factory({
      wasmBinary,
      locateFile: (path: string) => `${base}${path}`,
    })

    const ptr = mod._neo_playground_create()
    if (ptr === 0) {
      throw new Error('Failed to create Neo playground instance')
    }

    wasmMod = mod
    playgroundPtr = ptr

    let docsBaseUrl: string | undefined
    try {
      const origin = self.location?.origin
      const refUrl =
        origin && origin !== 'null' ? origin : self.location.href
      docsBaseUrl = new URL('..', new URL(base, refUrl)).href.replace(/\/$/, '')
    } catch {
      docsBaseUrl = undefined
    }

    // Perform LSP initialize + initialized handshake
    const initMessages = invokeLspRaw({
      jsonrpc: '2.0',
      id: 0,
      method: 'initialize',
      params: {
        processId: null,
        rootUri: 'file:///playground',
        initializationOptions: docsBaseUrl ? { docsBaseUrl } : {},
        capabilities: {
          textDocument: {
            publishDiagnostics: {
              relatedInformation: true,
            },
            documentSymbol: {
              hierarchicalDocumentSymbolSupport: true,
            },
            hover: {
              contentFormat: ['markdown', 'plaintext'],
            },
            completion: {
              completionItem: {
                snippetSupport: true,
                documentationFormat: ['markdown', 'plaintext'],
              },
            },
            signatureHelp: {
              signatureInformation: {
                documentationFormat: ['markdown', 'plaintext'],
                parameterInformation: {
                  labelOffsetSupport: true,
                },
              },
            },
            rename: {
              prepareSupport: true,
            },
            inlayHint: {},
          },
        },
        workspaceFolders: [
          {
            uri: 'file:///playground',
            name: 'playground',
          },
        ],
      },
    })
    emitDiagnosticsNotifications(initMessages)

    const initializedMessages = invokeLspRaw({
      jsonrpc: '2.0',
      method: 'initialized',
      params: {},
    })
    emitDiagnosticsNotifications(initializedMessages)
  })()

  try {
    await initPromise
    post({ type: 'ready' })
  } catch (err) {
    initPromise = null
    if (wasmMod && playgroundPtr !== 0) {
      try {
        wasmMod._neo_playground_destroy(playgroundPtr)
      } catch {
        // Ignore cleanup errors during failed init
      }
    }
    playgroundPtr = 0
    wasmMod = null
    throw err
  }
}

function disposeWasm(): void {
  if (wasmMod && playgroundPtr !== 0) {
    try {
      wasmMod._neo_playground_destroy(playgroundPtr)
    } catch {
      // Ignore cleanup errors on shutdown
    }
  }
  playgroundPtr = 0
  wasmMod = null
  initPromise = null
}

workerScope.onmessage = (event: MessageEvent<WorkerRequest>) => {
  const req = event.data
  if (!req || typeof req !== 'object') return

  switch (req.type) {
    case 'init': {
      initializeWasm(req.wasmBaseUrl).catch((err: unknown) => {
        post({
          type: 'error',
          id: null,
          message: err instanceof Error ? err.message : String(err),
        })
      })
      break
    }

    case 'lsp': {
      try {
        const messages = invokeLspRaw(req.payload)
        emitDiagnosticsNotifications(messages)
        post({
          type: 'lspResponse',
          id: req.id ?? null,
          messages,
        })
      } catch (err: unknown) {
        post({
          type: 'error',
          id: req.id ?? null,
          message: err instanceof Error ? err.message : String(err),
        })
      }
      break
    }

    case 'compile': {
      try {
        const result = invokeCompile(req.uri, req.source, req.format)
        post({
          type: 'compileResult',
          id: req.id,
          result,
        })
      } catch (err: unknown) {
        post({
          type: 'error',
          id: req.id,
          message: err instanceof Error ? err.message : String(err),
        })
      }
      break
    }

    case 'dispose': {
      disposeWasm()
      break
    }
  }
}

export {}
