<script setup lang="ts">
import { onBeforeUnmount, ref } from 'vue'
import { withBase } from 'vitepress'
import HeroCode from './HeroCode.vue'
import BugShowcase from './BugShowcase.vue'
import OutputShowcase from './OutputShowcase.vue'
import SimBenchmarks from './SimBenchmarks.vue'
import NeoSimShowcase from './NeoSimShowcase.vue'

const cliSnippet = `curl -fsSL https://raw.githubusercontent.com/nklayman/neo/main/install.sh | sh
neo init my-project && cd my-project
neo check && neo build`

const copiedCli = ref(false)
let copyTimer: ReturnType<typeof setTimeout> | undefined

async function copyCli(): Promise<void> {
  try {
    await navigator.clipboard.writeText(cliSnippet)
    copiedCli.value = true
    clearTimeout(copyTimer)
    copyTimer = setTimeout(() => {
      copiedCli.value = false
    }, 1500)
  } catch {
    // Clipboard unavailable
  }
}

onBeforeUnmount(() => clearTimeout(copyTimer))
</script>

<template>
  <div class="nh-page">
    <!-- Band 1: Hero -->
    <section class="nh-band nh-hero">
      <svg
        class="nh-hero-wire-bg"
        viewBox="0 0 800 520"
        fill="none"
        aria-hidden="true"
      >
        <path
          d="M520 40 H600 V150 L690 240 H780"
          stroke="currentColor"
          stroke-width="2"
          stroke-linecap="round"
          stroke-linejoin="round"
        />
        <path
          d="M440 380 H560 L640 300 V180 H760"
          stroke="currentColor"
          stroke-width="1.5"
          stroke-linecap="round"
          stroke-linejoin="round"
        />
        <circle cx="600" cy="150" r="4" stroke="currentColor" stroke-width="2" />
        <circle cx="690" cy="240" r="4" stroke="currentColor" stroke-width="2" />
        <circle cx="560" cy="380" r="3.5" stroke="currentColor" stroke-width="1.5" />
      </svg>

      <div class="nh-container nh-hero-grid">
        <div class="nh-hero-copy">
          <div class="nh-hero-brand">
            <img
              class="nh-hero-logo"
              :src="withBase('/logo.svg')"
              alt=""
              aria-hidden="true"
              width="54"
              height="54"
            />
            <h1 class="nh-hero-name">Neo</h1>
          </div>

          <p class="nh-hero-tagline">A modern HDL for building hardware you can trust</p>

          <p class="nh-hero-lead">
            Neo checks pipeline timing, clock domains, resets, and parameterized modules across
            every valid configuration as you type, then compiles to readable SystemVerilog, FIRRTL,
            or a native C++20 simulator.
          </p>

          <div class="nh-hero-actions">
            <a class="nh-btn nh-btn-brand" :href="withBase('/guide/')">Get started</a>
            <a class="nh-btn nh-btn-alt" :href="withBase('/playground')">Try Playground</a>
          </div>

          <div class="nh-hero-links">
            <a :href="withBase('/language-reference/')">Language Reference</a>
            <span class="nh-dot" aria-hidden="true">·</span>
            <a :href="withBase('/guide/comparison')">Compare with other HDLs</a>
            <span class="nh-dot" aria-hidden="true">·</span>
            <a href="https://github.com/nklayman/neo" target="_blank" rel="noreferrer">GitHub</a>
          </div>
        </div>

        <div class="nh-hero-media">
          <HeroCode />
        </div>
      </div>
    </section>

    <!-- Band 2: Core Pillars -->
    <section class="nh-band nh-band--tinted">
      <div class="nh-container">
        <div class="nh-head">
          <p class="nh-eyebrow">Why Neo</p>
          <h2 class="nh-title">One language from typed RTL to fast simulation</h2>
          <p class="nh-lead">
            Write parameterized hardware with real types, prove structural invariants across every
            configuration, and compile straight to readable RTL or a native C++20 simulator.
          </p>
        </div>

        <div class="nh-pillars">
          <a class="nh-pillar" :href="withBase('/guide/parameterization')">
            <div class="nh-pillar-icon" aria-hidden="true">
              <svg xmlns="http://www.w3.org/2000/svg" width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">
                <path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z" />
                <path d="m9 12 2 2 4-4" />
              </svg>
            </div>
            <h3 class="nh-pillar-title">Symbolic static checking</h3>
            <p class="nh-pillar-desc">
              Verify generate loops, bit widths, resets, and ready/valid handshakes once for every
              valid parameter value with Z3, not just the configurations you test.
            </p>
            <span class="nh-pillar-link">Parameterization &amp; checks →</span>
          </a>

          <a class="nh-pillar" :href="withBase('/guide/modules')">
            <div class="nh-pillar-icon" aria-hidden="true">
              <svg xmlns="http://www.w3.org/2000/svg" width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">
                <polygon points="12 2 2 7 12 12 22 7 12 2" />
                <polyline points="2 12 12 17 22 12" />
                <polyline points="2 17 12 22 22 17" />
              </svg>
            </div>
            <h3 class="nh-pillar-title">Expressive hardware types</h3>
            <p class="nh-pillar-desc">
              Pass types as parameters, encode cycle timing (<code>t + n</code>) and clock domains
              in signal types, and build generic structs, enums, and tagged unions.
            </p>
            <span class="nh-pillar-link">Modules, timing &amp; types →</span>
          </a>

          <a class="nh-pillar" :href="withBase('/guide/simulation-and-testing')">
            <div class="nh-pillar-icon" aria-hidden="true">
              <svg xmlns="http://www.w3.org/2000/svg" width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">
                <polygon points="13 2 3 14 12 14 11 22 21 10 12 10 13 2" />
              </svg>
            </div>
            <h3 class="nh-pillar-title">Fast native C++20 simulation</h3>
            <p class="nh-pillar-desc">
              Emit standalone C++20 headers that outperform Verilator, write typed unit tests in
              Rust, and inspect decoded waveforms in VS Code.
            </p>
            <span class="nh-pillar-link">Simulation &amp; testing →</span>
          </a>
        </div>
      </div>
    </section>

    <!-- Band 3: Compiler Proof -->
    <section class="nh-band">
      <div class="nh-container">
        <div class="nh-head">
          <p class="nh-eyebrow">Static validation</p>
          <h2 class="nh-title">Bugs Neo catches before you simulate</h2>
          <p class="nh-lead">
            Inspect real compiler output across four classic RTL failure modes, or open any snippet
            directly in the browser playground.
          </p>
        </div>

        <BugShowcase />
      </div>
    </section>

    <!-- Band 4: Readable Generated Output -->
    <section class="nh-band nh-band--tinted">
      <div class="nh-container">
        <div class="nh-head">
          <p class="nh-eyebrow">Clean compilation</p>
          <h2 class="nh-title">One source, readable output</h2>
          <p class="nh-lead">
            No unreadable netlists or tool lock-in. Neo preserves module hierarchy, reset policies,
            and signal names in generated SystemVerilog and FIRRTL.
          </p>
        </div>

        <OutputShowcase />
      </div>
    </section>

    <!-- Band 5: Native Simulation & Doom Spotlight -->
    <section class="nh-band">
      <div class="nh-container">
        <div class="nh-head">
          <p class="nh-eyebrow">Native simulation</p>
          <h2 class="nh-title">Fast native simulation</h2>
          <p class="nh-lead">
            Because Neo knows every clock domain, reset policy, array layout, and pipeline stage at
            compile time, its built-in simulator (<code>neo-sim</code>) compiles designs directly to
            standalone C++20 headers, avoiding Verilator’s multi-pass settle loops and
            bit-flattening overhead.
            <a class="nh-inline-link" :href="withBase('/guide/simulation-and-testing')">
              Read the simulation and testing guide →
            </a>
          </p>
        </div>

        <div class="nh-kpis">
          <div class="nh-kpi">
            <div class="nh-kpi-metric">10×–49× faster</div>
            <p class="nh-kpi-text">
              than Verilator on Neo’s out-of-order CPU (4–32 reorder-buffer slots, Clang 22).
            </p>
          </div>
          <div class="nh-kpi">
            <div class="nh-kpi-metric">Up to 60× faster</div>
            <p class="nh-kpi-text">
              on pipelines by fusing stages, vectorizing batches with AVX2, and skipping idle cycles
              when valid bits are low.
            </p>
          </div>
          <div class="nh-kpi">
            <div class="nh-kpi-metric">5×–58× shorter builds</div>
            <p class="nh-kpi-text">
              with compact standalone C++20 headers that build in under a second and match Verilator
              bit-for-bit.
            </p>
          </div>
        </div>

        <SimBenchmarks />

        <div class="nh-doom">
          <div class="nh-doom-copy">
            <h3 class="nh-doom-title">Play Doom live on Neo RTL in your browser</h3>
            <p class="nh-doom-body">
              Watch Neo’s synthesizable RISC-V (RV32IM) out-of-order CPU run real Doom in parallel
              Web Workers, comparing <code>neo-sim</code> (~25 KB WASM) side by side against
              Verilator (~132 KB WASM).
            </p>
            <div class="nh-doom-actions">
              <a class="nh-btn nh-btn-brand" :href="withBase('/doom')">Launch Doom Demo</a>
              <a class="nh-doom-arch" :href="withBase('/guide/riscv-cpu')">
                RV32IM CPU architecture →
              </a>
            </div>
          </div>

          <a class="nh-doom-media" :href="withBase('/doom')">
            <div class="nh-doom-frame">
              <img
                class="nh-doom-img"
                :src="withBase('/doom-preview.png')"
                alt="Side-by-side browser capture of neo-sim running Freedoom on Neo's RV32IM CPU while Verilator boots"
                width="1260"
                height="505"
                loading="lazy"
              />
              <span class="nh-doom-play">Launch live demo ↗</span>
            </div>
            <span class="nh-doom-caption">
              Real browser capture: <code>neo-sim</code> running Freedoom (open-source Doom) at
              20.6 Mcyc/s while Verilator boots.
            </span>
          </a>
        </div>
      </div>
    </section>

    <!-- Band 6: Typed Waveforms -->
    <section class="nh-band nh-band--tinted">
      <div class="nh-container">
        <div class="nh-head">
          <p class="nh-eyebrow">Waveforms &amp; Rust tests</p>
          <h2 class="nh-title">Inspect typed waveforms, not raw bitstrings</h2>
          <p class="nh-lead">
            Click any cycle below to inspect decoded structs, enums, tagged unions, and inline
            source values just as they appear in Neo’s VS Code extension.
          </p>
        </div>

        <div class="neo-wide nh-wave">
          <NeoSimShowcase compact />
        </div>
      </div>
    </section>

    <!-- Band 7: Quick-Start CTA -->
    <section class="nh-band nh-band--compact">
      <div class="nh-container">
        <div class="nh-quickstart">
          <div class="nh-qs-copy">
            <p class="nh-eyebrow">Get started</p>
            <h2 class="nh-title">Build hardware you can trust</h2>
            <p class="nh-qs-lead">
              Try Neo directly in your browser with zero setup, or install the prebuilt CLI and
              language server with one command.
            </p>
            <div class="nh-hero-actions">
              <a class="nh-btn nh-btn-brand" :href="withBase('/playground')">Open Playground</a>
              <a class="nh-btn nh-btn-alt" :href="withBase('/guide/')">Read the Guide</a>
            </div>
            <p class="nh-qs-note">
              <a :href="withBase('/guide/installation')">Installation &amp; prerequisites →</a>
            </p>
          </div>

          <div class="nh-terminal">
            <div class="nh-term-head">
              <div class="nh-term-dots" aria-hidden="true">
                <span />
                <span />
                <span />
              </div>
              <span class="nh-term-title">Quick start</span>
              <button type="button" class="nh-term-copy" @click="copyCli">
                {{ copiedCli ? 'Copied' : 'Copy' }}
              </button>
            </div>
            <pre class="nh-term-pre"><code>{{ cliSnippet }}</code></pre>
          </div>
        </div>
      </div>
    </section>

    <!-- Structured Multi-Column Footer -->
    <footer class="nh-footer">
      <div class="nh-container nh-footer-grid">
        <div class="nh-footer-brand">
          <a class="nh-footer-logo-link" :href="withBase('/')">
            <img
              class="nh-footer-logo"
              :src="withBase('/logo.svg')"
              alt=""
              aria-hidden="true"
              width="28"
              height="28"
            />
            <span>Neo HDL</span>
          </a>
          <p class="nh-footer-tag">
            A statically-checked HDL for cycle-accurate timing, safe clock domains, readable RTL,
            and fast native simulation.
          </p>
        </div>

        <div class="nh-footer-cols">
          <div class="nh-footer-col">
            <p class="nh-footer-heading">Learn</p>
            <ul>
              <li><a :href="withBase('/guide/')">Introduction</a></li>
              <li><a :href="withBase('/guide/installation')">Installation &amp; CLI</a></li>
              <li><a :href="withBase('/guide/modules')">Modules &amp; Types</a></li>
              <li><a :href="withBase('/guide/timing-and-clocks')">Timing &amp; Clock Domains</a></li>
              <li><a :href="withBase('/guide/simulation-and-testing')">Simulation &amp; Testing</a></li>
            </ul>
          </div>

          <div class="nh-footer-col">
            <p class="nh-footer-heading">Reference</p>
            <ul>
              <li><a :href="withBase('/language-reference/')">Overview</a></li>
              <li><a :href="withBase('/language-reference/type-system')">Type System</a></li>
              <li><a :href="withBase('/language-reference/registers-and-resets')">Registers &amp; Resets</a></li>
              <li><a :href="withBase('/language-reference/verification')">Static Validation</a></li>
              <li><a :href="withBase('/language-reference/code-generation')">Code Generation</a></li>
            </ul>
          </div>

          <div class="nh-footer-col">
            <p class="nh-footer-heading">Interactive</p>
            <ul>
              <li><a :href="withBase('/playground')">Browser Playground</a></li>
              <li><a :href="withBase('/doom')">RV32IM Doom Demo</a></li>
              <li><a :href="withBase('/guide/processor')">Out-of-Order Processor</a></li>
              <li><a :href="withBase('/guide/riscv-cpu')">RV32IM CPU Guide</a></li>
            </ul>
          </div>

          <div class="nh-footer-col">
            <p class="nh-footer-heading">Project</p>
            <ul>
              <li><a :href="withBase('/guide/comparison')">Comparison With Other HDLs</a></li>
              <li><a :href="withBase('/guide/projects-and-imports')">Projects &amp; Imports</a></li>
              <li>
                <a href="https://github.com/nklayman/neo" target="_blank" rel="noreferrer">
                  GitHub Repository
                </a>
              </li>
            </ul>
          </div>
        </div>
      </div>
    </footer>
  </div>
</template>

<style scoped>
.nh-page {
  overflow-x: clip;
  color: var(--vp-c-text-1);
}

.nh-container {
  max-width: 1280px;
  margin: 0 auto;
  padding-inline: 24px;
}

.nh-band {
  position: relative;
  padding-block: 56px;
  background: var(--vp-c-bg);
  border-top: 1px solid var(--vp-c-divider);
}

.nh-band:first-child {
  border-top: 0;
}

.nh-band--tinted {
  background: var(--neo-band-tinted);
}

.nh-band--compact {
  padding-block: 56px;
}

.nh-head {
  margin-bottom: 28px;
}

.nh-eyebrow {
  margin: 0 0 8px;
  font-size: 12px;
  font-weight: 700;
  letter-spacing: 0.08em;
  text-transform: uppercase;
  line-height: 1.4;
  color: var(--vp-c-brand-1);
}

.nh-title {
  margin: 0;
  font-family: var(--neo-font-display, var(--vp-font-family-base));
  font-size: 26px;
  font-weight: 700;
  line-height: 1.18;
  letter-spacing: -0.025em;
  color: var(--vp-c-text-1);
}

.nh-lead {
  margin: 12px 0 0;
  max-width: 64ch;
  font-size: 15.5px;
  line-height: 1.65;
  color: var(--vp-c-text-2);
}

.nh-lead code,
.nh-kpi-text code,
.nh-doom-body code,
.nh-doom-caption code,
.nh-pillar-desc code {
  padding: 1px 5px;
  border-radius: 4px;
  background: var(--vp-code-bg);
  font-family: var(--vp-font-family-mono);
  font-size: 0.875em;
  color: var(--vp-code-color);
}

.nh-inline-link {
  font-weight: 500;
  color: var(--vp-c-brand-1);
  text-decoration: underline;
  text-underline-offset: 2px;
}

/* Hero */
.nh-hero {
  position: relative;
  overflow: hidden;
  padding-block: 22px 44px;
  background:
    radial-gradient(ellipse 75% 65% at 74% 16%, var(--neo-hero-glow), transparent 72%),
    var(--vp-c-bg);
}

.nh-hero-wire-bg {
  position: absolute;
  top: 0;
  right: max(-120px, calc(50% - 760px));
  width: 780px;
  height: auto;
  color: var(--vp-c-brand-1);
  opacity: 0.07;
  pointer-events: none;
}

.dark .nh-hero-wire-bg {
  opacity: 0.1;
}

.nh-hero-grid {
  position: relative;
  display: grid;
  grid-template-columns: minmax(0, 1fr);
  gap: 20px;
}

.nh-hero-copy,
.nh-hero-media {
  min-width: 0;
}

.nh-hero-brand {
  display: flex;
  align-items: center;
  gap: 14px;
}

.nh-hero-logo {
  flex: none;
  width: 38px;
  height: 38px;
  border-radius: 23.5%;
  box-shadow: var(--vp-shadow-2);
}

.nh-hero-name {
  margin: 0;
  font-family: var(--neo-font-display, var(--vp-font-family-base));
  font-size: 40px;
  font-weight: 700;
  line-height: 1.05;
  letter-spacing: -0.03em;
  width: fit-content;
  color: var(--vp-home-hero-name-color);
  background: var(--vp-home-hero-name-background);
  -webkit-background-clip: text;
  background-clip: text;
  -webkit-text-fill-color: var(--vp-home-hero-name-color);
}

.nh-hero-tagline {
  margin: 12px 0 0;
  max-width: 20em;
  font-family: var(--neo-font-display, var(--vp-font-family-base));
  font-size: 22px;
  font-weight: 600;
  line-height: 1.25;
  letter-spacing: -0.02em;
  color: var(--vp-c-text-1);
  text-wrap: balance;
}

.nh-hero-lead {
  margin: 10px 0 0;
  max-width: 54ch;
  font-size: 14.5px;
  line-height: 1.55;
  color: var(--vp-c-text-2);
}

.nh-hero-actions {
  display: flex;
  flex-wrap: wrap;
  gap: 10px;
  margin-top: 16px;
}

.nh-btn {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  padding: 9px 20px;
  border: 1px solid transparent;
  border-radius: 20px;
  font-size: 14px;
  font-weight: 600;
  text-decoration: none;
  white-space: nowrap;
  transition: background-color 0.2s ease, border-color 0.2s ease, color 0.2s ease;
}

.nh-btn-brand {
  border-color: var(--vp-button-brand-border);
  background: var(--vp-button-brand-bg);
  color: var(--vp-button-brand-text);
}

.nh-btn-brand:hover {
  border-color: var(--vp-button-brand-hover-border);
  background: var(--vp-button-brand-hover-bg);
  color: var(--vp-button-brand-hover-text);
}

.nh-btn-alt {
  border-color: var(--vp-c-divider);
  background: var(--vp-c-bg-soft);
  color: var(--vp-c-text-1);
}

.nh-btn-alt:hover {
  border-color: var(--vp-c-brand-1);
  color: var(--vp-c-brand-1);
}

.nh-hero-links {
  display: none;
  flex-wrap: wrap;
  align-items: center;
  gap: 8px 10px;
  margin-top: 16px;
  font-size: 13.5px;
  color: var(--vp-c-text-2);
}

.nh-hero-links a {
  font-weight: 500;
  color: var(--vp-c-text-2);
  text-decoration: none;
  transition: color 0.15s ease;
}

.nh-hero-links a:hover {
  color: var(--vp-c-brand-1);
}

.nh-dot {
  color: var(--vp-c-text-3);
}

/* Pillars */
.nh-pillars {
  display: grid;
  grid-template-columns: minmax(0, 1fr);
  gap: 16px;
}

.nh-pillar {
  display: flex;
  flex-direction: column;
  padding: 22px;
  border: 1px solid var(--vp-c-divider);
  border-radius: 12px;
  background: var(--vp-c-bg-elv);
  text-decoration: none;
  color: inherit;
  transition: border-color 0.2s ease, box-shadow 0.2s ease, transform 0.2s ease;
}

.nh-pillar:hover {
  border-color: var(--vp-c-brand-1);
  box-shadow: var(--vp-shadow-2);
  transform: translateY(-2px);
}

.nh-pillar:focus-visible,
.nh-doom-media:focus-visible,
.nh-btn:focus-visible,
.nh-term-copy:focus-visible {
  outline: 2px solid var(--vp-c-brand-1);
  outline-offset: 2px;
}

.nh-pillar-icon {
  display: flex;
  align-items: center;
  justify-content: center;
  width: 38px;
  height: 38px;
  margin-bottom: 14px;
  border-radius: 8px;
  background: var(--vp-c-brand-soft);
  color: var(--vp-c-brand-1);
}

.nh-pillar-title {
  margin: 0;
  font-family: var(--neo-font-display, var(--vp-font-family-base));
  font-size: 17px;
  font-weight: 600;
  line-height: 1.35;
  color: var(--vp-c-text-1);
  transition: color 0.2s ease;
}

.nh-pillar:hover .nh-pillar-title {
  color: var(--vp-c-brand-1);
}

.nh-pillar-desc {
  flex: 1;
  margin: 8px 0 0;
  font-size: 14px;
  line-height: 1.6;
  color: var(--vp-c-text-2);
}

.nh-pillar-link {
  margin-top: 14px;
  font-size: 13.5px;
  font-weight: 500;
  color: var(--vp-c-brand-1);
}

/* Simulation KPIs */
.nh-kpis {
  display: grid;
  grid-template-columns: minmax(0, 1fr);
  gap: 14px;
  margin-bottom: 22px;
}

.nh-kpi {
  min-width: 0;
  padding: 18px 20px;
  border: 1px solid var(--vp-c-divider);
  border-radius: 12px;
  background: var(--vp-c-bg-soft);
}

.nh-kpi-metric {
  font-family: var(--neo-font-display, var(--vp-font-family-base));
  font-size: 24px;
  font-weight: 700;
  line-height: 1.2;
  letter-spacing: -0.02em;
  font-variant-numeric: tabular-nums;
  color: var(--vp-c-brand-1);
}

.nh-kpi-text {
  margin: 6px 0 0;
  font-size: 14px;
  line-height: 1.55;
  color: var(--vp-c-text-2);
}

/* Doom media spotlight */
.nh-doom {
  display: grid;
  grid-template-columns: minmax(0, 1fr);
  gap: 20px 32px;
  align-items: center;
  margin-top: 28px;
  padding: 22px;
  border: 1px solid var(--vp-c-divider);
  border-left: 4px solid var(--vp-c-brand-1);
  border-radius: 12px;
  background: linear-gradient(135deg, var(--neo-doom-tint) 0%, var(--vp-c-bg-elv) 58%);
  box-shadow: var(--vp-shadow-1);
}

.nh-doom-copy,
.nh-doom-media {
  min-width: 0;
}

.nh-doom-title {
  margin: 0;
  font-family: var(--neo-font-display, var(--vp-font-family-base));
  font-size: 20px;
  font-weight: 600;
  line-height: 1.3;
  letter-spacing: -0.015em;
  color: var(--vp-c-text-1);
}

.nh-doom-body {
  margin: 10px 0 0;
  font-size: 14.5px;
  line-height: 1.6;
  color: var(--vp-c-text-2);
}

.nh-doom-actions {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 12px 18px;
  margin-top: 18px;
}

.nh-doom-arch {
  font-size: 14px;
  font-weight: 500;
  color: var(--vp-c-brand-1);
  text-decoration: none;
}

.nh-doom-arch:hover {
  text-decoration: underline;
  text-underline-offset: 3px;
}

.nh-doom-media {
  display: flex;
  flex-direction: column;
  gap: 8px;
  text-decoration: none;
  color: inherit;
}

.nh-doom-frame {
  position: relative;
  overflow: hidden;
  border: 1px solid var(--vp-c-divider);
  border-radius: 10px;
  background: #111317;
  box-shadow: var(--vp-shadow-2);
}

.nh-doom-img {
  display: block;
  width: 100%;
  height: auto;
  transition: transform 0.25s ease;
}

.nh-doom-media:hover .nh-doom-img {
  transform: scale(1.015);
}

.nh-doom-play {
  position: absolute;
  right: 10px;
  bottom: 10px;
  padding: 4px 10px;
  border: 1px solid rgba(255, 255, 255, 0.22);
  border-radius: 999px;
  background: rgba(17, 19, 23, 0.85);
  font-size: 12px;
  font-weight: 600;
  color: #ffffff;
  backdrop-filter: blur(6px);
}

.nh-doom-media:hover .nh-doom-play {
  border-color: var(--vp-c-brand-1);
  color: #8ee6ee;
}

.nh-doom-caption {
  font-size: 12.5px;
  line-height: 1.45;
  color: var(--vp-c-text-2);
}

/* Quick-start CTA */
.nh-quickstart {
  display: grid;
  grid-template-columns: minmax(0, 1fr);
  gap: 24px 40px;
  align-items: center;
  padding: 26px;
  border: 1px solid var(--vp-c-divider);
  border-radius: 14px;
  background: var(--vp-c-bg-soft);
}

.nh-qs-copy,
.nh-terminal {
  min-width: 0;
}

.nh-qs-lead {
  margin: 10px 0 0;
  max-width: 50ch;
  font-size: 15px;
  line-height: 1.6;
  color: var(--vp-c-text-2);
}

.nh-qs-note {
  margin: 14px 0 0;
  font-size: 14px;
}

.nh-qs-note a {
  font-weight: 500;
  color: var(--vp-c-brand-1);
  text-decoration: none;
}

.nh-qs-note a:hover {
  text-decoration: underline;
  text-underline-offset: 3px;
}

.nh-terminal {
  border: 1px solid var(--vp-c-divider);
  border-radius: 10px;
  overflow: hidden;
  background: var(--vp-code-block-bg);
  box-shadow: var(--vp-shadow-1);
}

.nh-term-head {
  display: flex;
  align-items: center;
  gap: 10px;
  padding: 8px 14px;
  border-bottom: 1px solid var(--vp-c-divider);
  background: var(--vp-c-bg-elv);
}

.nh-term-dots {
  display: flex;
  gap: 6px;
}

.nh-term-dots span {
  width: 9px;
  height: 9px;
  border-radius: 50%;
  background: var(--vp-c-divider);
}

.nh-term-title {
  flex: 1;
  font-family: var(--vp-font-family-mono);
  font-size: 12px;
  color: var(--vp-c-text-2);
}

.nh-term-copy {
  padding: 2px 10px;
  border: 1px solid var(--vp-c-border);
  border-radius: 6px;
  background: var(--vp-c-bg);
  font-size: 12px;
  font-weight: 500;
  color: var(--vp-c-text-1);
  cursor: pointer;
}

.nh-term-copy:hover {
  border-color: var(--vp-c-brand-1);
  color: var(--vp-c-brand-1);
}

.nh-term-pre {
  margin: 0;
  padding: 14px 16px;
  overflow-x: auto;
  font-family: var(--vp-font-family-mono);
  font-size: 12.5px;
  line-height: 1.65;
  color: var(--vp-c-text-1);
}

/* Multi-column Footer */
.nh-footer {
  border-top: 1px solid var(--vp-c-divider);
  background: var(--neo-band-tinted);
  padding-block: 48px 56px;
}

.nh-footer-grid {
  display: grid;
  grid-template-columns: minmax(0, 1fr);
  gap: 32px 48px;
}

.nh-footer-logo-link {
  display: inline-flex;
  align-items: center;
  gap: 10px;
  font-family: var(--neo-font-display, var(--vp-font-family-base));
  font-size: 16px;
  font-weight: 700;
  color: var(--vp-c-text-1);
  text-decoration: none;
}

.nh-footer-logo {
  border-radius: 23.5%;
}

.nh-footer-tag {
  margin: 12px 0 0;
  max-width: 32ch;
  font-size: 13.5px;
  line-height: 1.6;
  color: var(--vp-c-text-2);
}

.nh-footer-cols {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: 24px 20px;
}

.nh-footer-heading {
  margin: 0 0 10px;
  font-size: 12px;
  font-weight: 700;
  letter-spacing: 0.06em;
  text-transform: uppercase;
  color: var(--vp-c-text-1);
}

.nh-footer-col ul {
  margin: 0;
  padding: 0;
  list-style: none;
}

.nh-footer-col li + li {
  margin-top: 7px;
}

.nh-footer-col a {
  font-size: 13.5px;
  line-height: 1.5;
  color: var(--vp-c-text-2);
  text-decoration: none;
  transition: color 0.15s ease;
}

.nh-footer-col a:hover {
  color: var(--vp-c-brand-1);
}

@media (min-width: 640px) {
  .nh-container {
    padding-inline: 48px;
  }

  .nh-band {
    padding-block: 68px;
  }

  .nh-hero {
    padding-block: 56px 68px;
  }

  .nh-hero-brand {
    gap: 16px;
  }

  .nh-hero-logo {
    width: 48px;
    height: 48px;
  }

  .nh-hero-name {
    font-size: 52px;
  }

  .nh-hero-tagline {
    font-size: 26px;
  }

  .nh-hero-lead {
    margin-top: 14px;
    font-size: 16px;
    line-height: 1.6;
  }

  .nh-hero-actions {
    gap: 12px;
    margin-top: 22px;
  }

  .nh-hero-links {
    display: flex;
  }

  .nh-head {
    margin-bottom: 34px;
  }

  .nh-lead {
    font-size: 16.5px;
  }

  .nh-kpis {
    grid-template-columns: repeat(3, minmax(0, 1fr));
    gap: 18px;
  }

  .nh-footer-cols {
    grid-template-columns: repeat(4, minmax(0, 1fr));
  }
}

@media (min-width: 768px) {
  .nh-title {
    font-size: 32px;
  }

  .nh-pillars {
    grid-template-columns: repeat(3, minmax(0, 1fr));
    gap: 20px;
  }
}

@media (min-width: 960px) {
  .nh-container {
    padding-inline: 64px;
  }

  .nh-band {
    padding-block: 76px;
  }

  .nh-hero {
    padding-block: 72px 76px;
  }

  .nh-hero-grid {
    grid-template-columns: minmax(0, 1fr) minmax(0, 1.08fr);
    gap: 48px;
    align-items: center;
  }

  .nh-hero-logo {
    width: 54px;
    height: 54px;
  }

  .nh-hero-name {
    font-size: 60px;
  }

  .nh-hero-tagline {
    font-size: 30px;
  }

  .nh-doom {
    grid-template-columns: minmax(0, 5fr) minmax(0, 7fr);
    padding: 28px;
  }

  .nh-quickstart {
    grid-template-columns: minmax(0, 1fr) minmax(0, 1.15fr);
    padding: 32px;
  }

  .nh-footer-grid {
    grid-template-columns: minmax(0, 1.1fr) minmax(0, 2.5fr);
  }
}

@media (prefers-reduced-motion: reduce) {
  .nh-pillar:hover,
  .nh-doom-media:hover .nh-doom-img {
    transform: none;
  }
}
</style>
