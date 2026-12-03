<script setup lang="ts">
import { ref } from 'vue'
import { data } from './heroCode.data.mts'

// The diagnostic below is real `neo check` output for the rejected variant.
const fixed = ref(false)
</script>

<template>
  <div class="hero-code" :class="{ 'is-fixed': fixed }">
    <div class="choice" role="group" aria-label="Choose the width of count">
      <button type="button" :aria-pressed="!fixed" @click="fixed = false">
        clog2(depth)
      </button>
      <button type="button" :aria-pressed="fixed" @click="fixed = true">
        clog2(depth + 1)
      </button>
    </div>

    <div class="source" tabindex="0" role="region" aria-label="Neo source code">
      <div class="source-inner">
        <div v-html="fixed ? data.accepted : data.rejected" />
        <span v-if="!fixed" class="underline" aria-hidden="true" />
      </div>
    </div>

    <!-- Both results share one grid cell so switching never moves the page -->
    <div class="results" aria-live="polite">
      <div class="result" :class="{ hidden: fixed }">
        <div class="diagnostic">
          <p class="diagnostic-title">error[possible_truncated_constant]</p>
          <p>Value `depth` may not fit in `clog2(depth)` bits.</p>
          <p>note: for example, when `depth = 32`</p>
        </div>
        <p class="explanation">
          At <code>depth = 32</code>, <code>count</code> is 5 bits and stops at
          31, so it can never represent a full FIFO.
        </p>
      </div>
      <div class="result" :class="{ hidden: !fixed }">
        <div class="diagnostic">
          <p class="diagnostic-title">No errors</p>
        </div>
        <p class="explanation">
          <code>count</code> can now hold every value from 0 to
          <code>depth</code>, for every valid <code>depth</code>.
        </p>
      </div>
    </div>
  </div>
</template>

<style scoped>
.hero-code {
  --state: var(--vp-c-danger-1);
  --state-soft: var(--vp-c-danger-soft);
  width: 100%;
  overflow: hidden;
  border: 1px solid var(--vp-c-divider);
  border-radius: 8px;
  background: var(--vp-code-block-bg);
  text-align: left;
}

.is-fixed {
  --state: var(--vp-c-green-1);
  --state-soft: var(--vp-c-green-soft);
}

.choice {
  display: flex;
  gap: 24px;
  padding: 0 20px;
  border-bottom: 1px solid var(--vp-c-divider);
}

.choice button {
  margin-bottom: -1px;
  padding: 10px 0;
  border-bottom: 2px solid transparent;
  font-family: var(--vp-font-family-mono);
  font-size: 13px;
  color: var(--vp-c-text-2);
}

.choice button:hover {
  color: var(--vp-c-text-1);
}

.choice button[aria-pressed='true'] {
  border-bottom-color: var(--state);
  color: var(--vp-c-text-1);
}

.choice button:focus-visible,
.source:focus-visible {
  outline: 2px solid var(--vp-c-brand-1);
  outline-offset: -2px;
}

.source {
  overflow-x: auto;
  padding: 18px 20px;
}

.source-inner {
  position: relative;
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

/* Sits under the `depth.toInt(...)` call: line 6, column 26, 25 characters */
.underline {
  position: absolute;
  top: calc(6 * 24px - 3px);
  left: 25ch;
  width: 25ch;
  border-bottom: 2px solid var(--state);
}

.results {
  display: grid;
  border-top: 1px solid var(--vp-c-divider);
}

.result {
  grid-area: 1 / 1;
  display: flex;
  flex-direction: column;
  min-width: 0;
}

.result.hidden {
  visibility: hidden;
}

/* Compiler output: monospace on the result color */
.diagnostic {
  padding: 14px 20px;
  background: var(--state-soft);
  font-family: var(--vp-font-family-mono);
  font-size: 13px;
  line-height: 1.6;
  overflow-wrap: anywhere;
  color: var(--vp-c-text-1);
}

.diagnostic-title {
  font-weight: 600;
  color: var(--state);
}

/* Our commentary: body text on the page color */
.explanation {
  flex-grow: 1;
  padding: 14px 20px 16px;
  border-top: 1px solid var(--vp-c-divider);
  background: var(--vp-c-bg);
  font-size: 15px;
  line-height: 1.6;
  color: var(--vp-c-text-1);
}

.explanation code {
  font-family: var(--vp-font-family-mono);
  font-size: 0.9em;
}
</style>
