export type OutputFormat = 'sv' | 'firrtl' | 'dyno' | 'ir'

export interface OutputFormatInfo {
  id: OutputFormat
  label: string
  shortLabel: string
  extension: string
  monacoLanguage: string
}

export const OUTPUT_FORMATS: readonly OutputFormatInfo[] = [
  {
    id: 'sv',
    label: 'SystemVerilog',
    shortLabel: 'SV',
    extension: 'sv',
    monacoLanguage: 'systemverilog',
  },
  {
    id: 'firrtl',
    label: 'FIRRTL',
    shortLabel: 'FIRRTL',
    extension: 'fir',
    monacoLanguage: 'firrtl',
  },
  {
    id: 'dyno',
    label: 'Dyno-IR',
    shortLabel: 'Dyno',
    extension: 'dyno',
    monacoLanguage: 'dyno',
  },
  {
    id: 'ir',
    label: 'HW-IR (JSON)',
    shortLabel: 'IR',
    extension: 'json',
    monacoLanguage: 'json',
  },
] as const

export interface PlaygroundExample {
  id: string
  title: string
  description: string
  code: string
  precompiled: Record<OutputFormat, string>
}

export interface LspPosition {
  line: number
  character: number
}

export interface LspRange {
  start: LspPosition
  end: LspPosition
}

export interface LspLocation {
  uri: string
  range: LspRange
}

export interface LspLocationLink {
  originSelectionRange?: LspRange
  targetUri: string
  targetRange: LspRange
  targetSelectionRange: LspRange
}

export interface LspDiagnosticRelatedInformation {
  location: LspLocation
  message: string
}

export interface LspCodeDescription {
  href: string
}

export interface LspDiagnostic {
  range: LspRange
  severity?: number
  code?: number | string
  codeDescription?: LspCodeDescription
  source?: string
  message: string
  tags?: number[]
  relatedInformation?: LspDiagnosticRelatedInformation[]
}

export interface LspMarkupContent {
  kind: 'plaintext' | 'markdown' | string
  value: string
}

export type LspMarkedString = string | { language: string; value: string }

export interface LspHover {
  contents: LspMarkupContent | LspMarkedString | LspMarkedString[]
  range?: LspRange
}

export interface LspTextEdit {
  range: LspRange
  newText: string
}

export interface LspInsertReplaceEdit {
  newText: string
  insert: LspRange
  replace: LspRange
}

export interface LspCompletionItemLabelDetails {
  detail?: string
  description?: string
}

export interface LspCompletionItem {
  label: string
  labelDetails?: LspCompletionItemLabelDetails
  kind?: number
  tags?: number[]
  detail?: string
  documentation?: string | LspMarkupContent
  deprecated?: boolean
  preselect?: boolean
  sortText?: string
  filterText?: string
  insertText?: string
  insertTextFormat?: number
  textEdit?: LspTextEdit | LspInsertReplaceEdit
  additionalTextEdits?: LspTextEdit[]
  commitCharacters?: string[]
}

export interface LspCompletionList {
  isIncomplete: boolean
  items: LspCompletionItem[]
}

export interface LspParameterInformation {
  label: string | [number, number]
  documentation?: string | LspMarkupContent
}

export interface LspSignatureInformation {
  label: string
  documentation?: string | LspMarkupContent
  parameters?: LspParameterInformation[]
  activeParameter?: number
}

export interface LspSignatureHelp {
  signatures: LspSignatureInformation[]
  activeSignature?: number | null
  activeParameter?: number | null
}

export interface LspDocumentHighlight {
  range: LspRange
  kind?: number
}

export interface LspDocumentSymbol {
  name: string
  detail?: string
  kind: number
  tags?: number[]
  deprecated?: boolean
  range: LspRange
  selectionRange: LspRange
  children?: LspDocumentSymbol[]
}

export interface LspSymbolInformation {
  name: string
  kind: number
  tags?: number[]
  deprecated?: boolean
  location: LspLocation
  containerName?: string
}

export interface LspInlayHintLabelPart {
  value: string
  tooltip?: string | LspMarkupContent
  location?: LspLocation
}

export interface LspInlayHint {
  position: LspPosition
  label: string | LspInlayHintLabelPart[]
  kind?: number
  textEdits?: LspTextEdit[]
  tooltip?: string | LspMarkupContent
  paddingLeft?: boolean
  paddingRight?: boolean
}

export interface LspTextDocumentEdit {
  textDocument: {
    uri: string
    version?: number | null
  }
  edits: LspTextEdit[]
}

export interface LspWorkspaceEdit {
  changes?: Record<string, LspTextEdit[]>
  documentChanges?: Array<LspTextDocumentEdit | Record<string, unknown>>
}

export type LspPrepareRenameResult =
  | LspRange
  | { range: LspRange; placeholder: string }
  | { defaultBehavior: boolean }

export interface LspJsonRpcError {
  code: number
  message: string
  data?: unknown
}

export interface LspJsonRpcMessage {
  jsonrpc?: string
  id?: number | string | null
  method?: string
  params?: unknown
  result?: unknown
  error?: LspJsonRpcError
}

export interface CompileDiagnostic {
  severity: 'error' | 'warning' | 'info' | 'hint' | string
  message: string
  code?: string | null
  uri?: string
  line?: number
  column?: number
  endLine?: number
  endColumn?: number
  range?: LspRange
}

export interface CompileResult {
  ok: boolean
  format: OutputFormat | string
  output: string
  diagnostics: CompileDiagnostic[]
  formattedDiagnostics: string
}

export type WasmLoadStage = 'downloading' | 'initializing'

export interface WasmLoadProgress {
  loaded: number
  total: number | null
  stage: WasmLoadStage
}

export type WorkerRequest =
  | { type: 'init'; wasmBaseUrl: string }
  | { type: 'lsp'; id: number | null; payload: Record<string, unknown> }
  | {
      type: 'compile'
      id: number
      uri: string
      source: string
      format: OutputFormat
    }
  | { type: 'dispose' }

export type WorkerResponse =
  | {
      type: 'progress'
      loaded: number
      total: number | null
      stage: WasmLoadStage
    }
  | { type: 'ready' }
  | { type: 'error'; id?: number | null; message: string }
  | { type: 'lspResponse'; id: number | null; messages: LspJsonRpcMessage[] }
  | {
      type: 'diagnostics'
      uri: string
      diagnostics: LspDiagnostic[]
      version?: number
    }
  | { type: 'compileResult'; id: number; result: CompileResult }
