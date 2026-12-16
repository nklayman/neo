import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { createHighlight } from './highlight.mts'
import { findRepoRoot } from './neoHoverBackend.mts'
import { SIM_SHOWCASE_DEMOS } from './simDemos'

// Showcase sources, highlighted at build time. The Neo source is split into
// lines so the component can attach a live value to each one.
interface HighlightedDemo {
  neoLines: string[]
  rust: string
}

declare const data: Record<string, HighlightedDemo>
export { data }

function loadAluPreamble(): string {
  const aluPath = resolve(
    findRepoRoot(),
    'examples',
    'advanced',
    'alu_pipeline',
    'alu_pipeline.neo',
  )
  const full = readFileSync(aluPath, 'utf8')
  const marker = 'pub module PipelinedAlu'
  const idx = full.indexOf(marker)
  if (idx === -1) {
    throw new Error(`Could not find marker \`${marker}\` in ${aluPath}`)
  }
  return full.slice(0, idx).trimEnd()
}

export default {
  async load(): Promise<Record<string, HighlightedDemo>> {
    const highlight = await createHighlight()
    const aluPreamble = loadAluPreamble()
    return Object.fromEntries(
      SIM_SHOWCASE_DEMOS.map((demo) => {
        const source = demo.neoLines.map((line) => line.code).join('\n')
        const preamble = demo.id === 'alu-pipeline' ? aluPreamble : undefined
        const neoLines = highlight(source, 'neo', preamble)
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
