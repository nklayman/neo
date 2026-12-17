<script setup lang="ts">
import { computed, onBeforeUnmount, ref } from 'vue'
import { withBase } from 'vitepress'
import { data } from './outputShowcase.data.mts'

const active = ref(0)
const copied = ref(false)
const tabs = ref<HTMLButtonElement[]>([])
let copyTimer: ReturnType<typeof setTimeout> | undefined

const current = computed(() => data.tabs[active.value] ?? data.tabs[0])

const playgroundHref = computed(() =>
  withBase(
    `/playground.html?example=skid-buf&format=${current.value.playgroundFormat}`,
  ),
)

function select(index: number): void {
  active.value = index
}

function onKey(e: KeyboardEvent): void {
  const n = data.tabs.length
  const map: Record<string, number> = {
    ArrowRight: (active.value + 1) % n,
    ArrowLeft: (active.value + n - 1) % n,
    Home: 0,
    End: n - 1,
  }
  const next = map[e.key]
  if (next === undefined) return
  e.preventDefault()
  select(next)
  tabs.value[next]?.focus()
}

async function copyCurrent(): Promise<void> {
  try {
    await navigator.clipboard.writeText(current.value.rawCode)
    copied.value = true
    clearTimeout(copyTimer)
    copyTimer = setTimeout(() => {
      copied.value = false
    }, 1500)
  } catch {
    // Clipboard unavailable
  }
}

onBeforeUnmount(() => clearTimeout(copyTimer))
</script>

<template>
  <div class="out-showcase">
    <div class="out-pane out-pane-src">
      <div class="out-head">
        <span class="out-file">{{ data.sourceFilename }}</span>
        <a class="out-pg-link" :href="playgroundHref">Open in Playground →</a>
      </div>
      <div class="out-scroll" tabindex="0" role="region" aria-label="Neo SkidBuf source">
        <div class="out-shiki" v-html="data.sourceHtml" />
      </div>
      <p class="out-foot">
        Synchronous reset on <code>full</code>, unreset datapath <code>data</code>, and typed
        ready/valid (<code>Decoupled</code>) ports.
      </p>
    </div>

    <div class="out-pane out-pane-dst">
      <div class="out-head out-head-tabs">
        <div class="out-tabs" role="tablist" aria-label="Generated backend outputs" @keydown="onKey">
          <button
            v-for="(tab, i) in data.tabs"
            :id="`out-tab-${tab.id}`"
            :key="tab.id"
            ref="tabs"
            type="button"
            role="tab"
            class="out-tab"
            :aria-selected="i === active"
            :aria-controls="`out-panel-${tab.id}`"
            :tabindex="i === active ? 0 : -1"
            @click="select(i)"
          >
            {{ tab.label }}
          </button>
        </div>
        <button type="button" class="out-copy" @click="copyCurrent">
          {{ copied ? 'Copied' : 'Copy' }}
        </button>
      </div>

      <div
        :id="`out-panel-${current.id}`"
        class="out-scroll out-scroll-dst"
        role="tabpanel"
        :aria-labelledby="`out-tab-${current.id}`"
        tabindex="0"
      >
        <div class="out-shiki" v-html="current.html" />
      </div>

      <p class="out-foot" v-html="current.noteHtml" />
    </div>
  </div>
</template>

<style scoped>
.out-showcase {
  display: grid;
  grid-template-columns: minmax(0, 1fr);
  border: 1px solid var(--vp-c-divider);
  border-radius: 12px;
  overflow: hidden;
  background: var(--vp-c-bg-elv);
  box-shadow: var(--vp-shadow-1);
}

.out-pane {
  display: flex;
  flex-direction: column;
  min-width: 0;
}

.out-pane-src {
  border-bottom: 1px solid var(--vp-c-divider);
}

.out-head {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 8px 16px;
  padding: 10px 18px;
  border-bottom: 1px solid var(--vp-c-divider);
  background: var(--vp-c-bg-soft);
  min-height: 44px;
}

.out-head-tabs {
  padding-block: 0;
  gap: 6px 14px;
}

.out-file {
  font-family: var(--vp-font-family-mono);
  font-size: 13px;
  font-weight: 600;
  color: var(--vp-c-text-1);
}

.out-pg-link {
  font-size: 13px;
  font-weight: 500;
  color: var(--vp-c-brand-1);
  text-decoration: none;
}

.out-pg-link:hover {
  text-decoration: underline;
  text-underline-offset: 3px;
}

.out-tabs {
  display: flex;
  gap: 18px;
  max-width: 100%;
  overflow-x: auto;
  scrollbar-width: thin;
}

.out-tab {
  flex: none;
  padding: 11px 0;
  border-bottom: 2px solid transparent;
  font-size: 13.5px;
  font-weight: 500;
  color: var(--vp-c-text-2);
  cursor: pointer;
  transition: color 0.15s ease, border-color 0.15s ease;
}

.out-tab:hover {
  color: var(--vp-c-text-1);
}

.out-tab[aria-selected='true'] {
  border-bottom-color: var(--vp-c-brand-1);
  color: var(--vp-c-text-1);
}

.out-copy {
  flex: none;
  margin: 6px 0;
  padding: 3px 10px;
  border: 1px solid var(--vp-c-border);
  border-radius: 6px;
  background: var(--vp-c-bg);
  font-size: 12.5px;
  font-weight: 500;
  color: var(--vp-c-text-1);
  cursor: pointer;
  transition: border-color 0.15s ease, color 0.15s ease;
}

.out-copy:hover {
  border-color: var(--vp-c-brand-1);
  color: var(--vp-c-brand-1);
}

.out-tab:focus-visible,
.out-copy:focus-visible,
.out-scroll:focus-visible {
  outline: 2px solid var(--vp-c-brand-1);
  outline-offset: -2px;
}

.out-scroll {
  flex: 1;
  overflow: auto;
  padding: 16px 18px;
  background: var(--vp-code-block-bg);
  max-height: 490px;
}

.out-shiki :deep(pre) {
  margin: 0;
  background: transparent !important;
}

.out-shiki :deep(code) {
  display: block;
  width: max-content;
  min-width: 100%;
  font-family: var(--vp-font-family-mono);
  font-size: 12px;
  line-height: 1.62;
}

.out-shiki :deep(.shiki span) {
  color: var(--shiki-light);
}

.dark .out-shiki :deep(.shiki span) {
  color: var(--shiki-dark);
}

.out-foot {
  margin: 0;
  padding: 11px 18px;
  border-top: 1px solid var(--vp-c-divider);
  background: var(--vp-c-bg);
  font-size: 13.5px;
  line-height: 1.5;
  color: var(--vp-c-text-2);
}

.out-foot code {
  padding: 1px 5px;
  border-radius: 4px;
  background: var(--vp-code-bg);
  font-family: var(--vp-font-family-mono);
  font-size: 0.875em;
  color: var(--vp-code-color);
}

@media (max-width: 639px) {
  .out-head {
    padding: 8px 14px;
  }

  .out-head-tabs {
    padding-block: 0;
  }

  .out-tabs {
    gap: 14px;
  }

  .out-scroll {
    padding: 12px 14px;
    max-height: 360px;
  }

  .out-shiki :deep(code) {
    font-size: 12px;
    line-height: 1.55;
  }

  .out-foot {
    padding: 10px 14px;
    font-size: 13px;
  }
}

@media (min-width: 960px) {
  .out-showcase {
    grid-template-columns: minmax(0, 5fr) minmax(0, 8fr);
    grid-template-rows: auto 1fr auto;
  }

  .out-pane {
    display: grid;
    grid-template-rows: subgrid;
    grid-row: span 3;
  }

  .out-pane-src {
    border-right: 1px solid var(--vp-c-divider);
    border-bottom: 0;
  }
}
</style>
