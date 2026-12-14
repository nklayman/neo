import { createHighlight } from './highlight.mts'
import { SIM_SHOWCASE_DEMOS } from './simDemos'

// Showcase sources, highlighted at build time. The Neo source is split into
// lines so the component can attach a live value to each one.
interface HighlightedDemo {
  neoLines: string[]
  rust: string
}

declare const data: Record<string, HighlightedDemo>
export { data }

export default {
  async load(): Promise<Record<string, HighlightedDemo>> {
    const highlight = await createHighlight()
    return Object.fromEntries(
      SIM_SHOWCASE_DEMOS.map((demo) => {
        const source = demo.neoLines.map((line) => line.code).join('\n')
        const neoLines = highlight(source, 'neo')
          .replace(/^<pre[^>]*><code[^>]*>|<\/code><\/pre>$/g, '')
          .split('\n')
        if (neoLines.length !== demo.neoLines.length) {
          throw new Error(`Showcase demo ${demo.id}: highlighted line count mismatch`)
        }
        return [demo.id, { neoLines, rust: highlight(demo.rustTestCode, 'rust') }]
      }),
    )
  },
}
