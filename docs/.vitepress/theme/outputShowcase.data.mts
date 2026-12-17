import { createHighlight } from './highlight.mts'
import { PLAYGROUND_EXAMPLES } from '../playground/examples'

export interface OutputTabItem {
  id: 'sv' | 'firrtl'
  label: string
  playgroundFormat: 'sv' | 'firrtl'
  noteHtml: string
  rawCode: string
  html: string
}

export interface OutputShowcaseData {
  sourceFilename: string
  sourceHtml: string
  tabs: OutputTabItem[]
}

const skidBufExample = PLAYGROUND_EXAMPLES.find((ex) => ex.id === 'skid-buf')
if (!skidBufExample) {
  throw new Error('Missing skid-buf entry in PLAYGROUND_EXAMPLES')
}

const sourceCode = skidBufExample.code.trimEnd()

const rawOutputs: Array<{
  id: OutputTabItem['id']
  label: string
  lang: string
  playgroundFormat: OutputTabItem['playgroundFormat']
  note: string
  rawCode: string
}> = [
  {
    id: 'sv',
    label: 'SystemVerilog',
    lang: 'system-verilog',
    playgroundFormat: 'sv',
    note: 'Clean ports, readable `always_comb`, and separate `always_ff` blocks so `data` pays zero reset fanout.',
    rawCode: skidBufExample.precompiled.sv.trimEnd(),
  },
  {
    id: 'firrtl',
    label: 'FIRRTL 3.3.0',
    lang: 'text',
    playgroundFormat: 'firrtl',
    note: 'Standard FIRRTL 3.3.0 ready for CIRCT (firtool) and downstream ASIC or FPGA synthesis flows.',
    rawCode: skidBufExample.precompiled.firrtl.trimEnd(),
  },
]

function escapeHtml(text: string): string {
  return text
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
}

function formatInlineCode(text: string): string {
  return escapeHtml(text).replace(/`([^`]+)`/g, '<code>$1</code>')
}

declare const data: OutputShowcaseData
export { data }

export default {
  async load(): Promise<OutputShowcaseData> {
    const highlight = await createHighlight()
    return {
      sourceFilename: 'skid_buf.neo',
      sourceHtml: highlight(sourceCode, 'neo'),
      tabs: rawOutputs.map(({ lang, note, ...rest }) => ({
        ...rest,
        noteHtml: formatInlineCode(note),
        html: highlight(rest.rawCode, lang),
      })),
    }
  },
}
