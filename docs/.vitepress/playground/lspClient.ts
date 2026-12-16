import type * as Monaco from 'monaco-editor'
import { NEO_LANGUAGE_ID } from './monacoNeo'
import type {
  CompileResult,
  LspCompletionItem,
  LspCompletionList,
  LspDiagnostic,
  LspDocumentHighlight,
  LspDocumentSymbol,
  LspHover,
  LspInlayHint,
  LspInsertReplaceEdit,
  LspLocation,
  LspLocationLink,
  LspMarkedString,
  LspMarkupContent,
  LspPosition,
  LspPrepareRenameResult,
  LspRange,
  LspSignatureHelp,
  LspSymbolInformation,
  LspTextDocumentEdit,
  LspTextEdit,
  LspWorkspaceEdit,
  OutputFormat,
  WasmLoadProgress,
  WorkerRequest,
  WorkerResponse,
} from './types'

export type DiagnosticsCallback = (
  uri: string,
  diagnostics: LspDiagnostic[],
  version?: number,
) => void

export type ProgressCallback = (progress: WasmLoadProgress) => void

interface PendingCall<T> {
  resolve: (value: T) => void
  reject: (reason: Error) => void
}

/**
 * Manages the lazy-loaded Neo Emscripten WASM Web Worker, handling
 * LSP JSON-RPC communication, compilation requests, and download progress.
 *
 * 100% SSR-safe: does not touch `window`, `document`, or `Worker` until `enable()` is called.
 */
export class NeoWasmClient {
  private worker: Worker | null = null
  private _isReady = false
  private _isLoading = false
  private nextId = 1
  private initPromise: Promise<void> | null = null
  private initResolve: (() => void) | null = null
  private initReject: ((err: Error) => void) | null = null
  private onProgressCb: ProgressCallback | null = null
  private onDiagnosticsCb: DiagnosticsCallback | null = null
  private pendingLsp = new Map<number, PendingCall<unknown>>()
  private pendingCompile = new Map<number, PendingCall<CompileResult>>()

  get isReady(): boolean {
    return this._isReady
  }

  get isLoading(): boolean {
    return this._isLoading
  }

  /**
   * Spawns the WASM worker, downloads and initializes the Neo WASM bundle,
   * and completes the LSP `initialize`/`initialized` handshake.
   */
  enable(
    wasmBaseUrl: string,
    onProgress?: ProgressCallback,
    onDiagnostics?: DiagnosticsCallback,
  ): Promise<void> {
    if (onProgress) this.onProgressCb = onProgress
    if (onDiagnostics) this.onDiagnosticsCb = onDiagnostics

    if (this._isReady) {
      return Promise.resolve()
    }

    if (this.initPromise) {
      return this.initPromise
    }

    if (typeof Worker === 'undefined') {
      return Promise.reject(
        new Error('Web Workers are not available in this environment'),
      )
    }

    this._isLoading = true

    this.initPromise = new Promise<void>((resolve, reject) => {
      this.initResolve = resolve
      this.initReject = reject

      try {
        const worker = new Worker(
          new URL('./playground.worker.ts', import.meta.url),
          { type: 'module' },
        )

        worker.onmessage = (event: MessageEvent<WorkerResponse>) => {
          this.handleWorkerMessage(event.data)
        }

        worker.onerror = (event: ErrorEvent) => {
          const err = new Error(
            event.message || 'Neo WASM worker encountered an unexpected error',
          )
          this.failInitialization(err)
          this.rejectAllPending(err)
        }

        this.worker = worker
        this.postToWorker({ type: 'init', wasmBaseUrl })
      } catch (err: unknown) {
        const error = err instanceof Error ? err : new Error(String(err))
        this.failInitialization(error)
      }
    })

    return this.initPromise
  }

  /**
   * Sends an LSP request and resolves with the JSON-RPC `result`.
   */
  sendLspRequest<T = unknown>(method: string, params: unknown): Promise<T> {
    if (!this._isReady || !this.worker) {
      return Promise.reject(new Error('Neo WASM client is not ready'))
    }

    const id = this.nextId++
    return new Promise<T>((resolve, reject) => {
      this.pendingLsp.set(id, {
        resolve: resolve as (value: unknown) => void,
        reject,
      })

      this.postToWorker({
        type: 'lsp',
        id,
        payload: {
          jsonrpc: '2.0',
          id,
          method,
          params,
        },
      })
    })
  }

  /**
   * Sends an LSP notification (e.g., `textDocument/didOpen`, `didChange`, `didClose`).
   */
  sendLspNotification(method: string, params: unknown): void {
    if (!this._isReady || !this.worker) return

    this.postToWorker({
      type: 'lsp',
      id: null,
      payload: {
        jsonrpc: '2.0',
        method,
        params,
      },
    })
  }

  /**
   * Convenience wrapper for `textDocument/didOpen`.
   */
  didOpen(
    uri: string,
    text: string,
    version = 1,
    languageId = NEO_LANGUAGE_ID,
  ): void {
    this.sendLspNotification('textDocument/didOpen', {
      textDocument: {
        uri,
        languageId,
        version,
        text,
      },
    })
  }

  /**
   * Convenience wrapper for full-document `textDocument/didChange`.
   */
  didChange(uri: string, text: string, version: number): void {
    this.sendLspNotification('textDocument/didChange', {
      textDocument: {
        uri,
        version,
      },
      contentChanges: [{ text }],
    })
  }

  /**
   * Convenience wrapper for `textDocument/didClose`.
   */
  didClose(uri: string): void {
    this.sendLspNotification('textDocument/didClose', {
      textDocument: { uri },
    })
  }

  /**
   * Compiles Neo source to the requested target format (`sv`, `firrtl`, `dyno`, `ir`).
   */
  compile(
    uri: string,
    source: string,
    format: OutputFormat,
  ): Promise<CompileResult> {
    if (!this._isReady || !this.worker) {
      return Promise.reject(new Error('Neo WASM client is not ready'))
    }

    const id = this.nextId++
    return new Promise<CompileResult>((resolve, reject) => {
      this.pendingCompile.set(id, { resolve, reject })
      this.postToWorker({
        type: 'compile',
        id,
        uri,
        source,
        format,
      })
    })
  }

  /**
   * Terminates the worker and rejects any in-flight promises.
   */
  dispose(): void {
    const err = new Error('NeoWasmClient disposed')
    this.failInitialization(err)
    this.rejectAllPending(err)

    if (this.worker) {
      try {
        this.postToWorker({ type: 'dispose' })
      } catch {
        // Ignore postMessage errors during disposal
      }
      this.worker.terminate()
      this.worker = null
    }

    this._isReady = false
    this._isLoading = false
    this.initPromise = null
    this.onProgressCb = null
    this.onDiagnosticsCb = null
  }

  private postToWorker(msg: WorkerRequest): void {
    this.worker?.postMessage(msg)
  }

  private handleWorkerMessage(msg: WorkerResponse): void {
    switch (msg.type) {
      case 'progress': {
        this.onProgressCb?.({
          loaded: msg.loaded,
          total: msg.total,
          stage: msg.stage,
        })
        break
      }

      case 'ready': {
        this._isReady = true
        this._isLoading = false
        const resolve = this.initResolve
        this.initResolve = null
        this.initReject = null
        resolve?.()
        break
      }

      case 'diagnostics': {
        this.onDiagnosticsCb?.(msg.uri, msg.diagnostics, msg.version)
        break
      }

      case 'lspResponse': {
        let matchedRequestId = false

        for (const rpc of msg.messages) {
          if (typeof rpc.id === 'number') {
            const pending = this.pendingLsp.get(rpc.id)
            if (pending) {
              this.pendingLsp.delete(rpc.id)
              if (rpc.id === msg.id) matchedRequestId = true
              if (rpc.error) {
                pending.reject(
                  new Error(
                    `LSP error (${rpc.error.code}): ${rpc.error.message}`,
                  ),
                )
              } else {
                pending.resolve(rpc.result ?? null)
              }
            }
          }
        }

        // Guard against hanging promises if the server produced no response for this request id
        if (
          typeof msg.id === 'number' &&
          !matchedRequestId &&
          this.pendingLsp.has(msg.id)
        ) {
          const pending = this.pendingLsp.get(msg.id)
          this.pendingLsp.delete(msg.id)
          pending?.resolve(null)
        }
        break
      }

      case 'compileResult': {
        const pending = this.pendingCompile.get(msg.id)
        if (pending) {
          this.pendingCompile.delete(msg.id)
          pending.resolve(msg.result)
        }
        break
      }

      case 'error': {
        const error = new Error(msg.message)
        if (typeof msg.id === 'number') {
          const pendingLsp = this.pendingLsp.get(msg.id)
          if (pendingLsp) {
            this.pendingLsp.delete(msg.id)
            pendingLsp.reject(error)
            return
          }
          const pendingCompile = this.pendingCompile.get(msg.id)
          if (pendingCompile) {
            this.pendingCompile.delete(msg.id)
            pendingCompile.reject(error)
            return
          }
        }
        this.failInitialization(error)
        break
      }
    }
  }

  private failInitialization(error: Error): void {
    if (this._isLoading || this.initReject) {
      this._isLoading = false
      this._isReady = false
      const reject = this.initReject
      this.initResolve = null
      this.initReject = null
      this.initPromise = null
      if (this.worker) {
        this.worker.terminate()
        this.worker = null
      }
      reject?.(error)
    }
  }

  private rejectAllPending(error: Error): void {
    for (const pending of this.pendingLsp.values()) {
      pending.reject(error)
    }
    this.pendingLsp.clear()

    for (const pending of this.pendingCompile.values()) {
      pending.reject(error)
    }
    this.pendingCompile.clear()
  }
}

// ---------------------------------------------------------------------------
// LSP <-> Monaco conversion helpers
// ---------------------------------------------------------------------------

function toLspPosition(pos: Monaco.IPosition): LspPosition {
  return {
    line: Math.max(0, pos.lineNumber - 1),
    character: Math.max(0, pos.column - 1),
  }
}

function fromLspPosition(pos: LspPosition): Monaco.IPosition {
  return {
    lineNumber: Math.max(1, pos.line + 1),
    column: Math.max(1, pos.character + 1),
  }
}

function toLspRange(range: Monaco.IRange): LspRange {
  return {
    start: {
      line: Math.max(0, range.startLineNumber - 1),
      character: Math.max(0, range.startColumn - 1),
    },
    end: {
      line: Math.max(0, range.endLineNumber - 1),
      character: Math.max(0, range.endColumn - 1),
    },
  }
}

function fromLspRange(range: LspRange): Monaco.IRange {
  const startLineNumber = Math.max(1, range.start.line + 1)
  const startColumn = Math.max(1, range.start.character + 1)
  const endLineNumber = Math.max(startLineNumber, range.end.line + 1)
  const endColumn =
    endLineNumber === startLineNumber
      ? Math.max(startColumn, range.end.character + 1)
      : Math.max(1, range.end.character + 1)

  return {
    startLineNumber,
    startColumn,
    endLineNumber,
    endColumn,
  }
}

function isMarkupContent(value: unknown): value is LspMarkupContent {
  return (
    typeof value === 'object' &&
    value !== null &&
    'kind' in value &&
    'value' in value &&
    typeof (value as LspMarkupContent).value === 'string'
  )
}

function toMarkdownString(
  content: string | LspMarkupContent | LspMarkedString | undefined,
): Monaco.IMarkdownString | undefined {
  if (content === undefined || content === null) return undefined

  if (typeof content === 'string') {
    return {
      value: content,
      isTrusted: false,
      supportThemeIcons: true,
    }
  }

  if (isMarkupContent(content)) {
    return {
      value: content.value,
      isTrusted: false,
      supportThemeIcons: true,
    }
  }

  if (
    typeof content === 'object' &&
    'language' in content &&
    'value' in content
  ) {
    return {
      value: `\`\`\`${content.language}\n${content.value}\n\`\`\``,
      isTrusted: false,
      supportThemeIcons: true,
    }
  }

  return undefined
}

function toHoverContents(
  contents: LspHover['contents'],
): Monaco.IMarkdownString[] {
  if (Array.isArray(contents)) {
    return contents
      .map((item) => toMarkdownString(item))
      .filter((item): item is Monaco.IMarkdownString => Boolean(item))
  }
  const single = toMarkdownString(contents)
  return single ? [single] : []
}

function resolveMonacoUri(
  monaco: typeof Monaco,
  uri: string,
  activeUri: string | null,
  model: Monaco.editor.ITextModel,
): Monaco.Uri {
  if (activeUri && uri === activeUri) {
    return model.uri
  }
  return monaco.Uri.parse(uri)
}

function toMonacoCompletionItemKind(
  monaco: typeof Monaco,
  kind?: number,
): Monaco.languages.CompletionItemKind {
  const K = monaco.languages.CompletionItemKind
  switch (kind) {
    case 1:
      return K.Text
    case 2:
      return K.Method
    case 3:
      return K.Function
    case 4:
      return K.Constructor
    case 5:
      return K.Field
    case 6:
      return K.Variable
    case 7:
      return K.Class
    case 8:
      return K.Interface
    case 9:
      return K.Module
    case 10:
      return K.Property
    case 11:
      return K.Unit
    case 12:
      return K.Value
    case 13:
      return K.Enum
    case 14:
      return K.Keyword
    case 15:
      return K.Snippet
    case 16:
      return K.Color
    case 17:
      return K.File
    case 18:
      return K.Reference
    case 19:
      return K.Folder
    case 20:
      return K.EnumMember
    case 21:
      return K.Constant
    case 22:
      return K.Struct
    case 23:
      return K.Event
    case 24:
      return K.Operator
    case 25:
      return K.TypeParameter
    default:
      return K.Text
  }
}

function toMonacoSymbolKind(
  monaco: typeof Monaco,
  kind: number,
): Monaco.languages.SymbolKind {
  const S = monaco.languages.SymbolKind
  switch (kind) {
    case 1:
      return S.File
    case 2:
      return S.Module
    case 3:
      return S.Namespace
    case 4:
      return S.Package
    case 5:
      return S.Class
    case 6:
      return S.Method
    case 7:
      return S.Property
    case 8:
      return S.Field
    case 9:
      return S.Constructor
    case 10:
      return S.Enum
    case 11:
      return S.Interface
    case 12:
      return S.Function
    case 13:
      return S.Variable
    case 14:
      return S.Constant
    case 15:
      return S.String
    case 16:
      return S.Number
    case 17:
      return S.Boolean
    case 18:
      return S.Array
    case 19:
      return S.Object
    case 20:
      return S.Key
    case 21:
      return S.Null
    case 22:
      return S.EnumMember
    case 23:
      return S.Struct
    case 24:
      return S.Event
    case 25:
      return S.Operator
    case 26:
      return S.TypeParameter
    default:
      return S.Variable
  }
}

function toMonacoDocumentHighlightKind(
  monaco: typeof Monaco,
  kind?: number,
): Monaco.languages.DocumentHighlightKind {
  const H = monaco.languages.DocumentHighlightKind
  switch (kind) {
    case 2:
      return H.Read
    case 3:
      return H.Write
    case 1:
    default:
      return H.Text
  }
}

function toMonacoInlayHintKind(
  monaco: typeof Monaco,
  kind?: number,
): Monaco.languages.InlayHintKind | undefined {
  if (kind === 1) return monaco.languages.InlayHintKind.Type
  if (kind === 2) return monaco.languages.InlayHintKind.Parameter
  return undefined
}

function toMonacoMarkerSeverity(
  monaco: typeof Monaco,
  severity?: number,
): Monaco.MarkerSeverity {
  switch (severity) {
    case 1:
      return monaco.MarkerSeverity.Error
    case 2:
      return monaco.MarkerSeverity.Warning
    case 3:
      return monaco.MarkerSeverity.Info
    case 4:
      return monaco.MarkerSeverity.Hint
    default:
      return monaco.MarkerSeverity.Error
  }
}

function isInsertReplaceEdit(
  edit: LspTextEdit | LspInsertReplaceEdit,
): edit is LspInsertReplaceEdit {
  return 'insert' in edit && 'replace' in edit
}

function isLocationLink(
  item: LspLocation | LspLocationLink,
): item is LspLocationLink {
  return 'targetUri' in item
}

function isDocumentSymbol(
  item: LspDocumentSymbol | LspSymbolInformation,
): item is LspDocumentSymbol {
  return 'selectionRange' in item
}

function isTextDocumentEdit(
  item: LspTextDocumentEdit | Record<string, unknown>,
): item is LspTextDocumentEdit {
  return (
    'textDocument' in item &&
    'edits' in item &&
    Array.isArray((item as LspTextDocumentEdit).edits)
  )
}

function convertDocumentSymbol(
  monaco: typeof Monaco,
  sym: LspDocumentSymbol,
): Monaco.languages.DocumentSymbol {
  const tags: Monaco.languages.SymbolTag[] = []
  if (sym.deprecated || sym.tags?.includes(1)) {
    tags.push(monaco.languages.SymbolTag.Deprecated)
  }

  return {
    name: sym.name,
    detail: sym.detail ?? '',
    kind: toMonacoSymbolKind(monaco, sym.kind),
    tags,
    range: fromLspRange(sym.range),
    selectionRange: fromLspRange(sym.selectionRange),
    children: sym.children?.map((child) =>
      convertDocumentSymbol(monaco, child),
    ),
  }
}

function convertCompletionItem(
  monaco: typeof Monaco,
  item: LspCompletionItem,
  defaultRange: Monaco.IRange,
): Monaco.languages.CompletionItem {
  let insertText = item.insertText ?? item.label
  let range: Monaco.IRange | Monaco.languages.CompletionItemRanges = defaultRange

  if (item.textEdit) {
    insertText = item.textEdit.newText
    if (isInsertReplaceEdit(item.textEdit)) {
      range = {
        insert: fromLspRange(item.textEdit.insert),
        replace: fromLspRange(item.textEdit.replace),
      }
    } else {
      range = fromLspRange(item.textEdit.range)
    }
  }

  const label: string | Monaco.languages.CompletionItemLabel = item.labelDetails
    ? {
        label: item.label,
        detail: item.labelDetails.detail,
        description: item.labelDetails.description,
      }
    : item.label

  const tags: Monaco.languages.CompletionItemTag[] | undefined =
    item.deprecated || item.tags?.includes(1)
      ? [monaco.languages.CompletionItemTag.Deprecated]
      : undefined

  const insertTextRules =
    item.insertTextFormat === 2
      ? monaco.languages.CompletionItemInsertTextRule.InsertAsSnippet
      : undefined

  return {
    label,
    kind: toMonacoCompletionItemKind(monaco, item.kind),
    tags,
    detail: item.detail,
    documentation: toMarkdownString(item.documentation),
    sortText: item.sortText,
    filterText: item.filterText,
    preselect: item.preselect,
    insertText,
    insertTextRules,
    range,
    commitCharacters: item.commitCharacters,
    additionalTextEdits: item.additionalTextEdits?.map((edit) => ({
      range: fromLspRange(edit.range),
      text: edit.newText,
    })),
  }
}

// ---------------------------------------------------------------------------
// Public Monaco provider & diagnostics integration
// ---------------------------------------------------------------------------

/**
 * Registers all Neo LSP-backed language providers on Monaco for language `'neo'`.
 * Returns an array of disposables to clean up when the editor unmounts.
 */
export function registerNeoLspProviders(
  monaco: typeof Monaco,
  client: NeoWasmClient,
  getActiveUri: (model: Monaco.editor.ITextModel) => string | null,
): Monaco.IDisposable[] {
  const disposables: Monaco.IDisposable[] = []

  // 1. Hover
  disposables.push(
    monaco.languages.registerHoverProvider(NEO_LANGUAGE_ID, {
      async provideHover(model, position, token) {
        if (!client.isReady || token.isCancellationRequested) return null
        const uri = getActiveUri(model)
        if (!uri) return null

        try {
          const result = await client.sendLspRequest<LspHover | null>(
            'textDocument/hover',
            {
              textDocument: { uri },
              position: toLspPosition(position),
            },
          )
          if (!result || token.isCancellationRequested) return null
          const contents = toHoverContents(result.contents)
          if (contents.length === 0) return null

          return {
            contents,
            range: result.range ? fromLspRange(result.range) : undefined,
          }
        } catch {
          return null
        }
      },
    }),
  )

  // 2. Completion
  disposables.push(
    monaco.languages.registerCompletionItemProvider(NEO_LANGUAGE_ID, {
      triggerCharacters: ['.', ':'],
      async provideCompletionItems(model, position, context, token) {
        if (!client.isReady || token.isCancellationRequested) return null
        const uri = getActiveUri(model)
        if (!uri) return null

        try {
          const triggerKind =
            context.triggerKind ===
            monaco.languages.CompletionTriggerKind.TriggerCharacter
              ? 2
              : context.triggerKind ===
                  monaco.languages.CompletionTriggerKind
                    .TriggerForIncompleteCompletions
                ? 3
                : 1

          const result = await client.sendLspRequest<
            LspCompletionList | LspCompletionItem[] | null
          >('textDocument/completion', {
            textDocument: { uri },
            position: toLspPosition(position),
            context: {
              triggerKind,
              triggerCharacter: context.triggerCharacter,
            },
          })

          if (!result || token.isCancellationRequested) return null

          const word = model.getWordUntilPosition(position)
          const defaultRange: Monaco.IRange = {
            startLineNumber: position.lineNumber,
            endLineNumber: position.lineNumber,
            startColumn: word.startColumn,
            endColumn: word.endColumn,
          }

          const isList = !Array.isArray(result)
          const items = isList ? result.items : result

          return {
            incomplete: isList ? result.isIncomplete : false,
            suggestions: items.map((item) =>
              convertCompletionItem(monaco, item, defaultRange),
            ),
          }
        } catch {
          return null
        }
      },
    }),
  )

  // 3. Signature Help
  disposables.push(
    monaco.languages.registerSignatureHelpProvider(NEO_LANGUAGE_ID, {
      signatureHelpTriggerCharacters: ['(', ','],
      signatureHelpRetriggerCharacters: [','],
      async provideSignatureHelp(model, position, token, context) {
        if (!client.isReady || token.isCancellationRequested) return null
        const uri = getActiveUri(model)
        if (!uri) return null

        try {
          const result = await client.sendLspRequest<LspSignatureHelp | null>(
            'textDocument/signatureHelp',
            {
              textDocument: { uri },
              position: toLspPosition(position),
              context: {
                triggerKind: context.triggerKind,
                triggerCharacter: context.triggerCharacter,
                isRetrigger: context.isRetrigger,
              },
            },
          )

          if (
            !result ||
            !result.signatures?.length ||
            token.isCancellationRequested
          ) {
            return null
          }

          return {
            value: {
              signatures: result.signatures.map((sig) => ({
                label: sig.label,
                documentation: toMarkdownString(sig.documentation),
                activeParameter: sig.activeParameter,
                parameters: (sig.parameters ?? []).map((param) => ({
                  label: param.label,
                  documentation: toMarkdownString(param.documentation),
                })),
              })),
              activeSignature: result.activeSignature ?? 0,
              activeParameter: result.activeParameter ?? 0,
            },
            dispose: () => {},
          }
        } catch {
          return null
        }
      },
    }),
  )

  // 4. Go to Definition
  disposables.push(
    monaco.languages.registerDefinitionProvider(NEO_LANGUAGE_ID, {
      async provideDefinition(model, position, token) {
        if (!client.isReady || token.isCancellationRequested) return null
        const uri = getActiveUri(model)
        if (!uri) return null

        try {
          const result = await client.sendLspRequest<
            LspLocation | LspLocation[] | LspLocationLink[] | null
          >('textDocument/definition', {
            textDocument: { uri },
            position: toLspPosition(position),
          })
          if (!result || token.isCancellationRequested) return null

          const list = Array.isArray(result) ? result : [result]
          if (list.length === 0) return null

          if (isLocationLink(list[0])) {
            return (list as LspLocationLink[]).map((link) => ({
              uri: resolveMonacoUri(monaco, link.targetUri, uri, model),
              range: fromLspRange(link.targetRange),
              targetSelectionRange: fromLspRange(link.targetSelectionRange),
              originSelectionRange: link.originSelectionRange
                ? fromLspRange(link.originSelectionRange)
                : undefined,
            }))
          }

          return (list as LspLocation[]).map((loc) => ({
            uri: resolveMonacoUri(monaco, loc.uri, uri, model),
            range: fromLspRange(loc.range),
          }))
        } catch {
          return null
        }
      },
    }),
  )

  // 5. Document Highlights
  disposables.push(
    monaco.languages.registerDocumentHighlightProvider(NEO_LANGUAGE_ID, {
      async provideDocumentHighlights(model, position, token) {
        if (!client.isReady || token.isCancellationRequested) return null
        const uri = getActiveUri(model)
        if (!uri) return null

        try {
          const result = await client.sendLspRequest<
            LspDocumentHighlight[] | null
          >('textDocument/documentHighlight', {
            textDocument: { uri },
            position: toLspPosition(position),
          })
          if (!result || token.isCancellationRequested) return null

          return result.map((hl) => ({
            range: fromLspRange(hl.range),
            kind: toMonacoDocumentHighlightKind(monaco, hl.kind),
          }))
        } catch {
          return null
        }
      },
    }),
  )

  // 6. Document Symbols (hierarchical DocumentSymbol + flat SymbolInformation fallback)
  disposables.push(
    monaco.languages.registerDocumentSymbolProvider(NEO_LANGUAGE_ID, {
      async provideDocumentSymbols(model, token) {
        if (!client.isReady || token.isCancellationRequested) return null
        const uri = getActiveUri(model)
        if (!uri) return null

        try {
          const result = await client.sendLspRequest<
            Array<LspDocumentSymbol | LspSymbolInformation> | null
          >('textDocument/documentSymbol', {
            textDocument: { uri },
          })
          if (!result || result.length === 0 || token.isCancellationRequested) {
            return null
          }

          return result.map((item) => {
            if (isDocumentSymbol(item)) {
              return convertDocumentSymbol(monaco, item)
            }
            const range = fromLspRange(item.location.range)
            const tags: Monaco.languages.SymbolTag[] = []
            if (item.deprecated || item.tags?.includes(1)) {
              tags.push(monaco.languages.SymbolTag.Deprecated)
            }
            return {
              name: item.name,
              detail: '',
              kind: toMonacoSymbolKind(monaco, item.kind),
              tags,
              containerName: item.containerName,
              range,
              selectionRange: range,
            }
          })
        } catch {
          return null
        }
      },
    }),
  )

  // 7. Inlay Hints
  disposables.push(
    monaco.languages.registerInlayHintsProvider(NEO_LANGUAGE_ID, {
      async provideInlayHints(model, range, token) {
        if (!client.isReady || token.isCancellationRequested) return null
        const uri = getActiveUri(model)
        if (!uri) return null

        try {
          const result = await client.sendLspRequest<LspInlayHint[] | null>(
            'textDocument/inlayHint',
            {
              textDocument: { uri },
              range: toLspRange(range),
            },
          )
          if (!result || token.isCancellationRequested) return null

          const hints: Monaco.languages.InlayHint[] = result.map((hint) => ({
            position: fromLspPosition(hint.position),
            label:
              typeof hint.label === 'string'
                ? hint.label
                : hint.label.map((part) => ({
                    label: part.value,
                    tooltip: toMarkdownString(part.tooltip),
                    location: part.location
                      ? {
                          uri: resolveMonacoUri(
                            monaco,
                            part.location.uri,
                            uri,
                            model,
                          ),
                          range: fromLspRange(part.location.range),
                        }
                      : undefined,
                  })),
            kind: toMonacoInlayHintKind(monaco, hint.kind),
            tooltip: toMarkdownString(hint.tooltip),
            paddingLeft: hint.paddingLeft,
            paddingRight: hint.paddingRight,
            textEdits: hint.textEdits?.map((edit) => ({
              range: fromLspRange(edit.range),
              text: edit.newText,
            })),
          }))

          return {
            hints,
            dispose: () => {},
          }
        } catch {
          return null
        }
      },
    }),
  )

  // 8. Find References
  disposables.push(
    monaco.languages.registerReferenceProvider(NEO_LANGUAGE_ID, {
      async provideReferences(model, position, context, token) {
        if (!client.isReady || token.isCancellationRequested) return null
        const uri = getActiveUri(model)
        if (!uri) return null

        try {
          const result = await client.sendLspRequest<LspLocation[] | null>(
            'textDocument/references',
            {
              textDocument: { uri },
              position: toLspPosition(position),
              context: {
                includeDeclaration: context.includeDeclaration,
              },
            },
          )
          if (!result || token.isCancellationRequested) return null

          return result.map((loc) => ({
            uri: resolveMonacoUri(monaco, loc.uri, uri, model),
            range: fromLspRange(loc.range),
          }))
        } catch {
          return null
        }
      },
    }),
  )

  // 9. Rename (with prepareRename)
  disposables.push(
    monaco.languages.registerRenameProvider(NEO_LANGUAGE_ID, {
      async resolveRenameLocation(model, position, token) {
        if (!client.isReady || token.isCancellationRequested) return null
        const uri = getActiveUri(model)
        if (!uri) return null

        try {
          const result =
            await client.sendLspRequest<LspPrepareRenameResult | null>(
              'textDocument/prepareRename',
              {
                textDocument: { uri },
                position: toLspPosition(position),
              },
            )

          if (
            !result ||
            token.isCancellationRequested ||
            ('defaultBehavior' in result && !result.defaultBehavior)
          ) {
            return {
              range: {
                startLineNumber: position.lineNumber,
                startColumn: position.column,
                endLineNumber: position.lineNumber,
                endColumn: position.column,
              },
              text: '',
              rejectReason: 'This symbol cannot be renamed.',
            }
          }

          if ('defaultBehavior' in result) {
            const word = model.getWordAtPosition(position)
            if (!word) {
              return {
                range: {
                  startLineNumber: position.lineNumber,
                  startColumn: position.column,
                  endLineNumber: position.lineNumber,
                  endColumn: position.column,
                },
                text: '',
                rejectReason: 'No symbol found at cursor.',
              }
            }
            return {
              range: {
                startLineNumber: position.lineNumber,
                startColumn: word.startColumn,
                endLineNumber: position.lineNumber,
                endColumn: word.endColumn,
              },
              text: word.word,
            }
          }

          if ('range' in result) {
            const range = fromLspRange(result.range)
            return {
              range,
              text: result.placeholder ?? model.getValueInRange(range),
            }
          }

          const range = fromLspRange(result)
          return {
            range,
            text: model.getValueInRange(range),
          }
        } catch (err: unknown) {
          return {
            range: {
              startLineNumber: position.lineNumber,
              startColumn: position.column,
              endLineNumber: position.lineNumber,
              endColumn: position.column,
            },
            text: '',
            rejectReason:
              err instanceof Error
                ? err.message
                : 'This symbol cannot be renamed.',
          }
        }
      },

      async provideRenameEdits(model, position, newName, token) {
        if (!client.isReady || token.isCancellationRequested) return null
        const uri = getActiveUri(model)
        if (!uri) return null

        try {
          const result = await client.sendLspRequest<LspWorkspaceEdit | null>(
            'textDocument/rename',
            {
              textDocument: { uri },
              position: toLspPosition(position),
              newName,
            },
          )
          if (!result || token.isCancellationRequested) {
            return { edits: [] }
          }

          const edits: Monaco.languages.IWorkspaceTextEdit[] = []

          if (result.changes) {
            for (const [targetUri, textEdits] of Object.entries(
              result.changes,
            )) {
              const resource = resolveMonacoUri(monaco, targetUri, uri, model)
              const versionId =
                resource.toString() === model.uri.toString()
                  ? model.getVersionId()
                  : undefined
              for (const edit of textEdits) {
                edits.push({
                  resource,
                  versionId,
                  textEdit: {
                    range: fromLspRange(edit.range),
                    text: edit.newText,
                  },
                })
              }
            }
          }

          if (result.documentChanges) {
            for (const change of result.documentChanges) {
              if (!isTextDocumentEdit(change)) continue
              const resource = resolveMonacoUri(
                monaco,
                change.textDocument.uri,
                uri,
                model,
              )
              const versionId =
                resource.toString() === model.uri.toString()
                  ? model.getVersionId()
                  : undefined
              for (const edit of change.edits) {
                edits.push({
                  resource,
                  versionId,
                  textEdit: {
                    range: fromLspRange(edit.range),
                    text: edit.newText,
                  },
                })
              }
            }
          }

          return { edits }
        } catch (err: unknown) {
          return {
            edits: [],
            rejectReason:
              err instanceof Error ? err.message : 'Rename failed.',
          }
        }
      },
    }),
  )

  return disposables
}

/**
 * Converts LSP diagnostics to Monaco markers and applies them to `model`
 * under owner `'neo-lsp'`.
 */
export function applyLspDiagnostics(
  monaco: typeof Monaco,
  model: Monaco.editor.ITextModel,
  diagnostics: LspDiagnostic[],
  activeUri?: string,
): void {
  const markers: Monaco.editor.IMarkerData[] = diagnostics.map((diag) => {
    const range = fromLspRange(diag.range)

    let code: Monaco.editor.IMarkerData['code']
    if (diag.code !== undefined && diag.code !== null) {
      const codeStr = String(diag.code)
      if (diag.codeDescription?.href) {
        code = {
          value: codeStr,
          target: monaco.Uri.parse(diag.codeDescription.href),
        }
      } else {
        code = codeStr
      }
    }

    const tags: Monaco.MarkerTag[] = []
    if (diag.tags?.includes(1)) {
      tags.push(monaco.MarkerTag.Unnecessary)
    }
    if (diag.tags?.includes(2)) {
      tags.push(monaco.MarkerTag.Deprecated)
    }

    const relatedInformation: Monaco.editor.IRelatedInformation[] | undefined =
      diag.relatedInformation?.map((rel) => {
        const relRange = fromLspRange(rel.location.range)
        return {
          resource: resolveMonacoUri(
            monaco,
            rel.location.uri,
            activeUri ?? null,
            model,
          ),
          message: rel.message,
          startLineNumber: relRange.startLineNumber,
          startColumn: relRange.startColumn,
          endLineNumber: relRange.endLineNumber,
          endColumn: relRange.endColumn,
        }
      })

    return {
      severity: toMonacoMarkerSeverity(monaco, diag.severity),
      message: diag.message,
      source: diag.source ?? 'neo',
      code,
      startLineNumber: range.startLineNumber,
      startColumn: range.startColumn,
      endLineNumber: range.endLineNumber,
      endColumn: range.endColumn,
      tags: tags.length > 0 ? tags : undefined,
      relatedInformation:
        relatedInformation && relatedInformation.length > 0
          ? relatedInformation
          : undefined,
    }
  })

  monaco.editor.setModelMarkers(model, 'neo-lsp', markers)
}
