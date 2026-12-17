export interface Mark {
  kind: 'same' | 'ins' | 'del'
  error: boolean
  /**
   * 1-based typing step within inserted code, 0 for immediate characters on an
   * inserted line (newline and leading indentation), or -1 for unchanged/deleted.
   */
  index: number
}

export interface MarkedLine {
  html: string
  kind: 'same' | 'ins'
}

export function parseMarkedCode(marked: string): {
  bugText: string
  fixText: string
  marks: Mark[]
  typed: number
} {
  let bugText = ''
  let fixText = ''
  let insIndex = 0
  let mode: 'same' | 'ins' | 'del' = 'same'
  let error = false
  let typed = 0
  let atInsertedLineStart = false
  const marks: Mark[] = []

  for (const part of marked.split(/(\{\+|\+\}|\{-|-\}|<<|>>)/)) {
    if (part === '{+') {
      mode = 'ins'
      atInsertedLineStart = false
    } else if (part === '+}') {
      mode = 'same'
      atInsertedLineStart = false
    } else if (part === '{-') {
      mode = 'del'
      atInsertedLineStart = false
    } else if (part === '-}') {
      mode = 'same'
      atInsertedLineStart = false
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
          if (c === '\n') {
            atInsertedLineStart = true
            marks.push({ kind: 'ins', error, index: 0 })
          } else if (atInsertedLineStart && (c === ' ' || c === '\t')) {
            marks.push({ kind: 'ins', error, index: 0 })
          } else {
            atInsertedLineStart = false
            insIndex += 1
            typed = Math.max(typed, insIndex)
            marks.push({ kind: 'ins', error, index: insIndex })
          }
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
  prefix: string
  char: string
  openSpan: string
}

function tokenizeShiki(html: string): { tokens: StyledChar[]; suffix: string } {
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
      } else if (tok === '</span>') {
        openSpan = ''
      }
    } else {
      tokens.push({ prefix, char: tok, openSpan })
      prefix = ''
    }
  }
  return { tokens, suffix: prefix }
}

function computeLineKinds(marks: Mark[], fixText: string): Array<'same' | 'ins'> {
  const kinds: Array<'same' | 'ins'> = []
  let fi = 0
  let hasSame = false
  let hasIns = false

  for (const mark of marks) {
    if (mark.kind === 'del') continue
    const ch = fixText[fi++]
    if (ch === '\n') {
      kinds.push(!hasSame && hasIns ? 'ins' : 'same')
      hasSame = false
      hasIns = false
    } else if (mark.kind === 'same') {
      hasSame = true
    } else {
      hasIns = true
    }
  }
  kinds.push(!hasSame && hasIns ? 'ins' : 'same')
  return kinds
}

/**
 * Merges Shiki-highlighted `bugHtml` and `fixHtml` according to `marks`,
 * splitting into per-line HTML strings with balanced Shiki line spans.
 */
export function mergeHighlightedLines(
  bugHtml: string,
  fixHtml: string,
  marks: Mark[],
  fixText: string,
): MarkedLine[] {
  const bug = tokenizeShiki(bugHtml)
  const fix = tokenizeShiki(fixHtml)
  let bi = 0
  let fi = 0
  let out = ''

  for (const mark of marks) {
    if (mark.kind === 'del') {
      const bt = bug.tokens[bi++]
      if (!bt) throw new Error('Marked code: bug token underflow')
      const cls = ['del', mark.error && 'err'].filter(Boolean).join(' ')
      const colored = bt.openSpan ? `${bt.openSpan}${bt.char}</span>` : bt.char
      out += `<span class="${cls}">${colored}</span>`
    } else {
      const ft = fix.tokens[fi++]
      if (!ft) throw new Error('Marked code: fix token underflow')
      if (mark.kind === 'same') bi++
      out += ft.prefix
      if (ft.char === '\n') {
        out += '\n'
      } else if (mark.kind === 'ins' && mark.index === 0) {
        out += ft.char
      } else if (!mark.error && mark.kind === 'same') {
        out += ft.char
      } else {
        const cls = [mark.error && 'err', mark.kind === 'ins' && 'ins']
          .filter(Boolean)
          .join(' ')
        const style = mark.index > 0 ? ` style="--i:${mark.index}"` : ''
        out += `<span class="${cls}"${style}>${ft.char}</span>`
      }
    }
  }

  if (bi !== bug.tokens.length || fi !== fix.tokens.length) {
    throw new Error(
      `Marked code token mismatch: bug ${bi}/${bug.tokens.length}, fix ${fi}/${fix.tokens.length}`,
    )
  }

  const merged = out + fix.suffix
  const rawLines = merged
    .replace(/^<pre[^>]*><code[^>]*>|<\/code><\/pre>$/g, '')
    .split('\n')
  const expectedLineCount = fixText.split('\n').length
  if (rawLines.length !== expectedLineCount) {
    throw new Error(
      `Marked code line count mismatch (${rawLines.length} vs ${expectedLineCount})`,
    )
  }

  const lineKinds = computeLineKinds(marks, fixText)
  return rawLines.map((html, i) => ({
    html,
    kind: lineKinds[i] ?? 'same',
  }))
}
