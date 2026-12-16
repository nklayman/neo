import type { Element, ElementContent, Properties, Text } from 'hast'
import type { ShikiTransformer } from 'shiki'
import {
  annotateNeoHoversSync,
  type NeoAnnotatedSpan,
} from './neoHoverBackend.mts'

const PREAMBLE_KEY = Symbol.for('neo.docs.hoverPreamble')

export function getNeoHoverPreamble(): string | undefined {
  return (globalThis as Record<symbol, string | undefined>)[PREAMBLE_KEY]
}

/**
 * Runs `fn` with an active hidden Neo declaration preamble stored on `globalThis`,
 * bridging separate VitePress config-loader and data-loader module instances.
 */
export function withNeoHoverPreamble<T>(
  preamble: string | undefined,
  fn: () => T,
): T {
  const g = globalThis as Record<symbol, string | undefined>
  const prev = g[PREAMBLE_KEY]
  if (preamble === undefined) {
    delete g[PREAMBLE_KEY]
  } else {
    g[PREAMBLE_KEY] = preamble
  }
  try {
    return fn()
  } finally {
    if (prev === undefined) {
      delete g[PREAMBLE_KEY]
    } else {
      g[PREAMBLE_KEY] = prev
    }
  }
}

function extractText(node: ElementContent): string {
  if (node.type === 'text') return node.value
  if (node.type === 'element') {
    let out = ''
    for (const child of node.children) {
      out += extractText(child)
    }
    return out
  }
  return ''
}

function mergeClassList(existing: unknown, extra: string): string {
  const parts: string[] = []
  if (typeof existing === 'string') {
    for (const cls of existing.split(/\s+/)) {
      if (cls) parts.push(cls)
    }
  } else if (Array.isArray(existing)) {
    for (const cls of existing) {
      if (typeof cls === 'string' && cls) parts.push(cls)
    }
  }
  if (!parts.includes(extra)) parts.push(extra)
  return parts.join(' ')
}

function buildAnnotatedProps(
  origProps: Properties,
  span: NeoAnnotatedSpan,
): Properties {
  const props: Properties = {}
  // Keep `style` first so downstream HTML tokenizers like heroCode.data.mts see `<span style=...`.
  if (origProps.style !== undefined) {
    props.style = origProps.style
  }
  for (const [k, v] of Object.entries(origProps)) {
    if (k === 'style' || k === 'class' || k === 'className') continue
    props[k] = v
  }
  props.class = mergeClassList(
    origProps.class ?? origProps.className,
    'neo-doc-tok',
  )
  if (span.docKey) {
    props['data-neo-doc'] = span.docKey
  } else if (span.symbol) {
    props['data-neo-cat'] = span.symbol.category
    props['data-neo-sig'] = span.symbol.signature
    if (span.symbol.meta) {
      props['data-neo-meta'] = span.symbol.meta
    }
    if (span.symbol.docKey) {
      props['data-neo-ref'] = span.symbol.docKey
    }
  }
  return props
}

function cloneProps(origProps: Properties): Properties {
  const props: Properties = {}
  if (origProps.style !== undefined) {
    props.style = origProps.style
  }
  for (const [k, v] of Object.entries(origProps)) {
    if (k === 'style') continue
    props[k] = v
  }
  return props
}

function splitTextSegments(
  text: string,
  startCol: number,
  matches: NeoAnnotatedSpan[],
  templateProps?: Properties,
): ElementContent[] {
  const endCol = startCol + text.length
  const out: ElementContent[] = []
  let cursor = startCol

  for (const m of matches) {
    if (m.endCol <= startCol) continue
    if (m.startCol >= endCol) break

    const overlapStart = Math.max(cursor, m.startCol)
    const overlapEnd = Math.min(endCol, m.endCol)

    if (overlapStart > cursor) {
      const plainSlice = text.slice(cursor - startCol, overlapStart - startCol)
      if (templateProps) {
        out.push({
          type: 'element',
          tagName: 'span',
          properties: cloneProps(templateProps),
          children: [{ type: 'text', value: plainSlice }],
        })
      } else {
        out.push({ type: 'text', value: plainSlice })
      }
    }

    if (overlapEnd > overlapStart) {
      const hitSlice = text.slice(overlapStart - startCol, overlapEnd - startCol)
      out.push({
        type: 'element',
        tagName: 'span',
        properties: buildAnnotatedProps(templateProps ?? {}, m),
        children: [{ type: 'text', value: hitSlice }],
      })
      cursor = overlapEnd
    }
  }

  if (cursor < endCol) {
    const tailSlice = text.slice(cursor - startCol)
    if (templateProps) {
      out.push({
        type: 'element',
        tagName: 'span',
        properties: cloneProps(templateProps),
        children: [{ type: 'text', value: tailSlice }],
      })
    } else {
      out.push({ type: 'text', value: tailSlice })
    }
  }

  return out
}

function hasOverlap(
  startCol: number,
  endCol: number,
  matches: NeoAnnotatedSpan[],
): boolean {
  for (const m of matches) {
    if (m.endCol <= startCol) continue
    if (m.startCol >= endCol) return false
    return true
  }
  return false
}

function transformChildren(
  children: ElementContent[],
  startCol: number,
  matches: NeoAnnotatedSpan[],
): { children: ElementContent[]; endCol: number } {
  const out: ElementContent[] = []
  let col = startCol

  for (const child of children) {
    if (child.type === 'text') {
      const len = child.value.length
      if (len > 0 && hasOverlap(col, col + len, matches)) {
        out.push(...splitTextSegments(child.value, col, matches))
      } else {
        out.push(child)
      }
      col += len
      continue
    }

    if (child.type === 'element') {
      const childText = extractText(child)
      const len = childText.length
      if (len === 0 || !hasOverlap(col, col + len, matches)) {
        out.push(child)
        col += len
        continue
      }

      if (
        child.tagName === 'span' &&
        child.children.every((grand): grand is Text => grand.type === 'text')
      ) {
        out.push(...splitTextSegments(childText, col, matches, child.properties))
        col += len
        continue
      }

      const inner = transformChildren(child.children, col, matches)
      out.push({
        ...child,
        children: inner.children,
      })
      col = inner.endCol
      continue
    }

    out.push(child)
  }

  return { children: out, endCol: col }
}

function isLineSpan(node: ElementContent): node is Element {
  if (node.type !== 'element' || node.tagName !== 'span') return false
  const cls = node.properties.class ?? node.properties.className
  if (typeof cls === 'string') return cls.split(/\s+/).includes('line')
  if (Array.isArray(cls)) return cls.includes('line')
  return false
}

/**
 * Creates a Shiki transformer that annotates Neo tokens in `<pre><code>`
 * blocks using compiler semantic and syntax hover spans.
 */
export function createNeoDocHoverTransformer(): ShikiTransformer {
  return {
    name: 'neo:doc-hover',
    code(hast) {
      if (this.options.lang !== 'neo') return

      const lineNodes: Element[] = []
      for (const child of hast.children) {
        if (isLineSpan(child)) {
          lineNodes.push(child)
        }
      }
      if (lineNodes.length === 0) return

      const sourceText = lineNodes.map(extractText).join('\n')
      if (!sourceText.trim()) return

      const spans = annotateNeoHoversSync(sourceText, getNeoHoverPreamble())
      if (spans.length === 0) return

      const byLine = new Map<number, NeoAnnotatedSpan[]>()
      for (const span of spans) {
        if (!span.docKey && !span.symbol) continue
        let list = byLine.get(span.line)
        if (!list) {
          list = []
          byLine.set(span.line, list)
        }
        list.push(span)
      }

      for (let lineIdx = 0; lineIdx < lineNodes.length; lineIdx++) {
        const lineSpans = byLine.get(lineIdx)
        if (!lineSpans || lineSpans.length === 0) continue
        const lineNode = lineNodes[lineIdx]
        lineNode.children = transformChildren(
          lineNode.children,
          0,
          lineSpans,
        ).children
      }
    },
  }
}
