<script setup lang="ts">
import { ref } from 'vue'
import { withBase } from 'vitepress'

type BenchmarkMetric = 'single' | 'multi' | 'build'

interface BenchmarkRow {
  design: string
  detail: string
  buildDetail: string
  featured?: boolean
  /** Featured in the single-instance tab but not the build tab. */
  singleOnly?: boolean
  verilatorMcyc: number
  verilatorRate: string
  neoMcyc: number
  neoRate: string
  speedup: string
  verilatorBuildSec: number
  neoBuildSec: number
  gpuBuildAotSec: number
  gpuBuildColdSec: number
  buildSpeedup: string
}

interface MultiBenchmarkRow {
  design: string
  detail: string
  featured?: boolean
  verilatorMcyc: number
  verilatorRate: string
  cpuMcyc: number
  cpuRate: string
  gpuMcyc: number
  gpuRate: string
  vsVerilator: string
  vsCpu: string
  /** End-to-end figures (incl. PCIe transfers) when the main GPU figures are device-resident. */
  e2e?: { gpuRate: string; vsVerilator: string; vsCpu: string }
}

const allRows: BenchmarkRow[] = [
  {
    design: '16-stage CORDIC sin/cos',
    detail: 'Fixed-point trig · vectorized batch',
    buildDetail: 'Fixed-point trig pipeline',
    featured: true,
    verilatorMcyc: 28.55,
    verilatorRate: '28.6 Mcyc/s',
    neoMcyc: 420.07,
    neoRate: '420 Mcyc/s',
    speedup: '14.7×',
    verilatorBuildSec: 3.96,
    neoBuildSec: 0.41,
    gpuBuildAotSec: 1.18,
    gpuBuildColdSec: 1.31,
    buildSpeedup: '9.6×',
  },
  {
    design: 'Simple out-of-order CPU',
    detail: '8 ROB slots · trace replay',
    buildDetail: '8 ROB slots',
    featured: true,
    verilatorMcyc: 3.595,
    verilatorRate: '3.60 Mcyc/s',
    neoMcyc: 51.393,
    neoRate: '51.4 Mcyc/s',
    speedup: '14.3×',
    verilatorBuildSec: 5.00,
    neoBuildSec: 0.85,
    gpuBuildAotSec: 1.05,
    gpuBuildColdSec: 1.23,
    buildSpeedup: '5.9×',
  },
  {
    design: 'Simple out-of-order CPU (32 ROB)',
    detail: 'Trace replay',
    featured: true,
    singleOnly: true,
    buildDetail: '32 ROB slots',
    verilatorMcyc: 1.012,
    verilatorRate: '1.01 Mcyc/s',
    neoMcyc: 48.265,
    neoRate: '48.3 Mcyc/s',
    speedup: '47.7×',
    verilatorBuildSec: 10.01,
    neoBuildSec: 0.86,
    gpuBuildAotSec: 1.13,
    gpuBuildColdSec: 1.38,
    buildSpeedup: '11.6×',
  },
  {
    design: 'BOOM RISC-V SoC',
    detail: 'RV64IMAC + L2 + peripherals',
    buildDetail: 'RV64IMAC + L2 + peripherals',
    featured: true,
    verilatorMcyc: 0.34,
    verilatorRate: '0.34 Mcyc/s',
    neoMcyc: 0.81,
    neoRate: '0.81 Mcyc/s',
    speedup: '2.4×',
    verilatorBuildSec: 21.46,
    neoBuildSec: 14.97,
    gpuBuildAotSec: 26.85,
    gpuBuildColdSec: 39.28,
    buildSpeedup: '1.4×',
  },
  {
    design: 'BOOM RISC-V SoC (cache_branch)',
    detail: 'RV64IMAC + L2 + L1 cache stress',
    buildDetail: 'RV64IMAC + L2 + L1 cache stress',
    verilatorMcyc: 0.31,
    verilatorRate: '0.31 Mcyc/s',
    neoMcyc: 0.68,
    neoRate: '0.68 Mcyc/s',
    speedup: '2.2×',
    verilatorBuildSec: 21.46,
    neoBuildSec: 14.97,
    gpuBuildAotSec: 26.85,
    gpuBuildColdSec: 39.28,
    buildSpeedup: '1.4×',
  },
  {
    design: '16-stage pipeline (DeepPipe16)',
    detail: 'Vectorized batch',
    buildDetail: 'Feed-forward datapath',
    verilatorMcyc: 24.56,
    verilatorRate: '24.6 Mcyc/s',
    neoMcyc: 504.54,
    neoRate: '505 Mcyc/s',
    speedup: '20.5×',
    verilatorBuildSec: 4.45,
    neoBuildSec: 0.24,
    gpuBuildAotSec: 1.02,
    gpuBuildColdSec: 1.15,
    buildSpeedup: '18.2×',
  },
]

const featuredRows = allRows.filter((row) => row.featured)
const featuredBuildRows = featuredRows.filter((row) => !row.singleOnly)
const buildRows = allRows.filter((row) => !row.design.includes('cache_branch'))

const multiRows: MultiBenchmarkRow[] = [
  {
    design: '16-stage CORDIC sin/cos',
    detail: '2.15B-angle sweep · 57.0× vs neo-sim CPU',
    featured: true,
    verilatorMcyc: 169.80,
    verilatorRate: '170 Mcyc/s',
    cpuMcyc: 2480.14,
    cpuRate: '2,480 Mcyc/s',
    gpuMcyc: 141376.17,
    gpuRate: '141,376 Mcyc/s',
    vsVerilator: '832.6×',
    vsCpu: '57.0×',
  },
  {
    design: 'Simple out-of-order CPU',
    detail: '65,536 instances · 12.2× vs neo-sim CPU',
    featured: true,
    verilatorMcyc: 36.90,
    verilatorRate: '36.9 Mcyc/s',
    cpuMcyc: 544.95,
    cpuRate: '545 Mcyc/s',
    gpuMcyc: 6673.95,
    gpuRate: '6,674 Mcyc/s',
    vsVerilator: '180.9×',
    vsCpu: '12.2×',
  },
  {
    design: 'BOOM RISC-V SoC',
    detail: '8,192 instances · 13.2× vs neo-sim CPU',
    featured: true,
    verilatorMcyc: 1.86,
    verilatorRate: '1.86 Mcyc/s',
    cpuMcyc: 3.78,
    cpuRate: '3.78 Mcyc/s',
    gpuMcyc: 49.78,
    gpuRate: '49.8 Mcyc/s',
    vsVerilator: '26.8×',
    vsCpu: '13.2×',
  },
  {
    design: 'BOOM RISC-V SoC (cache_branch, 8,192 instances)',
    detail: '167,736 cyc · 8.9× vs neo-sim CPU',
    verilatorMcyc: 1.57,
    verilatorRate: '1.57 Mcyc/s',
    cpuMcyc: 4.11,
    cpuRate: '4.11 Mcyc/s',
    gpuMcyc: 36.68,
    gpuRate: '36.7 Mcyc/s',
    vsVerilator: '23.4×',
    vsCpu: '8.9×',
  },
  {
    design: '16-stage pipeline (DeepPipe16, 16.8M cyc)',
    detail: 'Device-resident · 800.2 GB/s',
    verilatorMcyc: 159.73,
    verilatorRate: '160 Mcyc/s',
    cpuMcyc: 3212.47,
    cpuRate: '3,212 Mcyc/s',
    gpuMcyc: 50012.42,
    gpuRate: '50,012 Mcyc/s',
    vsVerilator: '313.1×',
    vsCpu: '15.6×',
    e2e: { gpuRate: '900 Mcyc/s', vsVerilator: '5.6×', vsCpu: '0.28×' },
  },
]

const featuredMultiRows = multiRows.filter((row) => row.featured)

const mode = ref<BenchmarkMetric>('single')

function formatSec(val: number): string {
  return `${val.toFixed(2)} s`
}

function maxBuildSec(row: BenchmarkRow): number {
  return Math.max(row.gpuBuildColdSec, row.neoBuildSec, row.verilatorBuildSec)
}

function barWidth(part: number, total: number): string {
  const pct = Math.max(0.4, Math.min(100, (part / total) * 100))
  return `${pct.toFixed(2)}%`
}
</script>

<template>
  <div class="sb-card">
    <div class="sb-toolbar">
      <div class="sb-toggle" role="group" aria-label="Benchmark metric">
        <button
          type="button"
          class="sb-toggle-btn"
          :aria-pressed="mode === 'single'"
          @click="mode = 'single'"
        >
          Single-instance<span class="sb-long"> throughput</span>
        </button>
        <button
          type="button"
          class="sb-toggle-btn"
          :aria-pressed="mode === 'multi'"
          @click="mode = 'multi'"
        >
          Multi-instance<span class="sb-long"> throughput</span>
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
        <template v-if="mode === 'multi'">
          <span class="sb-legend-item">
            <span class="sb-swatch sb-swatch-neo" />
            <span>neo-sim GPU (RTX 5080)</span>
          </span>
          <span class="sb-legend-item">
            <span class="sb-swatch sb-swatch-cpu" />
            <span>neo-sim CPU (8 P-cores)</span>
          </span>
          <span class="sb-legend-item">
            <span class="sb-swatch sb-swatch-ver" />
            <span>Verilator (8 P-cores)</span>
          </span>
        </template>
        <template v-else-if="mode === 'build'">
          <span class="sb-legend-item">
            <span class="sb-swatch sb-swatch-neo" />
            <span>neo-sim GPU</span>
          </span>
          <span class="sb-legend-item">
            <span class="sb-swatch sb-swatch-cpu" />
            <span>neo-sim CPU</span>
          </span>
          <span class="sb-legend-item">
            <span class="sb-swatch sb-swatch-ver" />
            <span>Verilator</span>
          </span>
        </template>
        <template v-else>
          <span class="sb-legend-item">
            <span class="sb-swatch sb-swatch-neo" />
            <span>neo-sim</span>
          </span>
          <span class="sb-legend-item">
            <span class="sb-swatch sb-swatch-ver" />
            <span>Verilator</span>
          </span>
        </template>
      </div>
    </div>

    <div v-if="mode === 'multi'" class="sb-rows">
      <div v-for="row in featuredMultiRows" :key="row.design" class="sb-row">
        <div class="sb-row-head">
          <div class="sb-row-label">
            <span class="sb-row-name">{{ row.design }}</span>
            <span class="sb-row-detail">{{ row.detail }}</span>
          </div>
          <span class="sb-speedup">{{ row.vsVerilator }} vs Verilator</span>
        </div>

        <div class="sb-bars">
          <div class="sb-bar-line">
            <span class="sb-bar-name">neo-sim GPU</span>
            <div class="sb-track">
              <div class="sb-fill sb-fill-neo" style="width: 100%" />
            </div>
            <span class="sb-bar-val sb-bar-val-neo">{{ row.gpuRate }}</span>
          </div>

          <div class="sb-bar-line">
            <span class="sb-bar-name">neo-sim CPU</span>
            <div class="sb-track">
              <div
                class="sb-fill sb-fill-cpu"
                :style="{ width: barWidth(row.cpuMcyc, row.gpuMcyc) }"
              />
            </div>
            <span class="sb-bar-val">{{ row.cpuRate }}</span>
          </div>

          <div class="sb-bar-line">
            <span class="sb-bar-name">Verilator</span>
            <div class="sb-track">
              <div
                class="sb-fill sb-fill-ver"
                :style="{ width: barWidth(row.verilatorMcyc, row.gpuMcyc) }"
              />
            </div>
            <span class="sb-bar-val">{{ row.verilatorRate }}</span>
          </div>
        </div>
      </div>
    </div>

    <div v-else-if="mode === 'build'" class="sb-rows">
      <div v-for="row in featuredBuildRows" :key="row.design" class="sb-row">
        <div class="sb-row-head">
          <div class="sb-row-label">
            <span class="sb-row-name">{{ row.design }}</span>
            <span class="sb-row-detail">{{ row.buildDetail }}</span>
          </div>
          <span class="sb-speedup">{{ row.buildSpeedup }} faster (CPU)</span>
        </div>

        <div class="sb-bars">
          <div class="sb-bar-line">
            <span class="sb-bar-name">neo-sim GPU</span>
            <div class="sb-track">
              <div
                class="sb-fill sb-fill-neo"
                :style="{ width: barWidth(row.gpuBuildColdSec, maxBuildSec(row)) }"
              />
            </div>
            <span class="sb-bar-val">{{ formatSec(row.gpuBuildColdSec) }}</span>
          </div>

          <div class="sb-bar-line">
            <span class="sb-bar-name">neo-sim CPU</span>
            <div class="sb-track">
              <div
                class="sb-fill sb-fill-cpu"
                :style="{ width: barWidth(row.neoBuildSec, maxBuildSec(row)) }"
              />
            </div>
            <span class="sb-bar-val sb-bar-val-neo">{{ formatSec(row.neoBuildSec) }}</span>
          </div>

          <div class="sb-bar-line">
            <span class="sb-bar-name">Verilator</span>
            <div class="sb-track">
              <div
                class="sb-fill sb-fill-ver"
                :style="{ width: barWidth(row.verilatorBuildSec, maxBuildSec(row)) }"
              />
            </div>
            <span class="sb-bar-val">{{ formatSec(row.verilatorBuildSec) }}</span>
          </div>
        </div>
      </div>
    </div>

    <div v-else class="sb-rows">
      <div v-for="row in featuredRows" :key="row.design" class="sb-row">
        <div class="sb-row-head">
          <div class="sb-row-label">
            <span class="sb-row-name">{{ row.design }}</span>
            <span class="sb-row-detail">{{ row.detail }}</span>
          </div>
          <span class="sb-speedup">{{ row.speedup }} faster</span>
        </div>

        <div class="sb-bars">
          <div class="sb-bar-line">
            <span class="sb-bar-name">neo-sim</span>
            <div class="sb-track">
              <div class="sb-fill sb-fill-neo" style="width: 100%" />
            </div>
            <span class="sb-bar-val sb-bar-val-neo">{{ row.neoRate }}</span>
          </div>

          <div class="sb-bar-line">
            <span class="sb-bar-name">Verilator</span>
            <div class="sb-track">
              <div
                class="sb-fill sb-fill-ver"
                :style="{ width: barWidth(row.verilatorMcyc, row.neoMcyc) }"
              />
            </div>
            <span class="sb-bar-val">{{ row.verilatorRate }}</span>
          </div>
        </div>
      </div>
    </div>

    <details class="sb-details">
      <summary class="sb-summary">View exact benchmark numbers &amp; methodology</summary>
      <div v-if="mode === 'multi'" class="sb-details-body">
        <div class="sb-table-wrap">
          <table class="sb-table">
            <thead>
              <tr>
                <th>Design</th>
                <th class="num">Verilator (8 P-cores)</th>
                <th class="num">neo-sim CPU (8 P-cores)</th>
                <th class="num">neo-sim GPU</th>
                <th class="num">vs Verilator</th>
                <th class="num">vs neo-sim CPU</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="row in multiRows" :key="row.design">
                <td>{{ row.design }}</td>
                <td class="num">{{ row.verilatorRate }}</td>
                <td class="num">{{ row.cpuRate }}</td>
                <td class="num">
                  <strong>{{ row.gpuRate }}</strong>
                  <span v-if="row.e2e" class="sb-e2e">{{ row.e2e.gpuRate }} e2e</span>
                </td>
                <td class="num sb-td-speedup">
                  {{ row.vsVerilator }}
                  <span v-if="row.e2e" class="sb-e2e">{{ row.e2e.vsVerilator }} e2e</span>
                </td>
                <td class="num">
                  {{ row.vsCpu }}
                  <span v-if="row.e2e" class="sb-e2e">{{ row.e2e.vsCpu }} e2e</span>
                </td>
              </tr>
            </tbody>
          </table>
        </div>
        <p class="sb-footnote">
          CPU and Verilator 5.020 baselines run 8 parallel single-threaded instances on the 8
          P-cores of an Intel Core i9-13900, maximizing aggregate throughput without intra-instance
          barrier overhead and excluding E-cores. GPU runs on an NVIDIA RTX 5080.
          <code>16-stage CORDIC sin/cos</code> sweeps all <code>2^31</code> (2.15 billion)
          fixed-point angles in <code>[-pi/2, pi/2)</code> on GPU in <code>15.2 ms</code>
          end-to-end (including PCIe result download, verified to <code>1.76e-5</code> max error
          and bit-for-bit against Verilator). The GPU only pays off with many instances: a single
          32-lane warp of <code>BOOM RISC-V SoC</code> runs at 0.34 Mcyc/s, no faster than
          Verilator on 1 P-core and well behind <code>neo-sim</code> on 1 P-core (0.81 Mcyc/s).
          The <code>DeepPipe16</code> GPU rate is measured with data already on the GPU; figures
          marked <em>e2e</em> include PCIe transfers, which dominate this memory-bound stream. Its
          CPU and Verilator 8 P-core baselines split the stream across 8 overlapped chunks. See the
          <a :href="withBase('/guide/simulation-and-testing#gpu-simulation-format-sim-gpu')">GPU simulation guide</a>
          for workflow and reproduction details.
        </p>
      </div>
      <div v-else-if="mode === 'build'" class="sb-details-body">
        <div class="sb-table-wrap">
          <table class="sb-table">
            <thead>
              <tr>
                <th>Design</th>
                <th class="num">Verilator (-j 1)</th>
                <th class="num">neo-sim CPU (-j 1)</th>
                <th class="num">neo-sim GPU (AOT)</th>
                <th class="num">neo-sim GPU (cold)</th>
                <th class="num">CPU speedup</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="row in buildRows" :key="row.design">
                <td>{{ row.design }}</td>
                <td class="num">{{ formatSec(row.verilatorBuildSec) }}</td>
                <td class="num"><strong>{{ formatSec(row.neoBuildSec) }}</strong></td>
                <td class="num">{{ formatSec(row.gpuBuildAotSec) }}</td>
                <td class="num"><strong>{{ formatSec(row.gpuBuildColdSec) }}</strong></td>
                <td class="num sb-td-speedup">{{ row.buildSpeedup }}</td>
              </tr>
            </tbody>
          </table>
        </div>
        <p class="sb-footnote">
          All build times reflect single-job (<code>-j 1</code>) compilation from Neo source to a
          runnable binary with <code>clang++-22 -O3</code> on an Intel Core i9-13900 against
          Verilator 5.020 (at <code>-j 8</code>, Verilator builds <code>BOOM RISC-V SoC</code> in
          6.86 s). <code>neo-sim GPU (AOT)</code> covers Neo GPU codegen, NVPTX compilation
          (<code>clang-22 --target=nvptx64-nvidia-cuda -march=sm_120</code>), and host driver
          compilation. The bars and <code>neo-sim GPU (cold)</code> column also include first-run
          CUDA driver PTX-to-SASS compilation (<code>cuModuleLoadDataEx</code> with
          <code>CUDA_CACHE_DISABLE=1</code>), which the driver caches on subsequent runs (0.001 to
          0.013 s). Testbenches that define <code>NEO_GPU_NO_DEFAULT_KERNELS</code> compile only
          their custom kernel (the <code>BOOM RISC-V SoC</code> harness: 21.8 s for PTX and 12.0 s
          for cold JIT, vs 22.2 s and 12.4 s above). See the
          <a :href="withBase('/guide/simulation-and-testing#gpu-simulation-format-sim-gpu')">GPU simulation guide</a>
          for details.
        </p>
      </div>
      <div v-else class="sb-details-body">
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
          Throughput measured on 1 P-core of an Intel Core i9-13900 against Verilator 5.020, both
          compiled with Clang 22 (<code>-O3 -std=c++20 -march=native -DNDEBUG</code>), and verified
          cycle-by-cycle against Icarus or Verilator. Out-of-order CPU rows replay the same
          instruction trace as the processor benchmarks (median of 9 rotating-order trials). Build
          times reflect single-job
          compilation (<code>-j 1</code>; Verilator builds <code>BOOM RISC-V SoC</code> in 6.86 s
          at <code>-j 8</code>). See the
          <a :href="withBase('/guide/processor#benchmark-simulation-speed')">processor benchmarks</a>
          for the full ROB 4–32 sweep and reproduction commands.
        </p>
      </div>
    </details>
  </div>
</template>

<style scoped>
.sb-card {
  --sb-cpu-bar: #4ea3ad;
  border: 1px solid var(--vp-c-divider);
  border-radius: 12px;
  overflow: hidden;
  background: var(--vp-c-bg-elv);
  box-shadow: var(--vp-shadow-1);
}

:global(.dark) .sb-card {
  --sb-cpu-bar: #2e727b;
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

.sb-swatch-neo {
  background: var(--vp-c-brand-1);
}

.sb-swatch-cpu {
  background: var(--sb-cpu-bar);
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
  grid-template-columns: 88px minmax(0, 1fr) 122px;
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

.sb-fill-neo {
  background: linear-gradient(90deg, var(--vp-c-brand-3), var(--vp-c-brand-1));
}

.sb-fill-cpu {
  background: var(--sb-cpu-bar);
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

  .sb-long {
    display: none;
  }

  .sb-legend {
    gap: 4px 12px;
    font-size: 12px;
  }

  .sb-bar-line {
    grid-template-columns: 78px minmax(0, 1fr) 108px;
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
    grid-template-columns: 72px minmax(0, 1fr) 98px;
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
