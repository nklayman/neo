<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, shallowRef, watch } from 'vue'
import { useRoute, withBase } from 'vitepress'
import {
  data as catalog,
  type NeoDocLink,
  type NeoHoverEntry,
} from './neoDocCatalog.data.mts'

interface ResolvedHoverEntry {
  category: string
  signature: string
  meta?: string
  excerpt?: string
  links: NeoDocLink[]
}

const route = useRoute()

const visible = ref(false)
const pinned = ref(false)
const entry = shallowRef<ResolvedHoverEntry | null>(null)
const anchorEl = shallowRef<HTMLElement | null>(null)
const cardRef = ref<HTMLElement | null>(null)
const placement = ref<'above' | 'below'>('above')
const posStyle = ref<{ top: string; left: string }>({
  top: '-9999px',
  left: '-9999px',
})

let openTimer: ReturnType<typeof setTimeout> | undefined
let closeTimer: ReturnType<typeof setTimeout> | undefined
let pendingTarget: HTMLElement | null = null

function escapeHtml(text: string): string {
  return text
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&#39;')
}

function formatExcerptHtml(text: string): string {
  return escapeHtml(text).replace(/`([^`]+)`/g, '<code>$1</code>')
}

const excerptHtml = computed(() =>
  entry.value?.excerpt ? formatExcerptHtml(entry.value.excerpt) : '',
)

function clearTimers(): void {
  clearTimeout(openTimer)
  clearTimeout(closeTimer)
  openTimer = undefined
  closeTimer = undefined
}

function setActiveAnchor(el: HTMLElement | null): void {
  if (anchorEl.value && anchorEl.value !== el) {
    anchorEl.value.classList.remove('is-neo-doc-active')
  }
  anchorEl.value = el
  if (el) {
    el.classList.add('is-neo-doc-active')
  }
}

function hideImmediate(): void {
  clearTimers()
  pendingTarget = null
  setActiveAnchor(null)
  visible.value = false
  pinned.value = false
  entry.value = null
}

function positionCard(): void {
  if (!visible.value || !anchorEl.value || !cardRef.value) return
  if (!document.contains(anchorEl.value)) {
    hideImmediate()
    return
  }

  const anchorRect = anchorEl.value.getBoundingClientRect()
  if (anchorRect.width === 0 && anchorRect.height === 0) {
    hideImmediate()
    return
  }

  const cardRect = cardRef.value.getBoundingClientRect()
  const vw = window.innerWidth
  const vh = window.innerHeight
  const margin = 12
  const gap = 8
  const minTop = 68

  const aboveTop = anchorRect.top - cardRect.height - gap
  const belowTop = anchorRect.bottom + gap

  let nextPlacement: 'above' | 'below' = 'above'
  let top = aboveTop

  if (aboveTop < minTop) {
    const fitsBelow = belowTop + cardRect.height <= vh - margin
    const moreSpaceBelow = vh - margin - anchorRect.bottom >= anchorRect.top - minTop
    if (fitsBelow || moreSpaceBelow) {
      nextPlacement = 'below'
      top = Math.min(belowTop, Math.max(margin, vh - cardRect.height - margin))
    }
  }

  top = Math.max(margin, Math.min(top, vh - cardRect.height - margin))
  const maxLeft = Math.max(margin, vw - cardRect.width - margin)
  const left = Math.max(margin, Math.min(anchorRect.left, maxLeft))

  placement.value = nextPlacement
  posStyle.value = {
    top: `${Math.round(top)}px`,
    left: `${Math.round(left)}px`,
  }
}

function resolveTokenHover(el: HTMLElement): ResolvedHoverEntry | null {
  const key = el.dataset.neoDoc
  if (key && Object.prototype.hasOwnProperty.call(catalog, key)) {
    return catalog[key] as NeoHoverEntry
  }
  const sig = el.dataset.neoSig
  if (!sig) return null

  const refKey = el.dataset.neoRef
  const refEntry =
    refKey && Object.prototype.hasOwnProperty.call(catalog, refKey)
      ? (catalog[refKey] as NeoHoverEntry)
      : undefined
  const meta = el.dataset.neoMeta || undefined

  return {
    category: el.dataset.neoCat || 'Symbol',
    signature: sig,
    meta,
    excerpt: !meta ? refEntry?.excerpt : undefined,
    links: refEntry?.links ?? [],
  }
}

function showFor(el: HTMLElement, isPinned: boolean): void {
  const resolved = resolveTokenHover(el)
  if (!resolved) return

  clearTimeout(closeTimer)
  setActiveAnchor(el)
  entry.value = resolved
  pinned.value = isPinned
  visible.value = true
  void nextTick(positionCard)
}

function scheduleClose(): void {
  if (pinned.value) return
  clearTimeout(closeTimer)
  closeTimer = setTimeout(() => {
    hideImmediate()
  }, 220)
}

function findDocToken(target: EventTarget | null): HTMLElement | null {
  if (!(target instanceof Element)) return null
  const tok = target.closest<HTMLElement>('.neo-doc-tok')
  if (!tok) return null
  if (tok.closest('.monaco-editor')) return null
  if (!tok.dataset.neoDoc && !tok.dataset.neoSig) return null
  return tok
}

function onMouseOver(e: MouseEvent): void {
  const tok = findDocToken(e.target)
  if (!tok) return

  if (tok === anchorEl.value) {
    clearTimeout(closeTimer)
    clearTimeout(openTimer)
    pendingTarget = null
    return
  }

  if (pinned.value) return

  clearTimeout(closeTimer)
  clearTimeout(openTimer)
  pendingTarget = tok
  const delay = visible.value ? 60 : 180
  openTimer = setTimeout(() => {
    if (pendingTarget === tok) {
      pendingTarget = null
      showFor(tok, false)
    }
  }, delay)
}

function onMouseOut(e: MouseEvent): void {
  const fromTok = findDocToken(e.target)
  if (!fromTok) return

  const toEl = e.relatedTarget instanceof Node ? e.relatedTarget : null

  if (pendingTarget === fromTok && (!toEl || !pendingTarget.contains(toEl))) {
    clearTimeout(openTimer)
    pendingTarget = null
  }

  if (fromTok === anchorEl.value) {
    if (toEl && (fromTok.contains(toEl) || cardRef.value?.contains(toEl))) {
      return
    }
    scheduleClose()
  }
}

function onClick(e: MouseEvent): void {
  if (e.target instanceof Node && cardRef.value?.contains(e.target)) {
    return
  }

  const tok = findDocToken(e.target)
  if (tok) {
    clearTimers()
    pendingTarget = null
    if (visible.value && anchorEl.value === tok) {
      if (pinned.value) {
        hideImmediate()
      } else {
        pinned.value = true
      }
      return
    }
    showFor(tok, true)
    return
  }

  if (visible.value) {
    hideImmediate()
  }
}

function onKeyDown(e: KeyboardEvent): void {
  if (e.key === 'Escape' && visible.value) {
    hideImmediate()
  }
}

function onScroll(e: Event): void {
  if (!visible.value) return
  if (e.target instanceof Node && cardRef.value?.contains(e.target)) return
  hideImmediate()
}

function onResize(): void {
  if (visible.value) {
    hideImmediate()
  }
}

function onCardEnter(): void {
  clearTimeout(closeTimer)
}

function onCardLeave(e: MouseEvent): void {
  const toEl = e.relatedTarget instanceof Node ? e.relatedTarget : null
  if (toEl && anchorEl.value?.contains(toEl)) return
  scheduleClose()
}

watch(
  () => route.fullPath,
  () => {
    hideImmediate()
  },
)

onMounted(() => {
  document.addEventListener('mouseover', onMouseOver)
  document.addEventListener('mouseout', onMouseOut)
  document.addEventListener('click', onClick)
  document.addEventListener('keydown', onKeyDown)
  window.addEventListener('scroll', onScroll, true)
  window.addEventListener('resize', onResize)
})

onBeforeUnmount(() => {
  hideImmediate()
  document.removeEventListener('mouseover', onMouseOver)
  document.removeEventListener('mouseout', onMouseOut)
  document.removeEventListener('click', onClick)
  document.removeEventListener('keydown', onKeyDown)
  window.removeEventListener('scroll', onScroll, true)
  window.removeEventListener('resize', onResize)
})
</script>

<template>
  <div
    v-if="visible && entry"
    ref="cardRef"
    class="neo-doc-popover"
    :class="[`is-${placement}`, { 'is-pinned': pinned }]"
    :style="posStyle"
    role="dialog"
    :aria-label="`${entry.category}: ${entry.signature}`"
    @mouseenter="onCardEnter"
    @mouseleave="onCardLeave"
  >
    <div class="neo-doc-head">
      <code class="neo-doc-sig">{{ entry.signature }}</code>
      <div class="neo-doc-head-right">
        <span class="neo-doc-badge">{{ entry.category }}</span>
        <button
          v-if="pinned"
          type="button"
          class="neo-doc-close"
          aria-label="Close documentation popover"
          @click="hideImmediate"
        >
          ×
        </button>
      </div>
    </div>

    <div v-if="entry.meta" class="neo-doc-meta">
      {{ entry.meta }}
    </div>

    <p v-if="excerptHtml" class="neo-doc-excerpt" v-html="excerptHtml" />

    <div v-if="entry.links.length" class="neo-doc-links">
      <a
        v-for="link in entry.links"
        :key="link.href"
        class="neo-doc-link"
        :href="withBase(link.href)"
        @click="hideImmediate"
      >
        <span v-if="link.kind" class="neo-doc-link-kind">{{ link.kind }}:</span>
        <span>{{ link.label }}</span>
        <span aria-hidden="true">→</span>
      </a>
    </div>
  </div>
</template>

<style scoped>
.neo-doc-popover {
  position: fixed;
  z-index: 90;
  width: max-content;
  max-width: min(390px, calc(100vw - 24px));
  border: 1px solid var(--vp-c-divider);
  border-radius: 10px;
  background: var(--vp-c-bg-elv);
  box-shadow: var(--vp-shadow-3);
  color: var(--vp-c-text-1);
  font-family: var(--vp-font-family-base);
  font-size: 13px;
  line-height: 1.5;
  overflow: hidden;
  text-align: left;
}

.neo-doc-head {
  display: flex;
  align-items: flex-start;
  justify-content: space-between;
  gap: 10px;
  padding: 9px 12px;
  border-bottom: 1px solid var(--vp-c-divider);
  background: var(--vp-c-bg-soft);
}

.neo-doc-sig {
  min-width: 0;
  font-family: var(--vp-font-family-mono);
  font-size: 12px;
  font-weight: 600;
  line-height: 1.45;
  color: var(--vp-c-text-1);
  overflow-wrap: anywhere;
}

.neo-doc-head-right {
  flex: none;
  display: inline-flex;
  align-items: center;
  gap: 6px;
}

.neo-doc-badge {
  display: inline-flex;
  align-items: center;
  padding: 1px 7px;
  border: 1px solid var(--vp-c-divider);
  border-radius: 999px;
  background: var(--vp-c-bg);
  font-size: 10.5px;
  font-weight: 600;
  letter-spacing: 0.01em;
  line-height: 1.5;
  color: var(--vp-c-text-2);
  white-space: nowrap;
}

.neo-doc-close {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 20px;
  height: 20px;
  padding: 0;
  border: 1px solid transparent;
  border-radius: 5px;
  background: transparent;
  font-size: 15px;
  line-height: 1;
  color: var(--vp-c-text-2);
  cursor: pointer;
}

.neo-doc-close:hover {
  border-color: var(--vp-c-divider);
  background: var(--vp-c-bg);
  color: var(--vp-c-text-1);
}

.neo-doc-close:focus-visible,
.neo-doc-link:focus-visible {
  outline: 2px solid var(--vp-c-brand-1);
  outline-offset: 1px;
}

.neo-doc-meta {
  padding: 6px 12px;
  background: var(--vp-c-bg);
  font-family: var(--vp-font-family-mono);
  font-size: 11.5px;
  line-height: 1.45;
  color: var(--vp-c-text-2);
  overflow-wrap: anywhere;
}

.neo-doc-meta + .neo-doc-excerpt {
  border-top: 1px solid var(--vp-c-divider);
}

.neo-doc-excerpt {
  margin: 0;
  padding: 9px 12px;
  font-size: 12.5px;
  line-height: 1.55;
  color: var(--vp-c-text-1);
}

.neo-doc-excerpt :deep(code) {
  padding: 1px 4px;
  border-radius: 4px;
  background: var(--vp-code-bg);
  font-family: var(--vp-font-family-mono);
  font-size: 0.9em;
  color: var(--vp-code-color);
}

.neo-doc-links {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 6px 14px;
  padding: 8px 12px;
  border-top: 1px solid var(--vp-c-divider);
  background: var(--vp-c-bg-soft);
}

.neo-doc-link {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  font-size: 12px;
  font-weight: 500;
  color: var(--vp-c-brand-1);
  text-decoration: none;
}

.neo-doc-link:hover {
  text-decoration: underline;
  text-underline-offset: 3px;
}

.neo-doc-link-kind {
  font-weight: 600;
  color: var(--vp-c-text-2);
}
</style>
