import { createMarkdownRenderer, type SiteConfig } from 'vitepress'

// Hero examples, highlighted at build time with the same Shiki setup as the
// docs' own code blocks. Each source holds both the rejected and the fixed
// program: `[[...]]` is text the fix inserts, and `<<...>>` is the span the
// compiler reports in the rejected one. Errors come from `neo check`.
const examples = [
  {
    tab: 'Pipeline timing',
    source: `module Multiply(t: Timing) {
  input a(t): Int(32),
  input b(t): Int(32),
  input user(t): Bits(4),
  output result(t + 2): Int(32),
  output result_user(t + 2): Bits(4),
} {
  assign result = Reg(a * b, cycles: 2);
  assign result_user = <<Reg(user[[, cycles: 2]])>>;
}`,
    error: 'error[timing_mismatch]',
    message: ['Expected timing `t + 2`, but got `t + 1`.'],
    bug: "You added a pipeline stage to the multiplier, but not to the user ID. It passes tests that send one request at a time. Under back-to-back traffic, every user gets someone else's result.",
    fix: 'The user ID is now delayed by the same two cycles as the product, so each result stays with the user who asked for it.',
  },
  {
    tab: 'Symbolic verification',
    source: `module FullFlag(depth: Pos, t: Timing)
where depth: depth >= 2 {
  input count(t): Int(clog2(depth[[ + 1]])),
  output full(t): Bits(1),
} {
  assign full = count == <<depth.toInt(clog2(depth[[ + 1]]))>>;
}`,
    error: 'error[possible_truncated_constant]',
    message: [
      'Value `depth` may not fit in `clog2(depth)` bits.',
      'note: for example, when `depth = 32`',
    ],
    bug: 'At a depth of 32, the count is 5 bits wide and stops at 31, so it can never represent a full FIFO.',
    fix: 'The count can now hold every value from 0 to the full depth, for every valid depth.',
  },
  {
    tab: 'Register resets',
    source: `module Toggle(clk: Clock) {
  input press(Dynamic(clk)): Bits(1),
  output reg light(Dynamic(clk)): Bits(1) = 0,
} {
  <<reg armed(Dynamic(clk)): Bits(1)[[ = 0]];>>
  seq clk {
    if armed && press {
      light = !light;
    };
    armed = !press;
  }
}`,
    error: 'error[unreset_control_register]',
    message: [
      '`armed` controls the `if` condition on line 7, but has no reset value.',
    ],
    bug: 'Nothing resets the armed flag, so it can power up as 0 or 1, and the first press may or may not count.',
    fix: "The armed flag now becomes 0 whenever the clock's reset is active, so it starts in a known state.",
  },
]

interface HeroExample {
  tab: string
  html: string
  /** Length of the longest inserted text. */
  typed: number
  error: string
  message: string[]
  bug: string
  fix: string
}

declare const data: HeroExample[]
export { data }

interface Mark {
  error: boolean
  /** Position within an insertion, or -1. */
  index: number
}

function parse(marked: string) {
  let text = ''
  let index = -1
  let error = false
  let typed = 0
  const marks: Mark[] = []
  for (const part of marked.split(/(\[\[|\]\]|<<|>>)/)) {
    if (part === '[[') index = 0
    else if (part === ']]') index = -1
    else if (part === '<<') error = true
    else if (part === '>>') error = false
    else {
      for (const c of part) {
        text += c
        marks.push({ error, index })
        if (index >= 0) typed = Math.max(typed, ++index)
      }
    }
  }
  return { text, marks, typed }
}

/** Wraps each marked character of Shiki's output, skipping over its tags. */
function annotate(html: string, marks: Mark[]) {
  let pos = 0
  const out = html.replace(/<[^>]*>|&[^;]+;|[^]/g, (token) => {
    if (token.startsWith('<')) return token
    const mark = marks[pos++]
    if (!mark || (!mark.error && mark.index < 0)) return token
    const cls = [mark.error && 'err', mark.index >= 0 && 'ins'].filter(Boolean)
    const style = mark.index >= 0 ? ` style="--i:${mark.index}"` : ''
    return `<span class="${cls.join(' ')}"${style}>${token}</span>`
  })
  if (pos !== marks.length) {
    throw new Error(`Hero example: ${marks.length} characters, but HTML has ${pos}`)
  }
  return out
}

export default {
  async load(): Promise<HeroExample[]> {
    const config = (globalThis as any).VITEPRESS_CONFIG as SiteConfig
    const md = await createMarkdownRenderer(
      config.srcDir,
      config.markdown,
      config.site.base,
      config.logger,
    )
    return examples.map(({ source, ...rest }) => {
      const { text, marks, typed } = parse(source)
      const pre = md
        .render('```neo\n' + text + '\n```')
        .match(/<pre[^]*<\/pre>/)![0]
      return { ...rest, typed, html: annotate(pre, marks) }
    })
  },
}
