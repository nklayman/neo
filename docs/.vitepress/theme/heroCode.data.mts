import { createMarkdownRenderer, type SiteConfig } from 'vitepress'

// Highlights the hero example at build time, with the same Shiki setup as the
// docs' own code blocks.
const source = (user: string) => `module Multiply(t: Timing) {
  input a(t): Int(32),
  input b(t): Int(32),
  input user(t): Bits(4),
  output result(t + 2): Int(32),
  output result_user(t + 2): Bits(4),
} {
  assign result = Reg(a * b, cycles: 2);
  assign result_user = ${user};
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
    const render = (user: string) =>
      md.render('```neo\n' + source(user) + '\n```').match(
        /<pre[\s\S]*<\/pre>/,
      )![0]
    return {
      rejected: render('Reg(user)'),
      accepted: render('Reg(user, cycles: 2)'),
    }
  },
}
