import { createMarkdownRenderer, type SiteConfig } from 'vitepress'
import { withNeoHoverPreamble } from './neoHoverTransformer.mts'

/**
 * Returns a highlighter using the same Shiki setup as the docs' own code
 * blocks. Only usable at build time, from a `*.data.mts` loader.
 */
export async function createHighlight() {
  const config = (globalThis as any).VITEPRESS_CONFIG as SiteConfig
  const md = await createMarkdownRenderer(
    config.srcDir,
    config.markdown,
    config.site.base,
    config.logger,
  )
  return (src: string, lang: string, preamble?: string) =>
    withNeoHoverPreamble(
      preamble,
      () => md.render('```' + lang + '\n' + src + '\n```').match(/<pre[^]*<\/pre>/)![0],
    )
}
