# neo Tooling

VS Code language support for [neo](https://github.com/nklayman/neo), a statically-checked hardware description language.

## Features

- Syntax highlighting for `.neo` files
- Language configuration (comments, brackets, auto-closing pairs)
- Live diagnostics, hover, go-to-definition, references, document highlights, rename, hierarchical document symbols, workspace symbols, inlay hints, signature help, and context-aware completion via `neo lsp`
- Command: `Neo: Restart Language Server` (`neoTooling.restartServer`)

## Requirements

The `neo` CLI binary must be available on your `PATH`, or configured via `neoTooling.binaryPath`.

## Extension Settings

This extension contributes the following settings:

- `neoTooling.enable`: Enable or disable neo Tooling (default: `true`).
- `neoTooling.binaryPath`: Path to the `neo` CLI binary (default: `"neo"`).
- `neoTooling.options`: Additional LSP initialization options such as `{"z3TimeoutMs": 5000, "z3Rlimit": 100000, "inlayHints": true}` (default: `{}`).
- `neoTooling.trace.server`: Traces communication between VS Code and the language server (`"off"`, `"messages"`, or `"verbose"`).
