import { createHighlight } from './highlight.mts'

// Hero examples, highlighted at build time with the same Shiki setup as the
// docs' own code blocks. Each source holds both the rejected and the fixed
// program using inline markers:
//   `{+...+}` text the fix inserts
//   `{-...-}` text the fix removes
//   `<<...>>` span the compiler reports in the rejected program
// Errors come verbatim from `neo check`.
const HERO_PREAMBLE = `module Mult(fast: Bool, t: Timing) {
  let latency = if fast { 2 } else { 5 };
  input a(t): Int(32);
  input b(t): Int(32);
  output out(t + latency): Int(32);
} {
  assign out = Reg(a + b, cycles: latency);
}
module Adder(t: Timing) {
  input a(t): Int(32);
  input b(t): Int(32);
  output out(t + 1): Int(32);
} {
  assign out = Reg(a + b);
}`

const example = {
  file: 'multiply_add.neo',
  foldRange: [3, 7] as [number, number],
  foldLabel: '5 port lines',
  source: `// Mult: 2 cycles when fast, 5 otherwise; Adder: 1 cycle
module MultiplyAdd(fast: Bool, t: Timing) {
  let latency = if fast { 2 } else { 5 };
  input a(t): Int(32);
  input b(t): Int(32);
  input c(t): Int(32);
  output out(t + latency + 1): Int(32);
} {
  mod mult = Mult(fast, t);
  mod add = Adder(t + latency);
  assign {
    mult.a = a; mult.b = b;
    add.a = mult.out;
    add.b = <<Reg(c, cycles: {-2-}{+latency+})>>;
    out = add.out;
  }
}`,
  error: 'error[timing_mismatch]',
  message: [
    'Expected timing `t + fast ? 2 : 5`, but got `t + 2`.',
    'note: for example, when `fast = false`',
  ],
  bug: 'You added a smaller 5-cycle multiplier option to save area, but left `c` delayed by 2 cycles. It passes tests on the fast build, then silently mixes operands from different cycles when `fast` is `false`.',
  fix: '`c` is now delayed by `latency` cycles in both configurations, so it always arrives at `Adder` alongside the multiplier output.',
}

interface HeroExample {
  file: string
  lines: string[]
  foldRange: [number, number]
  foldLabel: string
  /** Length of the longest inserted text. */
  typed: number
  error: string
  message: string[]
  bug: string
  fix: string
}

declare const data: HeroExample
export { data }

interface Mark {
  kind: 'same' | 'ins' | 'del'
  error: boolean
  /** Position within an insertion (1-based), or -1. */
  index: number
}

function parse(marked: string) {
  let bugText = ''
  let fixText = ''
  let insIndex = -1
  let mode: 'same' | 'ins' | 'del' = 'same'
  let error = false
  let typed = 0
  const marks: Mark[] = []

  for (const part of marked.split(/(\{\+|\+\}|\{-|-\}|<<|>>)/)) {
    if (part === '{+') {
      mode = 'ins'
      insIndex = 0
    } else if (part === '+}') {
      mode = 'same'
      insIndex = -1
    } else if (part === '{-') {
      mode = 'del'
    } else if (part === '-}') {
      mode = 'same'
    } else if (part === '<<') {
      error = true
    } else if (part === '>>') {
      error = false
    } else {
      for (const c of part) {
        if (mode === 'same') {
          bugText += c
          fixText += c
          marks.push({ kind: 'same', error, index: -1 })
        } else if (mode === 'ins') {
          fixText += c
          typed = Math.max(typed, ++insIndex)
          marks.push({ kind: 'ins', error, index: insIndex })
        } else {
          bugText += c
          marks.push({ kind: 'del', error, index: -1 })
        }
      }
    }
  }
  return { bugText, fixText, marks, typed }
}

interface StyledChar {
  /** Leading HTML tags (e.g. `<span ...>`, `<span class="line">`, closing tags). */
  prefix: string
  /** The rendered character or HTML entity. */
  char: string
  /** Active Shiki span opening tag for this character, if any. */
  openSpan: string
}

/** Splits a Shiki `<pre>...</pre>` block into per-character tokens and trailing tags. */
function tokenizeShiki(html: string) {
  const tokens: StyledChar[] = []
  let prefix = ''
  let openSpan = ''
  const re = /<(?:[^>"']|"[^"]*"|'[^']*')*>|&[^;]+;|[^]/g
  let m: RegExpExecArray | null
  while ((m = re.exec(html)) !== null) {
    const tok = m[0]
    if (tok.startsWith('<')) {
      prefix += tok
      if (tok.startsWith('<span ') && tok.includes('style=')) {
        const styleMatch = /style="[^"]*"/.exec(tok)
        openSpan = styleMatch ? `<span ${styleMatch[0]}>` : ''
      } else if (tok === '</span>') openSpan = ''
    } else {
      tokens.push({ prefix, char: tok, openSpan })
      prefix = ''
    }
  }
  return { tokens, suffix: prefix }
}

/**
 * Merges Shiki-highlighted `bugHtml` and `fixHtml` according to `marks`,
 * preserving accurate syntax coloring for both removed and inserted spans.
 */
function mergeHighlighted(bugHtml: string, fixHtml: string, marks: Mark[]) {
  const bug = tokenizeShiki(bugHtml)
  const fix = tokenizeShiki(fixHtml)
  let bi = 0
  let fi = 0
  let out = ''

  for (const mark of marks) {
    if (mark.kind === 'del') {
      const bt = bug.tokens[bi++]
      if (!bt) throw new Error('Hero example: bug token underflow')
      // Render deleted char with its own Shiki color inside a `.del` span.
      const cls = ['del', mark.error && 'err'].filter(Boolean).join(' ')
      const colored = bt.openSpan ? `${bt.openSpan}${bt.char}</span>` : bt.char
      out += `<span class="${cls}">${colored}</span>`
    } else {
      const ft = fix.tokens[fi++]
      if (!ft) throw new Error('Hero example: fix token underflow')
      if (mark.kind === 'same') bi++
      out += ft.prefix
      if (!mark.error && mark.kind === 'same') {
        out += ft.char
      } else {
        const cls = [mark.error && 'err', mark.kind === 'ins' && 'ins']
          .filter(Boolean)
          .join(' ')
        const style = mark.index >= 0 ? ` style="--i:${mark.index}"` : ''
        out += `<span class="${cls}"${style}>${ft.char}</span>`
      }
    }
  }

  if (bi !== bug.tokens.length || fi !== fix.tokens.length) {
    throw new Error(
      `Hero example token mismatch: bug ${bi}/${bug.tokens.length}, fix ${fi}/${fix.tokens.length}`,
    )
  }

  return out + fix.suffix
}

function escapeHtml(text: string) {
  return text
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
}

/** Converts backtick spans to `<code>` tags, escaping everything else. */
function formatInlineCode(text: string) {
  return escapeHtml(text).replace(/`([^`]+)`/g, '<code>$1</code>')
}

function formatDiagnosticLine(line: string) {
  return formatInlineCode(line).replace(
    /^(note:)/,
    '<span class="diag-note">$1</span>',
  )
}

export default {
  async load(): Promise<HeroExample> {
    const highlight = await createHighlight()
    const { source, message, bug, fix, ...rest } = example
    const { bugText, fixText, marks, typed } = parse(source)
    const rawHtml = mergeHighlighted(
      highlight(bugText, 'neo', HERO_PREAMBLE),
      highlight(fixText, 'neo', HERO_PREAMBLE),
      marks,
    )
    const lines = rawHtml.replace(/^<pre[^>]*><code[^>]*>|<\/code><\/pre>$/g, '').split('\n')
    if (lines.length !== fixText.split('\n').length) {
      throw new Error(
        `Hero example ${rest.file}: line count mismatch (${lines.length} vs ${fixText.split('\n').length})`,
      )
    }
    return {
      ...rest,
      typed,
      lines,
      message: message.map(formatDiagnosticLine),
      bug: formatInlineCode(bug),
      fix: formatInlineCode(fix),
    }
  },
}
