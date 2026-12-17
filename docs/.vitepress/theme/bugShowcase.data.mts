import { createHighlight } from './highlight.mts'
import { BUG_SHOWCASE_DEFS } from './bugShowcaseExamples'
import {
  mergeHighlightedLines,
  parseMarkedCode,
  type MarkedLine,
} from './markedCode'

export interface BugShowcaseItem {
  id: string
  playgroundId: string
  shortTitle: string
  title: string
  descriptionHtml: string
  fixDescriptionHtml: string
  guideLink: string
  guideLinkText: string
  lines: MarkedLine[]
  typed: number
  diagHtml: string
}

function escapeHtml(text: string): string {
  return text
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
}

function formatInlineCode(text: string): string {
  return escapeHtml(text).replace(/`([^`]+)`/g, '<code>$1</code>')
}

declare const data: BugShowcaseItem[]
export { data }

export default {
  async load(): Promise<BugShowcaseItem[]> {
    const highlight = await createHighlight()
    return BUG_SHOWCASE_DEFS.map(
      ({
        id,
        playgroundId,
        shortTitle,
        title,
        description,
        fixDescription,
        guideLink,
        guideLinkText,
        source,
        diag,
      }) => {
        const { bugText, fixText, marks, typed } = parseMarkedCode(source)
        const lines = mergeHighlightedLines(
          highlight(bugText, 'neo'),
          highlight(fixText, 'neo'),
          marks,
          fixText,
        )
        return {
          id,
          playgroundId,
          shortTitle,
          title,
          descriptionHtml: formatInlineCode(description),
          fixDescriptionHtml: formatInlineCode(fixDescription),
          guideLink,
          guideLinkText,
          lines,
          typed,
          diagHtml: highlight(diag, 'neo-diag'),
        }
      },
    )
  },
}
