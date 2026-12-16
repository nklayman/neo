<script setup lang="ts">
import { ref } from 'vue'
import { withBase } from 'vitepress'

type BenchmarkMetric = 'throughput' | 'build'

interface BenchmarkRow {
  design: string
  detail: string
  featured?: boolean
  verilatorMcyc: number
  verilatorRate: string
  neoMcyc: number
  neoRate: string
  speedup: string
  verilatorBuildSec: number
  neoBuildSec: number
  buildSpeedup: string
}

const allRows: BenchmarkRow[] = [
  {
    design: 'Out-of-order CPU (8 ROB slots)',
    detail: 'Clang 22',
    featured: true,
    verilatorMcyc: 3.595,
    verilatorRate: '3.60 Mcyc/s',
    neoMcyc: 51.393,
    neoRate: '51.4 Mcyc/s',
    speedup: '14.3×',
    verilatorBuildSec: 5.00,
    neoBuildSec: 0.85,
    buildSpeedup: '5.9×',
  },
  {
    design: 'Out-of-order CPU (16 ROB slots)',
    detail: 'Clang 22',
    verilatorMcyc: 2.039,
    verilatorRate: '2.04 Mcyc/s',
    neoMcyc: 49.808,
    neoRate: '49.8 Mcyc/s',
    speedup: '24.4×',
    verilatorBuildSec: 7.46,
    neoBuildSec: 0.87,
    buildSpeedup: '8.6×',
  },
  {
    design: 'Out-of-order CPU (32 ROB slots)',
    detail: 'Clang 22',
    featured: true,
    verilatorMcyc: 1.012,
    verilatorRate: '1.01 Mcyc/s',
    neoMcyc: 48.265,
    neoRate: '48.3 Mcyc/s',
    speedup: '47.7×',
    verilatorBuildSec: 10.01,
    neoBuildSec: 0.86,
    buildSpeedup: '11.6×',
  },
  {
    design: '8-stage fused pipeline',
    detail: 'Vectorized batch',
    featured: true,
    verilatorMcyc: 33.5,
    verilatorRate: '33.5 Mcyc/s',
    neoMcyc: 2019.2,
    neoRate: '2019.2 Mcyc/s',
    speedup: '60.3×',
    verilatorBuildSec: 4.58,
    neoBuildSec: 0.08,
    buildSpeedup: '56×',
  },
  {
    design: '8-stage gated pipeline',
    detail: '10% bursty activity',
    verilatorMcyc: 34.0,
    verilatorRate: '34.0 Mcyc/s',
    neoMcyc: 1702.2,
    neoRate: '1702.2 Mcyc/s',
    speedup: '50.0×',
    verilatorBuildSec: 4.69,
    neoBuildSec: 0.08,
    buildSpeedup: '58×',
  },
]

const featuredRows = allRows.filter((row) => row.featured)

const mode = ref<BenchmarkMetric>('throughput')

function formatSec(val: number): string {
  return `${val.toFixed(2)} s`
}

function barWidth(part: number, total: number): string {
  const pct = Math.max(2.5, Math.min(100, (part / total) * 100))
  return `${pct.toFixed(1)}%`
}
</script>

<template>
  <div class="sb-card">
    <div class="sb-toolbar">
      <div class="sb-toggle" role="group" aria-label="Benchmark metric">
        <button
          type="button"
          class="sb-toggle-btn"
          :aria-pressed="mode === 'throughput'"
          @click="mode = 'throughput'"
        >
          Simulation throughput
        </button>
        <button
          type="button"
          class="sb-toggle-btn"
          :aria-pressed="mode === 'build'"
          @click="mode = 'build'"
        >
          Build time
        </button>
      </div>

      <div class="sb-legend" aria-hidden="true">
        <span class="sb-legend-item">
          <span class="sb-swatch sb-swatch-neo" />
          <span>neo-sim</span>
        </span>
        <span class="sb-legend-item">
          <span class="sb-swatch sb-swatch-ver" />
          <span>Verilator</span>
        </span>
      </div>
    </div>

    <div class="sb-rows">
      <div v-for="row in featuredRows" :key="row.design" class="sb-row">
        <div class="sb-row-head">
          <div class="sb-row-label">
            <span class="sb-row-name">{{ row.design }}</span>
            <span class="sb-row-detail">{{ row.detail }}</span>
          </div>
          <span class="sb-speedup">
            {{
              mode === 'throughput'
                ? `${row.speedup} faster`
                : `${row.buildSpeedup} faster build`
            }}
          </span>
        </div>

        <div class="sb-bars">
          <div class="sb-bar-line">
            <span class="sb-bar-name">neo-sim</span>
            <div class="sb-track">
              <div
                class="sb-fill sb-fill-neo"
                :style="{
                  width:
                    mode === 'throughput'
                      ? '100%'
                      : barWidth(row.neoBuildSec, row.verilatorBuildSec),
                }"
              />
            </div>
            <span class="sb-bar-val sb-bar-val-neo">
              {{ mode === 'throughput' ? row.neoRate : formatSec(row.neoBuildSec) }}
            </span>
          </div>

          <div class="sb-bar-line">
            <span class="sb-bar-name">Verilator</span>
            <div class="sb-track">
              <div
                class="sb-fill sb-fill-ver"
                :style="{
                  width:
                    mode === 'throughput'
                      ? barWidth(row.verilatorMcyc, row.neoMcyc)
                      : '100%',
                }"
              />
            </div>
            <span class="sb-bar-val">
              {{
                mode === 'throughput'
                  ? row.verilatorRate
                  : formatSec(row.verilatorBuildSec)
              }}
            </span>
          </div>
        </div>
      </div>
    </div>

    <details class="sb-details">
      <summary class="sb-summary">View exact benchmark numbers &amp; methodology</summary>
      <div class="sb-details-body">
        <div class="sb-table-wrap">
          <table class="sb-table">
            <thead>
              <tr>
                <th>Design</th>
                <th class="num">Verilator</th>
                <th class="num">neo-sim</th>
                <th class="num">Speedup</th>
                <th class="num">Build speedup</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="row in allRows" :key="row.design">
                <td>{{ row.design }}</td>
                <td class="num">{{ row.verilatorRate }}</td>
                <td class="num"><strong>{{ row.neoRate }}</strong></td>
                <td class="num sb-td-speedup">{{ row.speedup }}</td>
                <td class="num">
                  <strong>{{ row.buildSpeedup }}</strong> ({{ formatSec(row.neoBuildSec) }} vs
                  {{ formatSec(row.verilatorBuildSec) }})
                </td>
              </tr>
            </tbody>
          </table>
        </div>
        <p class="sb-footnote">
          Measured with Clang 22 (<code>-O3 -std=c++20 -march=native -DNDEBUG</code>, medians of 9
          rotating-order trials) and verified cycle-by-cycle against Icarus or Verilator. See the
          <a :href="withBase('/guide/processor#benchmark-simulation-speed')">processor benchmarks</a>
          for the full ROB 4–32 Clang 22 and GCC 13 tables, additional pipeline benchmarks, and
          reproduction commands.
        </p>
      </div>
    </details>
  </div>
</template>

<style scoped>
.sb-card {
  border: 1px solid var(--vp-c-divider);
  border-radius: 12px;
  overflow: hidden;
  background: var(--vp-c-bg-elv);
  box-shadow: var(--vp-shadow-1);
}

.sb-toolbar {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 12px 20px;
  padding: 12px 18px;
  border-bottom: 1px solid var(--vp-c-divider);
  background: var(--vp-c-bg-soft);
}

.sb-toggle {
  display: inline-flex;
  padding: 3px;
  border: 1px solid var(--vp-c-divider);
  border-radius: 8px;
  background: var(--vp-c-bg);
}

.sb-toggle-btn {
  padding: 5px 12px;
  border-radius: 6px;
  font-size: 13px;
  font-weight: 500;
  color: var(--vp-c-text-2);
  cursor: pointer;
  transition: background-color 0.15s ease, color 0.15s ease;
}

.sb-toggle-btn:hover {
  color: var(--vp-c-text-1);
}

.sb-toggle-btn[aria-pressed='true'] {
  background: var(--vp-c-brand-soft);
  color: var(--vp-c-brand-1);
  font-weight: 600;
}

.sb-toggle-btn:focus-visible,
.sb-summary:focus-visible {
  outline: 2px solid var(--vp-c-brand-1);
  outline-offset: 2px;
}

.sb-legend {
  display: flex;
  align-items: center;
  gap: 16px;
  font-size: 13px;
  color: var(--vp-c-text-2);
}

.sb-legend-item {
  display: inline-flex;
  align-items: center;
  gap: 6px;
}

.sb-swatch {
  width: 10px;
  height: 10px;
  border-radius: 3px;
}

.sb-swatch-neo {
  background: var(--vp-c-brand-1);
}

.sb-swatch-ver {
  background: var(--vp-c-gray-1);
}

.sb-rows {
  display: flex;
  flex-direction: column;
}

.sb-row {
  padding: 12px 18px;
  border-top: 1px solid var(--vp-c-divider);
}

.sb-row:first-child {
  border-top: 0;
}

.sb-row-head {
  display: flex;
  flex-wrap: wrap;
  align-items: baseline;
  justify-content: space-between;
  gap: 4px 16px;
  margin-bottom: 7px;
}

.sb-row-label {
  display: flex;
  flex-wrap: wrap;
  align-items: baseline;
  gap: 4px 10px;
}

.sb-row-name {
  font-size: 14.5px;
  font-weight: 600;
  color: var(--vp-c-text-1);
}

.sb-row-detail {
  font-size: 13px;
  color: var(--vp-c-text-2);
}

.sb-speedup {
  font-family: var(--vp-font-family-mono);
  font-size: 13px;
  font-weight: 700;
  font-variant-numeric: tabular-nums;
  color: var(--vp-c-brand-1);
}

.sb-bars {
  display: flex;
  flex-direction: column;
  gap: 5px;
}

.sb-bar-line {
  display: grid;
  grid-template-columns: 68px minmax(0, 1fr) 104px;
  align-items: center;
  gap: 12px;
}

.sb-bar-name {
  font-family: var(--vp-font-family-mono);
  font-size: 12px;
  color: var(--vp-c-text-2);
}

.sb-track {
  height: 8px;
  border-radius: 999px;
  overflow: hidden;
  background: var(--vp-c-bg-soft);
}

.sb-fill {
  height: 100%;
  border-radius: 999px;
  transition: width 0.25s ease;
}

.sb-fill-neo {
  background: linear-gradient(90deg, var(--vp-c-brand-3), var(--vp-c-brand-1));
}

.sb-fill-ver {
  background: var(--vp-c-border);
}

.sb-bar-val {
  text-align: right;
  font-family: var(--vp-font-family-mono);
  font-size: 12.5px;
  font-variant-numeric: tabular-nums;
  color: var(--vp-c-text-2);
  white-space: nowrap;
}

.sb-bar-val-neo {
  font-weight: 600;
  color: var(--vp-c-text-1);
}

.sb-details {
  border-top: 1px solid var(--vp-c-divider);
  background: var(--vp-c-bg-soft);
}

.sb-summary {
  padding: 12px 20px;
  font-size: 13.5px;
  font-weight: 500;
  color: var(--vp-c-brand-1);
  cursor: pointer;
  user-select: none;
}

.sb-details-body {
  padding: 0 20px 18px;
}

.sb-table-wrap {
  overflow-x: auto;
  border: 1px solid var(--vp-c-divider);
  border-radius: 8px;
  background: var(--vp-c-bg-elv);
}

.sb-table {
  width: 100%;
  min-width: 560px;
  border-collapse: collapse;
  font-size: 13px;
}

.sb-table th,
.sb-table td {
  padding: 10px 14px;
  border-top: 1px solid var(--vp-c-divider);
  text-align: left;
  white-space: nowrap;
}

.sb-table thead th {
  border-top: 0;
  background: var(--neo-table-head);
  font-weight: 600;
  color: var(--vp-c-text-2);
}

.sb-table th.num,
.sb-table td.num {
  text-align: right;
  font-variant-numeric: tabular-nums;
}

.sb-td-speedup {
  font-weight: 700;
  color: var(--vp-c-brand-1);
}

.sb-footnote {
  margin: 12px 0 0;
  font-size: 13px;
  line-height: 1.55;
  color: var(--vp-c-text-2);
}

.sb-footnote code {
  padding: 1px 5px;
  border-radius: 4px;
  background: var(--vp-code-bg);
  font-family: var(--vp-font-family-mono);
  font-size: 0.9em;
  color: var(--vp-code-color);
}

.sb-footnote a {
  font-weight: 500;
  color: var(--vp-c-brand-1);
  text-decoration: underline;
  text-underline-offset: 2px;
}

@media (max-width: 639px) {
  .sb-toolbar,
  .sb-row {
    padding: 12px 14px;
  }

  .sb-toggle-btn {
    padding: 5px 10px;
    font-size: 12.5px;
  }

  .sb-bar-line {
    grid-template-columns: 62px minmax(0, 1fr) 96px;
    gap: 8px;
  }

  .sb-bar-name {
    font-size: 11px;
  }

  .sb-bar-val {
    font-size: 11.5px;
  }

  .sb-summary {
    padding: 12px 16px;
  }

  .sb-details-body {
    padding: 0 16px 16px;
  }
}

@media (max-width: 360px) {
  .sb-toolbar,
  .sb-row {
    padding: 12px 12px;
  }

  .sb-bar-line {
    grid-template-columns: 58px minmax(0, 1fr) 88px;
    gap: 6px;
  }

  .sb-bar-name,
  .sb-bar-val {
    font-size: 10.5px;
  }
}

@media (prefers-reduced-motion: reduce) {
  .sb-fill {
    transition: none;
  }
}
</style>
