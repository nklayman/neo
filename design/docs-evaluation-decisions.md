# Documentation & Homepage Evaluation Decisions

**Date:** 2026-12-16  
**Scope:** Evaluation and restructuring of `docs/`, interactive VitePress components, `readme.md`, and `vscode-extension/README.md`.

## Methodology

1. **Codebase & Compiler Audit**: Audited the VitePress documentation, homepage, interactive playground, Doom demo, `readme.md`, and `vscode-extension/README.md` directly against `crates/neo-cli`, `crates/neo-syntax`, `crates/neo-check`, `crates/neo-ir`, `crates/neo-sim`, `crates/neo-test`, `crates/neo-lsp`, `crates/neo-wasm`, `examples/`, and `scripts/`, compiling docs examples with `target/release/neo check`.
2. **Decision Calibration (`gemini-decision-2`)**: Evaluated subjective structural, UX, and information-architecture trade-offs using calibrated probabilities from `gemini-decision-2`. Any architectural or editorial choice with calibrated confidence below `0.80` was applied using the highest-probability option and recorded below with rationale and exact reversal instructions so the project owner can adjust easily without interrupting the workflow.

---

## Unconfident / Subjective Decisions (Confidence < 0.80)

### D1. Moving the Monaco Playground off `/` onto a dedicated `/playground` page

- **Applied:** Removed `<NeoPlayground>` from the homepage `home-features-after` slot in `docs/.vitepress/theme/index.mts`, created `docs/playground.md` (`/playground`, added to the top navbar), and pointed the Hero secondary CTA (`Try Playground`) to `/playground`.
- **Calibrated Confidence / Probabilities:**
  - Dedicated `/playground` page only: **0.737** (and adding a dedicated `/playground` route: **0.791**)
  - Embed on both `/` and `/playground`: **0.225**
  - Homepage only: **0.037**
- **Rationale:** The homepage Hero already features an interactive two-tab live-fix widget (`HeroCode.vue`), and the Simulation section already embeds the interactive VS Code waveform viewer (`NeoSimShowcase.vue`). Deferring Monaco Editor (~multi-bundle editor JS + WASM UI) to `/playground` keeps the homepage lighter, prevents scrolling past a full editor before seeing the compiler-error proof and simulation benchmarks, and gives the playground full viewport height (`clamp(480px, calc(100vh - 260px), 760px)`).
- **Alternatives & How to Reverse:** If an inline playground directly on `/` is preferred, re-add `'home-features-after': () => h(NeoPlayground)` in `docs/.vitepress/theme/index.mts`, point the Hero secondary CTA back to `#neo-playground-heading`, and optionally keep or delete `docs/playground.md`.

### D2. Keeping two top-level doc sections (`Guide` + `Language Reference`) vs. adding a third `Simulation & Tooling` tab

- **Applied:** Kept `Guide` and `Language Reference` as the two top-level doc trees in `docs/.vitepress/config.mts`, and reorganized the Guide sidebar into four sequential groups: **Getting Started**, **Language Guide**, **Simulation & Testing**, and **Case Studies & Benchmarks**.
- **Calibrated Confidence / Probabilities:**
  - Keep two top-level doc trees, rebalanced into clear sidebar groups: **0.580**
  - Split into three top-level nav sections (`Guide`, `Tooling & Simulation`, `Reference`): **0.336**
  - Merge Guide and Language Reference into one tree: **0.084**
- **Rationale:** Currently `Simulation, Waveforms & Rust Testing`, `Installation & CLI`, and the two CPU case studies only comprise 4–5 pages; promoting Tooling/Simulation to its own top-level nav section would create a thin sidebar while keeping the top navbar clean with 4 links (`Guide`, `Language Reference`, `Playground`, `Doom Demo`).
- **Alternatives & How to Reverse:** If simulation/CLI/VS Code tooling grows into multiple standalone chapters (`neo-sim` internals, `neo-test` API, `.neowave` schema, VS Code debugger), split `/simulation/` into its own top-level `nav` and `sidebar` entry in `docs/.vitepress/config.mts`.

### D3. Separate `/guide/riscv-cpu` page vs. combining both CPUs into `/guide/processor`

- **Applied:** Kept `docs/guide/processor.md` focused on `examples/advanced/processor` (the custom-ISA out-of-order CPU with ROB 4–32 benchmarks and Icarus verification, removing duplicated bit/array/mask reference tables) and created a dedicated `docs/guide/riscv-cpu.md` page for `examples/advanced/riscv_cpu` (the RV32IM out-of-order CPU powering the live Doom demo).
- **Calibrated Confidence / Probabilities:**
  - Separate `/guide/riscv-cpu` page: **0.482**
  - Combine both CPUs into an expanded `/guide/processor` page: **0.422**
  - Document RV32IM CPU only on `/doom`: **0.096**
- **Rationale:** This was the closest split (`0.48` vs `0.42`). Keeping them separate preserves the focused benchmark/verification walkthrough of `examples/advanced/processor` (~2,400 words even after cleanup) while giving `examples/advanced/riscv_cpu` (`AgeArbiter`, `Decode`, BHT/RAS/iBTB, state-only memory bus, `TopSim::run()` Doom harness) clear visibility without creating a 4,000+ word mega-page.
- **Alternatives & How to Reverse:** Merge the architecture and file table from `docs/guide/riscv-cpu.md` into `docs/guide/processor.md`, remove the `RV32IM CPU & Doom` item from `docs/.vitepress/config.mts`, and update links in `docs/index.md` and `readme.md` to `/guide/processor#rv32im-cpu`.

### D4. Two Hero CTA buttons vs. three Hero CTA buttons including Doom

- **Applied:** Kept two Hero CTA buttons (`Get started` → `/guide/` and `Try Playground` → `/playground`) and featured the live RV32IM Doom demo prominently via a dedicated spotlight callout (`.neo-doom-callout`) inside the Simulation section on `/` (plus the top navbar link `Doom Demo`).
- **Calibrated Confidence / Probabilities:**
  - Two Hero CTA buttons (`Get started`, `Try Playground`): **0.662**
  - Three Hero CTA buttons (`Get started`, `Playground`, `Live Doom Demo`): **0.338**
- **Rationale:** Two buttons preserve clean visual hierarchy in VitePress's side-by-side Hero alongside `HeroCode.vue`, while the spotlight callout places Doom directly next to the `neo-sim` vs Verilator throughput numbers that explain why it matters.
- **Alternatives & How to Reverse:** Add a third action `{ theme: 'alt', text: 'Live Doom Demo', link: '/doom' }` under `hero.actions` in `docs/index.md`.

### D5. Homepage section order & keeping all 4 "Bugs Neo catches" examples visible

- **Applied:** Ordered the homepage as **Hero → Features → Bugs Neo catches (4 rows) → Fast native simulation & Doom callout → Typed waveform viewer → Explore Neo**. Kept all 4 static bug rows (`BankSwizzle`, `SkidBuf`, `Arbiter`, `EventCounter`) visible with tightened descriptions and per-card guide links (`.neo-catch-link`) instead of collapsing them into tabs or dropping one.
- **Calibrated Confidence / Probabilities:**
  - Proof (bugs + simulation) before playground: **0.692** (vs simulation before bugs **0.214**, keep playground right after features **0.094**)
  - Keep all 4 "Bugs Neo catches" rows visible with tightened copy: **0.726** (vs trim to 3 rows **0.149**, collapse into tabs **0.125**)
- **Rationale:** Showing compiler diagnostics first backs up the Hero claims with immediate scannable evidence before transitioning into runtime performance (`neo-sim`) and waveforms. Keeping all 4 bug rows avoids hiding reset, handshake, or CDC checks behind clicks since the Hero already uses tabs.
- **Alternatives & How to Reverse:** Swap section order in `docs/index.md`, or replace `.neo-catch-grid` with a tabbed Vue component if shorter scroll depth is desired.

### D6. Default Playground example (`alu-pipeline` vs. `tagged-union`)

- **Applied:** Changed initial `selectedExampleId` in `docs/.vitepress/playground/NeoPlayground.vue` from `'tagged-union'` to `'alu-pipeline'`.
- **Calibrated Confidence / Probabilities:**
  - `alu-pipeline`: **0.545**
  - Keep `tagged-union`: **0.455**
- **Rationale:** Now that the Playground lives on its own full-viewport `/playground` page (`clamp(480px, calc(100vh - 260px), 760px)`), the 70-line `alu_pipeline.neo` fits well and immediately showcases enums, parameterized structs with `where w >= 4`, `clog2(w)`, `SingleCycle` `t -> t + 2` pipeline stages, and `seq` registers rather than a minimal single-module union snippet.
- **Alternatives & How to Reverse:** Change `ref<string>('alu-pipeline')` back to `ref<string>('tagged-union')` in `docs/.vitepress/playground/NeoPlayground.vue`.

---

## High-Confidence Improvements & Factual Fixes Applied (Confidence >= 0.80)

| Change | Confidence | Reason |
| --- | --- | --- |
| Enable VitePress local search (`provider: 'local'`) | **0.947** | No site search existed across ~29 doc pages. |
| Add Guide pages for `Timing & Clock Domains` and `Registers & Resets` | **0.977** | Guide readers previously skipped straight over `t + n`, `Dynamic(clk)`, `clk.gate(en)`, `reg`, `@reset`, and `noreset` unless they read the Reference. |
| Add Reference page `Control Flow & Generate Loops` (`docs/language-reference/control-flow.md`) + `for` section in `guide/parameterization.md` | **0.929** | `for i in lo..hi` generate loops, `Range`, and Neo's partial-order operator precedence had no reference specification. |
| Remove duplicated reference tables from `docs/guide/processor.md` | **0.949** | `processor.md` duplicated the full bit/array method table and masked-case docs already covered in the Language Guide. |
| Simplify homepage simulation intro (removed 71-word compiler-pass list) & trim homepage table from 7 to 5 headline rows | **0.924** / **0.817** | Improved homepage scannability while keeping full ROB 4–32, ALU pipeline, and `Option` pipeline tables in `/guide/processor`. |
| Add Doom spotlight callout in Simulation section (`.neo-doom-callout`) | **0.853** | Elevated the live RV32IM Doom WASM comparison out of a 13px footnote. |
| Omit redundant `Home` item from navbar; move `Simulation, Waveforms & Rust Testing` after Language Guide in sidebar | **0.889** / **0.818** | Cleaner 4-link navbar and smoother learning progression in the Guide sidebar. |
| Fix `docs/guide/decoupled.md` `Consumer` (`seq_assigns_non_register` compile failure) & undriven field error text | Factual bug | `bus.rdata = bus.wdata;` inside `seq` failed `neo check`; undriven interface fields emit `error[undriven_interface_field]`, not a warning. |
| Regenerate `docs/.vitepress/playground/examples.ts` | Factual bug | Precompiled IR outputs were stale at `schema_version: 3`; regenerated with `target/release/neo` to `schema_version: 4`. |
| Fix `docs/.vitepress/doom/DoomCompare.vue` boot estimate display | Factual bug | Progress text displayed hardcoded `12.5M cycles` while `BOOT_ESTIMATE_CYCLES` was `16_400_000` (`16.4M`). |
| Update `docs/.vitepress/playground/monacoNeo.ts` tokenizer | Factual bug | Added missing `for`, `reg`, `noreset` keywords and `..`/`..=` range rule so playground highlighting matches `neo.tmLanguage.json`. |
| Update `type-system.md`, `compilation.md`, `verification.md`, `code-generation.md`, `guide/installation.md`, `guide/comparison.md`, `readme.md`, `vscode-extension/README.md` | Factual gaps | Documented `Range`, `Clock` parameter & `clk.gate`/`hasReset`, `neo sim` `--clock`/`--cxx`, `neo lsp --stdio`/rename/inlay hints, `neo-sim` backend matrix column, all 16 workspace crates, and VS Code interactive simulation commands. |
