<script setup lang="ts">
import { computed, ref } from 'vue'
import { withBase } from 'vitepress'
import { data } from './bugShowcase.data.mts'

const active = ref(0)
const tabs = ref<HTMLButtonElement[]>([])

const current = computed(() => data[active.value] ?? data[0])

function playgroundHref(code: string): string {
  return withBase(`/playground?code=${encodeURIComponent(code)}`)
}

function select(index: number): void {
  active.value = index
}

function onKey(e: KeyboardEvent): void {
  const n = data.length
  const map: Record<string, number> = {
    ArrowRight: (active.value + 1) % n,
    ArrowDown: (active.value + 1) % n,
    ArrowLeft: (active.value + n - 1) % n,
    ArrowUp: (active.value + n - 1) % n,
    Home: 0,
    End: n - 1,
  }
  const next = map[e.key]
  if (next === undefined) return
  e.preventDefault()
  select(next)
  tabs.value[next]?.focus()
}
</script>

<template>
  <div class="bug-workbench">
    <div class="bug-rail" role="tablist" aria-label="Compiler bug examples" @keydown="onKey">
      <button
        v-for="(item, i) in data"
        :id="`bug-tab-${item.id}`"
        :key="item.id"
        ref="tabs"
        type="button"
        role="tab"
        class="bug-tab"
        :aria-selected="i === active"
        :aria-controls="`bug-panel-${item.id}`"
        :tabindex="i === active ? 0 : -1"
        @click="select(i)"
      >
        <span class="bug-tab-title">{{ item.shortTitle }}</span>
        <span class="bug-tab-code">{{ item.subtitle }}</span>
      </button>
    </div>

    <div
      :id="`bug-panel-${current.id}`"
      class="bug-panel"
      role="tabpanel"
      :aria-labelledby="`bug-tab-${current.id}`"
    >
      <div class="bug-panel-head">
        <div class="bug-panel-copy">
          <h3 class="bug-panel-title">{{ current.title }}</h3>
          <p class="bug-panel-desc" v-html="current.descriptionHtml" />
        </div>
        <div class="bug-panel-actions">
          <a class="bug-action-link" :href="withBase(current.guideLink)">
            {{ current.guideLinkText }} →
          </a>
          <a class="bug-action-pg" :href="playgroundHref(current.code)">
            Open in Playground →
          </a>
        </div>
      </div>

      <div class="bug-evidence">
        <div class="bug-source" tabindex="0" role="region" aria-label="Neo source snippet">
          <div class="bug-shiki" v-html="current.codeHtml" />
        </div>
        <div class="bug-diag" role="region" aria-label="Compiler diagnostic">
          <div class="bug-shiki" v-html="current.diagHtml" />
        </div>
      </div>
    </div>
  </div>
</template>

<style scoped>
.bug-workbench {
  display: grid;
  grid-template-columns: minmax(0, 1fr);
  gap: 14px;
}

.bug-rail {
  display: flex;
  gap: 8px;
  overflow-x: auto;
  padding-bottom: 4px;
  scrollbar-width: thin;
}

.bug-tab {
  flex: none;
  display: flex;
  flex-direction: column;
  align-items: flex-start;
  gap: 2px;
  padding: 10px 14px;
  border: 1px solid var(--vp-c-divider);
  border-radius: 10px;
  background: var(--vp-c-bg-elv);
  text-align: left;
  cursor: pointer;
  transition: border-color 0.15s ease, background-color 0.15s ease, box-shadow 0.15s ease;
}

.bug-tab:hover {
  border-color: var(--vp-c-border);
  background: var(--vp-c-bg-soft);
}

.bug-tab[aria-selected='true'] {
  border-color: var(--vp-c-brand-1);
  background: var(--vp-c-brand-soft);
}

.bug-tab:focus-visible,
.bug-source:focus-visible {
  outline: 2px solid var(--vp-c-brand-1);
  outline-offset: 2px;
}

.bug-tab-title {
  font-size: 14px;
  font-weight: 600;
  line-height: 1.35;
  color: var(--vp-c-text-1);
}

.bug-tab[aria-selected='true'] .bug-tab-title {
  color: var(--vp-c-brand-1);
}

.bug-tab-code {
  display: none;
  font-family: var(--vp-font-family-mono);
  font-size: 11.5px;
  line-height: 1.35;
  color: var(--vp-c-text-2);
}

.bug-panel {
  min-width: 0;
  border: 1px solid var(--vp-c-divider);
  border-radius: 12px;
  overflow: hidden;
  background: var(--vp-c-bg-elv);
  box-shadow: var(--vp-shadow-1);
}

.bug-panel-head {
  display: flex;
  flex-direction: column;
  gap: 14px;
  padding: 20px;
  border-bottom: 1px solid var(--vp-c-divider);
}

.bug-panel-title {
  margin: 0;
  font-family: var(--neo-font-display, var(--vp-font-family-base));
  font-size: 19px;
  font-weight: 600;
  line-height: 1.3;
  letter-spacing: -0.015em;
  color: var(--vp-c-text-1);
}

.bug-panel-desc {
  margin: 8px 0 0;
  font-size: 14.5px;
  line-height: 1.6;
  color: var(--vp-c-text-2);
}

.bug-panel-desc :deep(code) {
  padding: 1px 5px;
  border-radius: 4px;
  background: var(--vp-code-bg);
  font-family: var(--vp-font-family-mono);
  font-size: 0.875em;
  color: var(--vp-code-color);
}

.bug-panel-actions {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 10px 18px;
}

.bug-action-link {
  font-size: 13.5px;
  font-weight: 500;
  color: var(--vp-c-brand-1);
  text-decoration: none;
}

.bug-action-link:hover {
  text-decoration: underline;
  text-underline-offset: 3px;
}

.bug-action-pg {
  display: inline-flex;
  align-items: center;
  padding: 5px 12px;
  border: 1px solid var(--vp-c-divider);
  border-radius: 999px;
  background: var(--vp-c-bg-soft);
  font-size: 13px;
  font-weight: 500;
  color: var(--vp-c-text-1);
  text-decoration: none;
  transition: border-color 0.15s ease, color 0.15s ease;
}

.bug-action-pg:hover {
  border-color: var(--vp-c-brand-1);
  color: var(--vp-c-brand-1);
}

.bug-evidence {
  min-width: 0;
  background: var(--vp-code-block-bg);
}

.bug-source {
  overflow-x: auto;
  padding: 16px 20px;
}

.bug-diag {
  padding: 14px 20px;
  border-top: 1px solid var(--vp-c-divider);
  border-left: 3px solid var(--vp-c-danger-1);
  background: var(--vp-c-danger-soft);
}

.bug-shiki :deep(pre) {
  margin: 0;
  background: transparent !important;
}

.bug-shiki :deep(code) {
  display: block;
  font-family: var(--vp-font-family-mono);
  font-size: 13px;
  line-height: 1.65;
}

.bug-diag .bug-shiki :deep(code) {
  white-space: pre-wrap;
  overflow-wrap: anywhere;
  line-height: 1.45;
}

.bug-shiki :deep(.shiki span) {
  color: var(--shiki-light);
}

.dark .bug-shiki :deep(.shiki span) {
  color: var(--shiki-dark);
}

@media (max-width: 639px) {
  .bug-panel-head {
    padding: 16px;
  }

  .bug-panel-title {
    font-size: 17.5px;
  }

  .bug-source {
    padding: 12px 14px;
  }

  .bug-diag {
    padding: 12px 14px;
  }

  .bug-shiki :deep(code) {
    font-size: 12.5px;
    line-height: 1.55;
  }

  .bug-diag .bug-shiki :deep(code) {
    font-size: 11.5px;
    line-height: 1.45;
  }
}

@media (min-width: 960px) {
  .bug-workbench {
    grid-template-columns: 290px minmax(0, 1fr);
    gap: 24px;
    align-items: start;
  }

  .bug-rail {
    flex-direction: column;
    overflow-x: visible;
    padding-bottom: 0;
    gap: 10px;
  }

  .bug-tab {
    width: 100%;
    padding: 14px 16px;
    border-left: 3px solid transparent;
  }

  .bug-tab[aria-selected='true'] {
    border-color: var(--vp-c-divider);
    border-left-color: var(--vp-c-brand-1);
    background: var(--vp-c-bg-elv);
    box-shadow: var(--vp-shadow-1);
  }

  .bug-tab-code {
    display: block;
    max-width: 100%;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .bug-panel-head {
    padding: 22px 24px;
  }

  .bug-source {
    padding: 18px 24px;
  }

  .bug-diag {
    padding: 16px 24px;
  }
}
</style>
