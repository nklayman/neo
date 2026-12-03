import { createMarkdownRenderer, type SiteConfig } from 'vitepress'

// Highlights the hero example at build time, with the same Shiki setup as the
// docs' own code blocks.
const source = (width: string) => `module FullFlag(depth: Pos, t: Timing)
where depth: depth >= 2 {
  input count(t): Int(${width}),
  output full(t): Bits(1),
} {
  assign full = count == depth.toInt(${width});
}`

interface HeroCode {
  rejected: string
  accepted: string
}

declare const data: HeroCode
export { data }

export default {
  async load(): Promise<HeroCode> {
    const config = (globalThis as any).VITEPRESS_CONFIG as SiteConfig
    const md = await createMarkdownRenderer(
      config.srcDir,
      config.markdown,
      config.site.base,
      config.logger,
    )
    const render = (width: string) =>
      md.render('```neo\n' + source(width) + '\n```').match(
        /<pre[\s\S]*<\/pre>/,
      )![0]
    return { rejected: render('clog2(depth)'), accepted: render('clog2(depth + 1)') }
  },
}
