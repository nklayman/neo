# neo Tooling

VS Code language support, interactive native simulation, and typed waveform debugging for [neo](https://github.com/nklayman/neo), a statically-checked hardware description language.

## Features

- Syntax highlighting for `.neo` files
- Language configuration (comments, brackets, auto-closing pairs)
- Live diagnostics, hover, go-to-definition, references, document highlights, rename, hierarchical document symbols, workspace symbols, inlay hints, signature help, and context-aware completion via `neo lsp`
- **Live Interactive Simulation (`Neo: Start Interactive Simulation`)**: Launch `neo sim <file.neo> --interactive` from the `.neo` editor title bar or Command Palette, edit typed inputs (`Enum`, `Union`, `Option`, `Struct`, `Int`, `Bits`), step forward or time-travel backwards, and export `.neowave` or `.vcd` traces
- **Live Inline Signal Overlays**: Display decoded signal values at the active cycle right beside `.neo` declarations when scrubbing a `.neowave` file or live simulation
- Commands:
  - `Neo: Start Interactive Simulation` (`neoTooling.startInteractiveSim`)
  - `Neo: Clear Inline Simulation Values` (`neoTooling.clearInlineValues`)
  - `Neo: Restart Language Server` (`neoTooling.restartServer`)

## Waveform viewer

Open a `.neowave` file to inspect a trace. Click a cycle to update the cursor and source overlays. Use the arrow keys to step or enter a cycle in **Go to** and press Enter.

- Use **Fit** for an overview. Ctrl or Cmd plus the mouse wheel zooms around the pointer. At overview scale, solid activity bands mark changes too close together to resolve.
- Filter by name or signal kind. Use **×** to hide a row or scope and **Show all** to restore hidden rows and clear filters. Drag the signal column divider to make room for long names.
- Hover over a waveform for its typed value, numeric representations and comparison with the cursor. **Align Pipeline** shifts timed signals and shows their original source cycles in the card.

## Requirements

The `neo` CLI binary must be available on your `PATH`, or configured via `neoTooling.binaryPath`.

## Extension Settings

This extension contributes the following settings:

- `neoTooling.enable`: Enable or disable neo Tooling (default: `true`).
- `neoTooling.binaryPath`: Path to the `neo` CLI binary (default: `"neo"`).
- `neoTooling.options`: Additional LSP initialization options such as `{"z3TimeoutMs": 5000, "z3Rlimit": 100000, "inlayHints": true}` (default: `{}`).
- `neoTooling.trace.server`: Traces communication between VS Code and the language server (`"off"`, `"messages"`, or `"verbose"`).
