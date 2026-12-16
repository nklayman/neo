<script setup lang="ts">
import { onBeforeUnmount, ref } from 'vue'
import { data } from './heroCode.data.mts'

const CHAR_MS = 35

const active = ref(0)
const phase = ref<'bug' | 'typing' | 'fixed'>('bug')
const tabs = ref<HTMLButtonElement[]>([])
let timer: ReturnType<typeof setTimeout> | undefined

function reset() {
  clearTimeout(timer)
  phase.value = 'bug'
}

function select(i: number) {
  if (i === active.value) return
  reset()
  active.value = i
}

function onKey(e: KeyboardEvent) {
  const n = data.length
  const targets: Record<string, number> = {
    ArrowRight: (active.value + 1) % n,
    ArrowLeft: (active.value + n - 1) % n,
    Home: 0,
    End: n - 1,
  }
  const next = targets[e.key]
  if (next === undefined) return
  e.preventDefault()
  select(next)
  tabs.value[next]?.focus()
}

function toggle() {
  if (phase.value !== 'bug') return reset()
  if (matchMedia('(prefers-reduced-motion: reduce)').matches) {
    phase.value = 'fixed'
    return
  }
  phase.value = 'typing'
  timer = setTimeout(
    () => (phase.value = 'fixed'),
    data[active.value].typed * CHAR_MS + 150,
  )
}

onBeforeUnmount(() => clearTimeout(timer))
</script>

<template>
  <div class="hero-code" :class="`is-${phase}`" :style="{ '--char': `${CHAR_MS}ms` }">
    <div class="tabs" role="tablist" aria-label="What Neo checks" @keydown="onKey">
      <button
        v-for="(ex, i) in data"
        :id="`hero-tab-${i}`"
        :key="ex.tab"
        ref="tabs"
        type="button"
        role="tab"
        :aria-selected="i === active"
        :aria-controls="`hero-panel-${i}`"
        :tabindex="i === active ? 0 : -1"
        @click="select(i)"
      >
        {{ ex.tab }}
      </button>
    </div>

    <!-- Panels share one grid cell, so switching never moves the page -->
    <div class="stack">
      <div
        v-for="(ex, i) in data"
        :id="`hero-panel-${i}`"
        :key="ex.tab"
        class="panel"
        :class="{ hidden: i !== active }"
        role="tabpanel"
        :aria-labelledby="`hero-tab-${i}`"
      >
        <div class="source" tabindex="0" role="region" aria-label="Neo source code">
          <div class="source-inner" v-html="ex.html" />
        </div>

        <div class="diagnostic">
          <div class="stack">
            <div :class="{ hidden: phase === 'fixed' }">
              <p class="diagnostic-title">{{ ex.error }}</p>
              <p v-for="line in ex.message" :key="line" v-html="line" />
            </div>
            <div :class="{ hidden: phase !== 'fixed' }">
              <p class="diagnostic-title">No errors</p>
            </div>
          </div>
          <button type="button" class="fix" @click="toggle">
            {{ phase === 'bug' ? 'Fix it' : 'Undo' }}
          </button>
        </div>

        <div class="stack explanation">
          <p :class="{ hidden: phase === 'fixed' }" v-html="ex.bug" />
          <p :class="{ hidden: phase !== 'fixed' }" v-html="ex.fix" />
        </div>
      </div>
    </div>

    <p class="visually-hidden" role="status">
      {{ phase === 'fixed' ? 'No errors' : '' }}
    </p>
  </div>
</template>

<style scoped>
.hero-code {
  --state: var(--vp-c-danger-1);
  --state-soft: var(--vp-c-danger-soft);
  position: relative;
  width: 100%;
  overflow: hidden;
  border: 1px solid var(--vp-c-divider);
  border-radius: 12px;
  background: var(--vp-code-block-bg);
  box-shadow: var(--vp-shadow-3);
  text-align: left;
}

.is-fixed {
  --state: var(--vp-c-green-1);
  --state-soft: var(--vp-c-green-soft);
}

.tabs {
  display: flex;
  gap: 24px;
  padding: 0 20px;
  overflow-x: auto;
  border-bottom: 1px solid var(--vp-c-divider);
  background: var(--vp-c-bg-soft);
}

.tabs button {
  flex: none;
  padding: 10px 0;
  border-bottom: 2px solid transparent;
  font-size: 14px;
  font-weight: 500;
  color: var(--vp-c-text-2);
  cursor: pointer;
  transition: color 0.15s ease, border-color 0.15s ease;
}

.tabs button:hover {
  color: var(--vp-c-text-1);
}

.tabs button[aria-selected='true'] {
  border-bottom-color: var(--vp-c-brand-1);
  color: var(--vp-c-text-1);
}

.tabs button:focus-visible,
.source:focus-visible,
.fix:focus-visible {
  outline: 2px solid var(--vp-c-brand-1);
  outline-offset: -2px;
}

.stack {
  display: grid;
  grid-template-columns: minmax(0, 1fr);
}

.stack > * {
  grid-area: 1 / 1;
  min-width: 0;
}

.panel {
  display: flex;
  flex-direction: column;
}

.hidden {
  visibility: hidden;
}

.source {
  flex-grow: 1;
  overflow-x: auto;
  padding: 18px 20px;
}

.source-inner {
  width: max-content;
  font-family: var(--vp-font-family-mono);
  font-size: 13px;
  line-height: 24px;
}

.source-inner :deep(pre) {
  margin: 0;
  background: transparent !important;
}

.source-inner :deep(code) {
  font: inherit;
}

.source-inner :deep(.shiki span) {
  color: var(--shiki-light);
}

.dark .source-inner :deep(.shiki span) {
  color: var(--shiki-dark);
}

/* Span the compiler reports */
.source-inner :deep(.err) {
  border-bottom: 2px solid var(--vp-c-danger-1);
}

.is-fixed .source-inner :deep(.err) {
  border-bottom-color: transparent;
}

/* Text the fix removes, hidden once the fix starts */
.is-typing .source-inner :deep(.del),
.is-fixed .source-inner :deep(.del) {
  display: none;
}

/* Text the fix inserts, revealed one character at a time */
.is-bug .source-inner :deep(.ins) {
  display: none;
}

.is-typing .source-inner :deep(.ins) {
  animation: hero-type 1ms step-end calc(var(--i) * var(--char)) backwards;
}

.is-fixed .source-inner :deep(.ins) {
  background: var(--vp-c-green-soft);
}

@keyframes hero-type {
  from {
    font-size: 0;
  }
}

/* Compiler output: monospace on the result color */
.diagnostic {
  display: flex;
  align-items: flex-start;
  justify-content: space-between;
  gap: 16px;
  padding: 14px 20px;
  border-top: 1px solid var(--vp-c-divider);
  border-left: 3px solid var(--state);
  background: var(--state-soft);
  font-family: var(--vp-font-family-mono);
  font-size: 13px;
  line-height: 1.6;
  overflow-wrap: anywhere;
  color: var(--vp-c-text-1);
}

.diagnostic .stack {
  flex: 1;
  min-width: 0;
}

.diagnostic-title {
  font-weight: 600;
  color: var(--state);
}

.diagnostic-title::before {
  content: '';
  display: inline-block;
  width: 7px;
  height: 7px;
  margin-right: 8px;
  border-radius: 50%;
  background: var(--state);
  vertical-align: 1px;
}

.diagnostic :deep(.diag-note) {
  font-weight: 600;
  color: var(--vp-c-text-2);
}

.diagnostic :deep(code) {
  padding: 1px 5px;
  border-radius: 4px;
  background: var(--vp-c-default-soft);
  font-family: inherit;
  font-size: 0.95em;
  color: var(--vp-c-text-1);
}

.fix {
  flex: none;
  min-width: 72px;
  padding: 4px 12px;
  border: 1px solid var(--state);
  border-radius: 6px;
  background: var(--vp-c-bg);
  font-family: var(--vp-font-family-base);
  font-size: 14px;
  font-weight: 500;
  color: var(--vp-c-text-1);
  cursor: pointer;
  transition: color 0.15s ease, border-color 0.15s ease, background-color 0.15s ease;
}

.fix:hover {
  color: var(--state);
  background: var(--vp-c-bg-soft);
}

/* Our commentary: body text on the page color */
.explanation {
  padding: 14px 20px 16px;
  border-top: 1px solid var(--vp-c-divider);
  background: var(--vp-c-bg);
  font-size: 15px;
  line-height: 1.6;
  color: var(--vp-c-text-1);
}

.explanation :deep(code) {
  padding: 2px 5px;
  border-radius: 4px;
  background: var(--vp-code-bg);
  font-family: var(--vp-font-family-mono);
  font-size: 0.875em;
  color: var(--vp-code-color);
}

@media (max-width: 520px) {
  .tabs {
    gap: 16px;
    padding: 0 14px;
  }

  .source {
    padding: 14px 16px;
  }

  .source-inner {
    font-size: 12px;
    line-height: 21px;
  }

  .diagnostic {
    flex-direction: column;
    align-items: stretch;
    gap: 12px;
    padding: 12px 16px;
    font-size: 12px;
  }

  .fix {
    align-self: flex-start;
    padding: 6px 14px;
    font-size: 13px;
  }

  .explanation {
    padding: 12px 16px 14px;
    font-size: 14px;
  }
}
</style>
