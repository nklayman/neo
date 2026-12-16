import type * as Monaco from 'monaco-editor'

export const NEO_LANGUAGE_ID = 'neo'
export const FIRRTL_LANGUAGE_ID = 'firrtl'
export const DYNO_LANGUAGE_ID = 'dyno'
export const NEO_LIGHT_THEME = 'neo-light'
export const NEO_DARK_THEME = 'neo-dark'

let environmentConfigured = false
let themesRegistered = false

export interface MonacoWorkerConstructors {
  EditorWorker: new () => Worker
  JsonWorker?: new () => Worker
}

/**
 * Configures `self.MonacoEnvironment` for Vite / VitePress builds.
 * Safe to invoke in SSR (no-ops when not in a browser environment).
 */
export function setupMonacoEnvironment(
  workers?: MonacoWorkerConstructors,
): void {
  if (environmentConfigured) return
  if (typeof window === 'undefined' || typeof self === 'undefined') return

  const globalSelf = self as typeof self & {
    MonacoEnvironment?: Monaco.Environment
  }

  if (!globalSelf.MonacoEnvironment && workers) {
    globalSelf.MonacoEnvironment = {
      getWorker(_moduleId: string, label: string): Worker {
        if (label === 'json' && workers.JsonWorker) {
          return new workers.JsonWorker()
        }
        return new workers.EditorWorker()
      },
    }
  }

  environmentConfigured = true
}

/**
 * Language configuration matching `vscode-extension/language-configuration.json`.
 */
export const NEO_LANGUAGE_CONFIG: Monaco.languages.LanguageConfiguration = {
  comments: {
    lineComment: '//',
  },
  brackets: [
    ['{', '}'],
    ['[', ']'],
    ['(', ')'],
  ],
  autoClosingPairs: [
    { open: '{', close: '}' },
    { open: '[', close: ']' },
    { open: '(', close: ')' },
    { open: '"', close: '"', notIn: ['string'] },
  ],
  surroundingPairs: [
    { open: '{', close: '}' },
    { open: '[', close: ']' },
    { open: '(', close: ')' },
    { open: '"', close: '"' },
  ],
  wordPattern: /[a-zA-Z_][a-zA-Z0-9_]*/,
}

/**
 * Monarch tokenizer matching `vscode-extension/syntaxes/neo.tmLanguage.json`.
 */
export const NEO_MONARCH_LANGUAGE: Monaco.languages.IMonarchLanguage = {
  defaultToken: '',
  tokenPostfix: '.neo',

  controlKeywords: ['if', 'else', 'for', 'assign', 'comb', 'seq', 'case', 'match'],
  declarationKeywords: [
    'module',
    'enum',
    'struct',
    'interface',
    'union',
    'import',
    'pub',
    'where',
  ],
  storageKeywords: [
    'input',
    'output',
    'logic',
    'reg',
    'noreset',
    'mod',
    'provides',
    'consumes',
    'get',
    'let',
  ],
  castKeywords: ['as'],
  booleans: ['true', 'false'],

  brackets: [
    { open: '{', close: '}', token: 'delimiter.curly' },
    { open: '[', close: ']', token: 'delimiter.square' },
    { open: '(', close: ')', token: 'delimiter.parenthesis' },
  ],

  tokenizer: {
    root: [
      // Line comments
      [/\/\/.*$/, 'comment'],

      // Strings
      [/"([^"\\]|\\.)*$/, 'string.invalid'],
      [/"/, { token: 'string.quote', bracket: '@open', next: '@string' }],

      // Annotations (e.g., @top)
      [/@[a-zA-Z_][a-zA-Z0-9_]*/, 'annotation'],

      // Numbers: hex and decimal
      [/\b0[xX][0-9a-fA-F]+\b/, 'number.hex'],
      [/\b[0-9]+\b/, 'number'],

      // Capitalized type / module identifiers (matching _*[A-Z][a-zA-Z0-9_]*)
      [/_*[A-Z][a-zA-Z0-9_]*\b/, 'type.identifier'],

      // Range operators before single-dot member rules
      [/\.\.=|\.\./, 'operator.range'],

      // Member calls and member fields after '.'
      [
        /(\.)([a-zA-Z_][a-zA-Z0-9_]*)(\s*)(?=\()/,
        ['delimiter.dot', 'entity.function', ''],
      ],
      [/(\.)([a-zA-Z_][a-zA-Z0-9_]*)/, ['delimiter.dot', 'variable.member']],

      // Identifiers & keywords
      [
        /[a-zA-Z_][a-zA-Z0-9_]*/,
        {
          cases: {
            '@controlKeywords': 'keyword.control',
            '@declarationKeywords': 'keyword.declaration',
            '@storageKeywords': 'keyword.storage',
            '@castKeywords': 'keyword.cast',
            '@booleans': 'constant.boolean',
            '@default': 'identifier',
          },
        },
      ],

      // Whitespace
      { include: '@whitespace' },

      // Brackets
      [/[{}()[\]]/, '@brackets'],

      // Punctuation
      [/::/, 'delimiter.namespace'],
      [/:/, 'delimiter.colon'],
      [/,/, 'delimiter.comma'],
      [/;/, 'delimiter.semicolon'],
      [/\./, 'delimiter.dot'],

      // Operators (longest match first)
      [/=>/, 'operator.fatArrow'],
      [/->/, 'operator.arrow'],
      [/>>>|<<|>>/, 'operator.shift'],
      [/==|!=|<=|>=/, 'operator.comparison'],
      [/&&|\|\|/, 'operator.logical'],
      [/##/, 'operator.cat'],
      [/#/, 'operator.hash'],
      [/[<>]/, 'operator.comparison'],
      [/=/, 'operator.assignment'],
      [/!/, 'operator.logical'],
      [/\?/, 'operator.ternary'],
      [/[+\-*/%]/, 'operator.arithmetic'],
      [/[&|^~]/, 'operator.bitwise'],
    ],

    string: [
      [/[^\\"]+/, 'string'],
      [/\\./, 'string.escape'],
      [/"/, { token: 'string.quote', bracket: '@close', next: '@pop' }],
    ],

    whitespace: [[/[ \t\r\n]+/, 'white']],
  },
}

/**
 * Language configuration for FIRRTL output.
 */
export const FIRRTL_LANGUAGE_CONFIG: Monaco.languages.LanguageConfiguration = {
  comments: {
    lineComment: ';',
  },
  brackets: [
    ['{', '}'],
    ['[', ']'],
    ['(', ')'],
    ['<', '>'],
  ],
  autoClosingPairs: [
    { open: '{', close: '}' },
    { open: '[', close: ']' },
    { open: '(', close: ')' },
    { open: '"', close: '"', notIn: ['string'] },
  ],
  wordPattern: /[a-zA-Z_][a-zA-Z0-9_$-]*/,
}

/**
 * Monarch tokenizer for FIRRTL (3.x / 4.x) emitted by Neo.
 */
export const FIRRTL_MONARCH_LANGUAGE: Monaco.languages.IMonarchLanguage = {
  defaultToken: '',
  tokenPostfix: '.firrtl',

  keywords: [
    'FIRRTL',
    'version',
    'circuit',
    'public',
    'module',
    'extmodule',
    'intmodule',
    'parameter',
    'input',
    'output',
    'wire',
    'reg',
    'regreset',
    'cmem',
    'smem',
    'mem',
    'infer',
    'mport',
    'node',
    'inst',
    'of',
    'connect',
    'invalidate',
    'is',
    'invalid',
    'when',
    'else',
    'skip',
    'stop',
    'printf',
    'assert',
    'assume',
    'cover',
    'flip',
    'const',
    'define',
    'layer',
    'layerblock',
    'type',
    'intrinsic',
    'with',
    'reset',
    'read',
    'write',
    'rdwr',
    'old',
    'new',
    'undefined',
  ],

  typeKeywords: [
    'UInt',
    'SInt',
    'Clock',
    'Reset',
    'AsyncReset',
    'Analog',
    'Fixed',
    'Interval',
    'Probe',
    'RWProbe',
    'String',
    'Integer',
    'Double',
    'List',
    'Path',
    'Bool',
  ],

  primops: [
    'add',
    'sub',
    'mul',
    'div',
    'rem',
    'lt',
    'leq',
    'gt',
    'geq',
    'eq',
    'neq',
    'pad',
    'asUInt',
    'asSInt',
    'asClock',
    'asAsyncReset',
    'shl',
    'shr',
    'dshl',
    'dshr',
    'cvt',
    'neg',
    'not',
    'and',
    'or',
    'xor',
    'andr',
    'orr',
    'xorr',
    'cat',
    'bits',
    'head',
    'tail',
    'mux',
    'validif',
    'ref',
  ],

  brackets: [
    { open: '{', close: '}', token: 'delimiter.curly' },
    { open: '[', close: ']', token: 'delimiter.square' },
    { open: '(', close: ')', token: 'delimiter.parenthesis' },
  ],

  tokenizer: {
    root: [
      // Comments
      [/;.*$/, 'comment'],

      // Info locators like @[main.neo 12:4]
      [/@\[[^\]]*\]/, 'annotation'],

      // Strings
      [/"([^"\\]|\\.)*$/, 'string.invalid'],
      [/"/, { token: 'string.quote', bracket: '@open', next: '@string' }],

      // Version numbers (e.g. 3.3.0)
      [/\b\d+\.\d+\.\d+\b/, 'number'],

      // Radix & integer literals
      [/\b0[hHxX][0-9a-fA-F_]+\b/, 'number.hex'],
      [/\b0[bB][01_]+\b/, 'number'],
      [/\b0[oO][0-7_]+\b/, 'number'],
      [/-?\b[0-9]+\b/, 'number'],

      // Keywords, built-in types, primops, identifiers
      [
        /[a-zA-Z_][a-zA-Z0-9_$]*/,
        {
          cases: {
            '@keywords': 'keyword',
            '@typeKeywords': 'type.identifier',
            '@primops': 'entity.function',
            '@default': 'identifier',
          },
        },
      ],

      // Whitespace
      [/[ \t\r\n]+/, 'white'],

      // Brackets & angle widths
      [/[{}()[\]]/, '@brackets'],
      [/[<>]/, 'delimiter.angle'],

      // Operators / punctuation
      [/<=|<-|=>|->|=/, 'operator'],
      [/[:,.]/, 'delimiter'],
    ],

    string: [
      [/[^\\"]+/, 'string'],
      [/\\./, 'string.escape'],
      [/"/, { token: 'string.quote', bracket: '@close', next: '@pop' }],
    ],
  },
}

/**
 * Language configuration for Dyno-IR output.
 */
export const DYNO_LANGUAGE_CONFIG: Monaco.languages.LanguageConfiguration = {
  comments: {
    lineComment: '//',
  },
  brackets: [
    ['{', '}'],
    ['[', ']'],
    ['(', ')'],
  ],
  autoClosingPairs: [
    { open: '{', close: '}' },
    { open: '[', close: ']' },
    { open: '(', close: ')' },
    { open: '"', close: '"', notIn: ['string'] },
  ],
  wordPattern: /[%#a-zA-Z_][a-zA-Z0-9_']*/,
}

/**
 * Monarch tokenizer for Dyno-IR (`.dyno`) emitted by Neo.
 */
export const DYNO_MONARCH_LANGUAGE: Monaco.languages.IMonarchLanguage = {
  defaultToken: '',
  tokenPostfix: '.dyno',

  declOpcodes: [
    'MODULE_DEF',
    'INPUT_REGISTER_DEF',
    'OUTPUT_REGISTER_DEF',
    'INOUT_REGISTER_DEF',
    'REF_REGISTER_DEF',
    'REGISTER_DEF',
    'TRIGGER_DEF',
    'INSTANCE',
    'COMB_PROCESS_DEF',
    'SEQ_PROCESS_DEF',
    'INIT_PROCESS_DEF',
    'FINAL_PROCESS_DEF',
  ],

  controlOpcodes: ['IF', 'SWITCH', 'CASE', 'CASE_DEFAULT', 'CASE_X', 'CASE_Z', 'YIELD'],

  typeKeywords: [
    'module',
    'block',
    'register',
    'wire',
    'trigger',
    'process',
    'string',
    'pointer',
    'pos',
    'neg',
    'any',
  ],

  brackets: [
    { open: '{', close: '}', token: 'delimiter.curly' },
    { open: '[', close: ']', token: 'delimiter.square' },
    { open: '(', close: ')', token: 'delimiter.parenthesis' },
  ],

  tokenizer: {
    root: [
      // Comments
      [/\/\/.*$/, 'comment'],

      // Source location annotations like ["seq.neo:1:1-1"]
      [/\["[^"]*"(?:,\s*"[^"]*")*\]/, 'annotation'],

      // Strings
      [/"([^"\\]|\\.)*$/, 'string.invalid'],
      [/"/, { token: 'string.quote', bracket: '@open', next: '@string' }],

      // Dyno sized constants like #8'd0, #80'h1234_56789abc_def01122, #4'b1010
      [/#\d+'[hH][0-9a-fA-F_xXzZ?]+/, 'number.hex'],
      [/#\d+'[dDbBoO][0-9_xXzZ?]+/, 'number'],

      // SSA identifiers (%r0, %w1, %b0, %Top, %0)
      [/%[a-zA-Z0-9_]+/, 'variable.member'],

      // Plain integers (widths, trigger counts, etc.)
      [/\b[0-9]+\b/, 'number'],

      // Opcodes and types
      [
        /[A-Z][A-Z0-9_]*/,
        {
          cases: {
            '@declOpcodes': 'keyword.declaration',
            '@controlOpcodes': 'keyword.control',
            '@default': 'entity.function',
          },
        },
      ],
      [
        /[a-z_][a-zA-Z0-9_]*/,
        {
          cases: {
            '@typeKeywords': 'type.identifier',
            '@default': 'identifier',
          },
        },
      ],

      // Whitespace
      [/[ \t\r\n]+/, 'white'],

      // Brackets & punctuation
      [/[{}()[\]]/, '@brackets'],
      [/[:,]/, 'delimiter'],
    ],

    string: [
      [/[^\\"]+/, 'string'],
      [/\\./, 'string.escape'],
      [/"/, { token: 'string.quote', bracket: '@close', next: '@pop' }],
    ],
  },
}

/**
 * Registers the `dyno` language, configuration, and Monarch tokenizer with Monaco.
 */
export function registerDynoLanguage(monaco: typeof Monaco): void {
  const alreadyRegistered = monaco.languages
    .getLanguages()
    .some((lang) => lang.id === DYNO_LANGUAGE_ID)

  if (!alreadyRegistered) {
    monaco.languages.register({
      id: DYNO_LANGUAGE_ID,
      extensions: ['.dyno'],
      aliases: ['Dyno-IR', 'dyno', 'Dyno'],
    })
  }

  monaco.languages.setLanguageConfiguration(
    DYNO_LANGUAGE_ID,
    DYNO_LANGUAGE_CONFIG,
  )
  monaco.languages.setMonarchTokensProvider(
    DYNO_LANGUAGE_ID,
    DYNO_MONARCH_LANGUAGE,
  )
}

/**
 * Registers the `neo` language, configuration, and Monarch tokenizer with Monaco.
 */
export function registerNeoLanguage(monaco: typeof Monaco): void {
  const alreadyRegistered = monaco.languages
    .getLanguages()
    .some((lang) => lang.id === NEO_LANGUAGE_ID)

  if (!alreadyRegistered) {
    monaco.languages.register({
      id: NEO_LANGUAGE_ID,
      extensions: ['.neo'],
      aliases: ['Neo', 'neo', 'Neo HDL'],
    })
  }

  monaco.languages.setLanguageConfiguration(NEO_LANGUAGE_ID, NEO_LANGUAGE_CONFIG)
  monaco.languages.setMonarchTokensProvider(
    NEO_LANGUAGE_ID,
    NEO_MONARCH_LANGUAGE,
  )
}

/**
 * Registers the `firrtl` language, configuration, and Monarch tokenizer with Monaco.
 */
export function registerFirrtlLanguage(monaco: typeof Monaco): void {
  const alreadyRegistered = monaco.languages
    .getLanguages()
    .some((lang) => lang.id === FIRRTL_LANGUAGE_ID)

  if (!alreadyRegistered) {
    monaco.languages.register({
      id: FIRRTL_LANGUAGE_ID,
      extensions: ['.fir'],
      aliases: ['FIRRTL', 'firrtl'],
    })
  }

  monaco.languages.setLanguageConfiguration(
    FIRRTL_LANGUAGE_ID,
    FIRRTL_LANGUAGE_CONFIG,
  )
  monaco.languages.setMonarchTokensProvider(
    FIRRTL_LANGUAGE_ID,
    FIRRTL_MONARCH_LANGUAGE,
  )
}

/**
 * Defines `neo-light` and `neo-dark` Monaco themes tuned to VitePress.
 */
export function registerNeoThemes(monaco: typeof Monaco): void {
  if (themesRegistered) return

  monaco.editor.defineTheme(NEO_LIGHT_THEME, {
    base: 'vs',
    inherit: true,
    rules: [
      { token: 'comment', foreground: '6e7781', fontStyle: 'italic' },
      { token: 'annotation', foreground: 'b45309', fontStyle: 'bold' },
      { token: 'keyword', foreground: '7c3aed' },
      { token: 'keyword.control', foreground: '7c3aed' },
      { token: 'keyword.declaration', foreground: '6d28d9', fontStyle: 'bold' },
      { token: 'keyword.storage', foreground: '0f766e' },
      { token: 'keyword.cast', foreground: '7c3aed' },
      { token: 'constant.boolean', foreground: 'c2410c' },
      { token: 'type.identifier', foreground: '0369a1' },
      { token: 'type', foreground: '0369a1' },
      { token: 'entity.function', foreground: '1d4ed8' },
      { token: 'variable.member', foreground: '0f4c81' },
      { token: 'identifier', foreground: '24292f' },
      { token: 'number', foreground: 'b45309' },
      { token: 'number.hex', foreground: 'b45309' },
      { token: 'string', foreground: '15803d' },
      { token: 'string.quote', foreground: '15803d' },
      { token: 'string.escape', foreground: '0d9488' },
      { token: 'string.invalid', foreground: 'dc2626' },
      { token: 'operator', foreground: '4b5563' },
      { token: 'operator.hash', foreground: 'b45309', fontStyle: 'bold' },
      { token: 'operator.fatArrow', foreground: '7c3aed' },
      { token: 'operator.arrow', foreground: '7c3aed' },
      { token: 'delimiter', foreground: '6b7280' },
    ],
    colors: {
      'editor.background': '#ffffff',
      'editor.foreground': '#24292f',
      'editorLineNumber.foreground': '#9ca3af',
      'editorLineNumber.activeForeground': '#374151',
      'editorGutter.background': '#f9fafb',
      'editor.lineHighlightBackground': '#f3f4f6',
      'editor.selectionBackground': '#dbeafe',
      'editor.inactiveSelectionBackground': '#eff6ff',
      'editorCursor.foreground': '#4f46e5',
      'editorInlayHint.foreground': '#64748b',
      'editorInlayHint.background': '#f1f5f9',
      'editorWidget.background': '#ffffff',
      'editorWidget.border': '#e2e8f0',
      'editorSuggestWidget.background': '#ffffff',
      'editorSuggestWidget.border': '#e2e8f0',
      'editorSuggestWidget.selectedBackground': '#eef2ff',
      'editorHoverWidget.background': '#ffffff',
      'editorHoverWidget.border': '#e2e8f0',
    },
  })

  monaco.editor.defineTheme(NEO_DARK_THEME, {
    base: 'vs-dark',
    inherit: true,
    rules: [
      { token: 'comment', foreground: '7f8c98', fontStyle: 'italic' },
      { token: 'annotation', foreground: 'fbbf24', fontStyle: 'bold' },
      { token: 'keyword', foreground: 'c084fc' },
      { token: 'keyword.control', foreground: 'c084fc' },
      { token: 'keyword.declaration', foreground: 'a78bfa', fontStyle: 'bold' },
      { token: 'keyword.storage', foreground: '2dd4bf' },
      { token: 'keyword.cast', foreground: 'c084fc' },
      { token: 'constant.boolean', foreground: 'fb923c' },
      { token: 'type.identifier', foreground: '38bdf8' },
      { token: 'type', foreground: '38bdf8' },
      { token: 'entity.function', foreground: '60a5fa' },
      { token: 'variable.member', foreground: '93c5fd' },
      { token: 'identifier', foreground: 'e2e8f0' },
      { token: 'number', foreground: 'fbbf24' },
      { token: 'number.hex', foreground: 'fbbf24' },
      { token: 'string', foreground: '4ade80' },
      { token: 'string.quote', foreground: '4ade80' },
      { token: 'string.escape', foreground: '5eead4' },
      { token: 'string.invalid', foreground: 'f87171' },
      { token: 'operator', foreground: '94a3b8' },
      { token: 'operator.hash', foreground: 'fbbf24', fontStyle: 'bold' },
      { token: 'operator.fatArrow', foreground: 'c084fc' },
      { token: 'operator.arrow', foreground: 'c084fc' },
      { token: 'delimiter', foreground: '64748b' },
    ],
    colors: {
      'editor.background': '#161618',
      'editor.foreground': '#e2e8f0',
      'editorLineNumber.foreground': '#52525b',
      'editorLineNumber.activeForeground': '#a1a1aa',
      'editorGutter.background': '#161618',
      'editor.lineHighlightBackground': '#202127',
      'editor.selectionBackground': '#312e81',
      'editor.inactiveSelectionBackground': '#1e1b4b',
      'editorCursor.foreground': '#818cf8',
      'editorInlayHint.foreground': '#94a3b8',
      'editorInlayHint.background': '#23262f',
      'editorWidget.background': '#1b1b1f',
      'editorWidget.border': '#2e2e32',
      'editorSuggestWidget.background': '#1b1b1f',
      'editorSuggestWidget.border': '#2e2e32',
      'editorSuggestWidget.selectedBackground': '#2e2b5e',
      'editorHoverWidget.background': '#1b1b1f',
      'editorHoverWidget.border': '#2e2e32',
    },
  })

  themesRegistered = true
}

/**
 * Convenience helper to configure MonacoEnvironment, Neo, FIRRTL & Dyno-IR languages,
 * and the Neo light/dark themes in one idempotent call.
 */
export function configureNeoMonaco(
  monaco: typeof Monaco,
  workers?: MonacoWorkerConstructors,
): void {
  setupMonacoEnvironment(workers)
  registerNeoLanguage(monaco)
  registerFirrtlLanguage(monaco)
  registerDynoLanguage(monaco)
  registerNeoThemes(monaco)
}
