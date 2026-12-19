<script setup lang="ts">
import { computed, ref } from 'vue'
import { withBase } from 'vitepress'

type Tab = 'one' | 'many' | 'build'
type Engine = 'cpu' | 'gpu' | 'ver'

interface Bar {
  engine: Engine
  label: string
  value: number
}

interface ChartRow {
  design: string
  detail: string
  bars: Bar[]
}

/** Throughput in Mcyc/s (simulated MHz) at a given thread count. */
interface Threaded {
  threads: number
  rate: number
}

interface OneRow {
  design: string
  detail: string
  featured?: boolean
  neo: number
  verilator: number
  /** Fastest measured multithreaded run; omitted when the simulator gains nothing from threads. */
  neoThreaded?: Threaded
  verilatorThreaded?: Threaded
}

interface ManyRow {
  design: string
  detail: string
  featured?: boolean
  verilator: number
  cpu: number
  gpu: number
  /** GPU instance count at peak throughput; omitted for a single stream split across lanes. */
  instances?: number
  /** End-to-end GPU rate (incl. PCIe transfers) when `gpu` is device-resident. */
  gpuE2e?: number
}

/** Build times in seconds with 1 and 8 parallel jobs. */
interface BuildRow {
  design: string
  detail: string
  featured?: boolean
  neo: [number, number]
  verilator: [number, number]
}

const oneRows: OneRow[] = [
  {
    design: '16-stage CORDIC sin/cos',
    detail: 'Vectorized batch',
    featured: true,
    neo: 395.1,
    verilator: 28.59,
  },
  {
    design: '16-stage pipeline (DeepPipe16)',
    detail: 'Vectorized batch',
    neo: 474.7,
    verilator: 24.48,
  },
  {
    design: 'Out-of-order CPU (8 ROB)',
    detail: 'Trace replay',
    neo: 51.615,
    verilator: 6.345,
  },
  {
    design: 'Out-of-order CPU (32 ROB)',
    detail: 'Trace replay',
    featured: true,
    neo: 48.93,
    verilator: 2.387,
  },
  {
    design: 'BOOM RISC-V SoC',
    detail: 'RV64IMAC + L2 + peripherals',
    featured: true,
    neo: 0.803,
    verilator: 0.309,
    verilatorThreaded: { threads: 2, rate: 0.334 },
  },
  {
    design: '4-core BOOM',
    detail: 'Four BOOM SoC tiles',
    featured: true,
    neo: 0.176,
    verilator: 0.052,
    neoThreaded: { threads: 4, rate: 0.452 },
    verilatorThreaded: { threads: 4, rate: 0.112 },
  },
]

/** Throughput at 1, 2, 4, and 8 threads; `null` where `--sim-threads` declined to add threads. */
const threadSweep: { name: string; rates: (number | null)[] }[] = [
  { name: 'BOOM RISC-V SoC, neo-sim', rates: [0.803, null, null, null] },
  { name: 'BOOM RISC-V SoC, Verilator', rates: [0.309, 0.334, 0.224, 0.171] },
  { name: '4-core BOOM, neo-sim', rates: [0.176, 0.251, 0.452, null] },
  { name: '4-core BOOM, Verilator', rates: [0.052, 0.097, 0.112, 0.099] },
]

const manyRows: ManyRow[] = [
  {
    design: '16-stage CORDIC sin/cos',
    detail: 'Fixed-point trig pipeline',
    featured: true,
    instances: 524288,
    verilator: 133.8,
    cpu: 2039,
    gpu: 175545,
  },
  {
    design: 'Out-of-order CPU (8 ROB)',
    detail: 'Random instructions',
    instances: 524288,
    verilator: 40.1,
    cpu: 504,
    gpu: 7944,
  },
  {
    design: 'Out-of-order CPU (32 ROB)',
    detail: 'Random instructions',
    featured: true,
    instances: 65536,
    verilator: 14.3,
    cpu: 432,
    gpu: 5388,
  },
  {
    design: 'BOOM RISC-V SoC',
    detail: 'RV64IMAC + L2 + peripherals',
    featured: true,
    instances: 16384,
    verilator: 1.79,
    cpu: 5.19,
    gpu: 90.1,
  },
  {
    design: 'BOOM RISC-V SoC (cache_branch)',
    detail: 'L1 cache stress',
    instances: 16384,
    verilator: 1.62,
    cpu: 4.32,
    gpu: 69.7,
  },
  {
    design: '16-stage pipeline (DeepPipe16)',
    detail: 'Feed-forward datapath',
    verilator: 130,
    cpu: 2649,
    gpu: 49759,
    gpuE2e: 879,
  },
]

const buildRows: BuildRow[] = [
  {
    design: '16-stage CORDIC sin/cos',
    detail: 'Fixed-point trig pipeline',
    featured: true,
    neo: [0.126, 0.194],
    verilator: [4.104, 2.279],
  },
  {
    design: 'Out-of-order CPU (8 ROB)',
    detail: 'Small CPU core',
    neo: [0.25, 0.318],
    verilator: [4.372, 2.384],
  },
  {
    design: 'Out-of-order CPU (32 ROB)',
    detail: 'Small CPU core',
    featured: true,
    neo: [0.256, 0.321],
    verilator: [6.807, 2.565],
  },
  {
    design: 'BOOM core + L1 caches',
    detail: 'RV64IMAC',
    neo: [5.23, 1.462],
    verilator: [18.767, 5.859],
  },
  {
    design: 'BOOM RISC-V SoC',
    detail: 'RV64IMAC + L2 + peripherals',
    featured: true,
    neo: [6.924, 1.716],
    verilator: [21.16, 6.51],
  },
  {
    design: '4-core BOOM',
    detail: 'Built to simulate on 4 threads',
    featured: true,
    neo: [32.9, 8.27],
    verilator: [72.3, 20.8],
  },
]

const gpuBuildRows = [
  { design: '16-stage CORDIC sin/cos', aot: 0.96, cold: 1.08 },
  { design: 'Out-of-order CPU (8 ROB)', aot: 1.06, cold: 1.22 },
  { design: 'Out-of-order CPU (32 ROB)', aot: 1.12, cold: 1.31 },
  { design: 'BOOM RISC-V SoC', aot: 12.77, cold: 19.99 },
]

const tabs: { id: Tab; name: string; note: string }[] = [
  {
    id: 'one',
    name: 'Single-instance speed',
    note: 'Simulated clock speed of one copy of the design. Speedups compare the fastest run of each simulator.',
  },
  {
    id: 'many',
    name: 'Total throughput',
    note: 'Combined clock speed when running as many copies as each device handles best: 8 P-cores for CPU, one RTX 5080 for GPU.',
  },
  {
    id: 'build',
    name: 'Build time',
    note: 'Neo source to runnable simulator, lower is better. Speedups compare the fastest build of each simulator.',
  },
]

const engineNames: Record<Engine, string> = {
  gpu: 'neo-sim GPU',
  cpu: 'neo-sim CPU',
  ver: 'Verilator',
}

const tab = ref<Tab>('one')

function threadBars(engine: Engine, name: string, single: number, multi?: Threaded): Bar[] {
  const bars = [{ engine, label: `${name}, 1 thread`, value: single }]
  if (multi) bars.push({ engine, label: `${name}, ${multi.threads} threads`, value: multi.rate })
  return bars
}

/** Designs too small to gain from a parallel build only get a single-job bar. */
function jobBars(engine: Engine, name: string, [single, multi]: [number, number]): Bar[] {
  const bars = [{ engine, label: `${name}, 1 job`, value: single }]
  if (multi < single) bars.push({ engine, label: `${name}, 8 jobs`, value: multi })
  return bars
}

const charts: Record<Tab, ChartRow[]> = {
  one: oneRows
    .filter((row) => row.featured)
    .map((row) => ({
      design: row.design,
      detail: row.detail,
      bars: [
        ...threadBars('cpu', 'neo-sim', row.neo, row.neoThreaded),
        ...threadBars('ver', 'Verilator', row.verilator, row.verilatorThreaded),
      ],
    })),
  many: manyRows
    .filter((row) => row.featured)
    .map((row) => ({
      design: row.design,
      detail: row.detail,
      bars: [
        { engine: 'gpu', label: engineNames.gpu, value: row.gpu },
        { engine: 'cpu', label: engineNames.cpu, value: row.cpu },
        { engine: 'ver', label: engineNames.ver, value: row.verilator },
      ],
    })),
  build: buildRows
    .filter((row) => row.featured)
    .map((row) => ({
      design: row.design,
      detail: row.detail,
      bars: [
        ...jobBars('cpu', 'neo-sim', row.neo),
        ...jobBars('ver', 'Verilator', row.verilator),
      ],
    })),
}

const rows = computed(() => charts[tab.value])
const note = computed(() => tabs.find((t) => t.id === tab.value)!.note)
const engines = computed(() =>
  (['gpu', 'cpu', 'ver'] as Engine[]).filter((engine) =>
    rows.value.some((row) => row.bars.some((bar) => bar.engine === engine)),
  ),
)

function best(row: ChartRow, engine: 'neo' | 'ver'): number {
  const values = row.bars
    .filter((bar) => (bar.engine === 'ver') === (engine === 'ver'))
    .map((bar) => bar.value)
  return tab.value === 'build' ? Math.min(...values) : Math.max(...values)
}

function headline(row: ChartRow): string {
  const ratio =
    tab.value === 'build' ? best(row, 'ver') / best(row, 'neo') : best(row, 'neo') / best(row, 'ver')
  return ratio > 0.9 && ratio < 1.1 ? 'About even' : `${times(ratio)} faster`
}

function isBest(row: ChartRow, bar: Bar): boolean {
  return bar.value === best(row, bar.engine === 'ver' ? 'ver' : 'neo')
}

function formatValue(value: number): string {
  return tab.value === 'build' ? formatSec(value) : formatRate(value)
}

function times(ratio: number): string {
  if (ratio >= 100) return `${Math.round(ratio).toLocaleString('en-US')}×`
  return `${ratio.toFixed(ratio < 1 ? 2 : 1)}×`
}

function formatRate(mhz: number): string {
  if (mhz < 1) return `${Math.round(mhz * 1000)} kHz`
  if (mhz < 100) return `${mhz.toFixed(mhz < 10 ? 2 : 1)} MHz`
  return `${Math.round(mhz).toLocaleString('en-US')} MHz`
}

function formatSec(sec: number): string {
  return `${sec.toFixed(sec < 10 ? 2 : 1)} s`
}

function barWidth(row: ChartRow, bar: Bar): string {
  const pct = (bar.value / Math.max(...row.bars.map((b) => b.value))) * 100
  return `${Math.max(0.4, pct).toFixed(2)}%`
}
</script>

<template>
  <div class="sb-card">
    <div class="sb-toolbar">
      <div class="sb-toggle" role="group" aria-label="Benchmark">
        <button
          v-for="t in tabs"
          :key="t.id"
          type="button"
          class="sb-toggle-btn"
          :aria-pressed="tab === t.id"
          @click="tab = t.id"
        >
          {{ t.name }}
        </button>
      </div>

      <div class="sb-legend" aria-hidden="true">
        <span v-for="engine in engines" :key="engine" class="sb-legend-item">
          <span class="sb-swatch" :class="`sb-${engine}`" />
          <span>{{ engineNames[engine] }}</span>
        </span>
      </div>
    </div>

    <div class="sb-rows">
      <div v-for="row in rows" :key="`${tab}-${row.design}`" class="sb-row">
        <div class="sb-row-head">
          <div class="sb-row-label">
            <span class="sb-row-name">{{ row.design }}</span>
            <span class="sb-row-detail">{{ row.detail }}</span>
          </div>
          <span class="sb-speedup">{{ headline(row) }}</span>
        </div>

        <div class="sb-bars">
          <div v-for="bar in row.bars" :key="bar.label" class="sb-bar-line">
            <span class="sb-bar-name">{{ bar.label }}</span>
            <div class="sb-track">
              <div
                class="sb-fill"
                :class="`sb-${bar.engine}`"
                :style="{ width: barWidth(row, bar) }"
              />
            </div>
            <span class="sb-bar-val" :class="{ 'sb-bar-val-best': isBest(row, bar) }">
              {{ formatValue(bar.value) }}
            </span>
          </div>
        </div>
      </div>
    </div>

    <p class="sb-note">{{ note }}</p>

    <details class="sb-details">
      <summary class="sb-summary">View exact benchmark numbers &amp; methodology</summary>

      <div v-if="tab === 'one'" class="sb-details-body">
        <div class="sb-table-wrap">
          <table class="sb-table">
            <thead>
              <tr>
                <th>1 thread</th>
                <th class="num">Verilator</th>
                <th class="num">neo-sim</th>
                <th class="num">Speedup</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="row in oneRows" :key="row.design">
                <td>{{ row.design }}</td>
                <td class="num">{{ formatRate(row.verilator) }}</td>
                <td class="num"><strong>{{ formatRate(row.neo) }}</strong></td>
                <td class="num sb-td-speedup">{{ times(row.neo / row.verilator) }}</td>
              </tr>
            </tbody>
          </table>
        </div>
        <div class="sb-table-wrap">
          <table class="sb-table">
            <thead>
              <tr>
                <th>By thread count</th>
                <th class="num">1</th>
                <th class="num">2</th>
                <th class="num">4</th>
                <th class="num">8</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="row in threadSweep" :key="row.name">
                <td>{{ row.name }}</td>
                <td v-for="(rate, i) in row.rates" :key="i" class="num">
                  {{ rate === null ? '–' : formatRate(rate) }}
                </td>
              </tr>
            </tbody>
          </table>
        </div>
        <p class="sb-footnote">
          Measured on the P-cores of an Intel Core i9-13900 against Verilator 5.020, both compiled
          with Clang 22 (<code>-O3 -std=c++20 -march=native -DNDEBUG</code>). BOOM rows run the
          <code>cache_branch</code> workload on every core. A dash means
          <code>--sim-threads</code> kept a lower thread count because it predicted no gain from
          more. CORDIC, DeepPipe16, and the out-of-order CPU were only measured on one thread. See
          the <a :href="withBase('/guide/processor#benchmark-simulation-speed')">processor benchmarks</a>
          for the full ROB 4–32 sweep and reproduction commands.
        </p>
      </div>

      <div v-else-if="tab === 'many'" class="sb-details-body">
        <div class="sb-table-wrap">
          <table class="sb-table">
            <thead>
              <tr>
                <th>Design</th>
                <th class="num">Verilator</th>
                <th class="num">neo-sim CPU</th>
                <th class="num">neo-sim GPU</th>
                <th class="num">GPU vs Verilator</th>
                <th class="num">GPU vs neo-sim CPU</th>
                <th class="num">GPU instances</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="row in manyRows" :key="row.design">
                <td>{{ row.design }}</td>
                <td class="num">{{ formatRate(row.verilator) }}</td>
                <td class="num">{{ formatRate(row.cpu) }}</td>
                <td class="num">
                  <strong>{{ formatRate(row.gpu) }}</strong>
                  <span v-if="row.gpuE2e" class="sb-e2e">{{ formatRate(row.gpuE2e) }} e2e</span>
                </td>
                <td class="num sb-td-speedup">
                  {{ times(row.gpu / row.verilator) }}
                  <span v-if="row.gpuE2e" class="sb-e2e">{{ times(row.gpuE2e / row.verilator) }} e2e</span>
                </td>
                <td class="num">
                  {{ times(row.gpu / row.cpu) }}
                  <span v-if="row.gpuE2e" class="sb-e2e">{{ times(row.gpuE2e / row.cpu) }} e2e</span>
                </td>
                <td class="num">{{ row.instances?.toLocaleString('en-US') ?? '–' }}</td>
              </tr>
            </tbody>
          </table>
        </div>
        <p class="sb-footnote">
          CPU and Verilator 5.020 runs use 8 parallel single-threaded instances on the 8 P-cores of
          an Intel Core i9-13900. Instance counts are the fastest measured; BOOM is limited by the
          RTX 5080’s 16 GB of memory. The GPU only pays off with many instances: 32 copies of
          <code>BOOM RISC-V SoC</code> reach 0.48 MHz in total, about half the speed of
          <code>neo-sim</code> on one P-core.
          Figures marked <em>e2e</em> include PCIe transfers; the other <code>DeepPipe16</code> GPU
          figures are measured with data already on the GPU. See the
          <a :href="withBase('/guide/simulation-and-testing#gpu-simulation-format-sim-gpu')">GPU simulation guide</a>
          for workflow and reproduction details.
        </p>
      </div>

      <div v-else class="sb-details-body">
        <div class="sb-table-wrap">
          <table class="sb-table">
            <thead>
              <tr>
                <th>CPU build</th>
                <th class="num">Verilator, 1 job</th>
                <th class="num">Verilator, 8 jobs</th>
                <th class="num">neo-sim, 1 job</th>
                <th class="num">neo-sim, 8 jobs</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="row in buildRows" :key="row.design">
                <td>{{ row.design }}</td>
                <td class="num">{{ formatSec(row.verilator[0]) }}</td>
                <td class="num">{{ formatSec(row.verilator[1]) }}</td>
                <td class="num"><strong>{{ formatSec(row.neo[0]) }}</strong></td>
                <td class="num"><strong>{{ formatSec(row.neo[1]) }}</strong></td>
              </tr>
            </tbody>
          </table>
        </div>
        <div class="sb-table-wrap">
          <table class="sb-table">
            <thead>
              <tr>
                <th>GPU build, 1 job</th>
                <th class="num">Ahead of time</th>
                <th class="num">With first-run driver compile</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="row in gpuBuildRows" :key="row.design">
                <td>{{ row.design }}</td>
                <td class="num">{{ formatSec(row.aot) }}</td>
                <td class="num"><strong>{{ formatSec(row.cold) }}</strong></td>
              </tr>
            </tbody>
          </table>
        </div>
        <p class="sb-footnote">
          Median of 3 builds with <code>clang++-22 -O3</code> on an Intel Core i9-13900 against
          Verilator 5.020. Small designs build fastest as a single C++ file, so the chart leaves out
          their 8-job <code>neo-sim</code> build; BOOM builds use <code>--split-files</code>. The GPU
          driver caches its first-run compile, so later launches skip it. See the
          <a :href="withBase('/guide/simulation-and-testing#gpu-simulation-format-sim-gpu')">GPU simulation guide</a>
          for details.
        </p>
      </div>
    </details>
  </div>
</template>

<style scoped>
.sb-card {
  --sb-cpu-bar: #0b6670;
  --sb-gpu-bar: #8a63d2;
  --sb-ver-bar: #8e9196;
  border: 1px solid var(--vp-c-divider);
  border-radius: 12px;
  overflow: hidden;
  background: var(--vp-c-bg-elv);
  box-shadow: var(--vp-shadow-1);
}

.dark .sb-card {
  --sb-cpu-bar: #6cc9d2;
  --sb-gpu-bar: #9575de;
  --sb-ver-bar: #6f737b;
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
  flex-wrap: wrap;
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
  flex-wrap: wrap;
  align-items: center;
  gap: 10px 16px;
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

.sb-cpu {
  background: var(--sb-cpu-bar);
}

.sb-gpu {
  background: var(--sb-gpu-bar);
}

.sb-ver {
  background: var(--sb-ver-bar);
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
  grid-template-columns: 146px minmax(0, 1fr) 88px;
  align-items: center;
  gap: 12px;
}

.sb-bar-name {
  font-family: var(--vp-font-family-mono);
  font-size: 12px;
  color: var(--vp-c-text-2);
  white-space: nowrap;
}

.sb-track {
  height: 8px;
  border-radius: 999px;
  overflow: hidden;
  background: var(--vp-c-bg-soft);
}

.sb-e2e {
  display: block;
  font-size: 12px;
  font-weight: 400;
  color: var(--vp-c-text-2);
}

.sb-fill {
  min-width: 3px;
  height: 100%;
  border-radius: 999px;
  transition: width 0.25s ease;
}

.sb-bar-val {
  text-align: right;
  font-family: var(--vp-font-family-mono);
  font-size: 12.5px;
  font-variant-numeric: tabular-nums;
  color: var(--vp-c-text-2);
  white-space: nowrap;
}

.sb-bar-val-best {
  font-weight: 600;
  color: var(--vp-c-text-1);
}

.sb-note {
  margin: 0;
  padding: 10px 18px 12px;
  border-top: 1px solid var(--vp-c-divider);
  font-size: 13px;
  line-height: 1.5;
  color: var(--vp-c-text-2);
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

.sb-table-wrap + .sb-table-wrap {
  margin-top: 12px;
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
  .sb-row,
  .sb-note {
    padding: 12px 14px;
  }

  .sb-toggle {
    display: grid;
    grid-template-columns: repeat(3, minmax(0, 1fr));
    width: 100%;
  }

  .sb-toggle-btn {
    padding: 5px 6px;
    font-size: 12.5px;
    line-height: 1.3;
    text-align: center;
  }

  .sb-legend {
    gap: 4px 12px;
    font-size: 12px;
  }

  .sb-bar-line {
    grid-template-columns: 136px minmax(0, 1fr) 78px;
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
    padding: 12px;
  }

  .sb-bar-line {
    grid-template-columns: 130px minmax(0, 1fr) 74px;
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
