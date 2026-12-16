# Projects & Imports

A Neo project is a directory with a `neo.toml` manifest and any number of `.neo` files that `import` each other's `pub` declarations. `neo init` creates one for you.

## Project Manifest (`neo.toml`)

Place a `neo.toml` file at the root of your project directory:

```toml
[project]
root = "src"
entry = "src/main.neo"
neo = "0.2.0"
```

All keys are optional:

- `root` (default `"src"`): the directory that import paths are resolved from.
- `entry` (default `<root>/main.neo`): the file checked or built when you run `neo check` or `neo build` on the project directory.
- `neo`: optional SemVer version pin for the `neo` CLI and language server (see [Project-Specific Versions](/guide/installation#project-specific-versions)).

When you pass a single file instead (`neo check path/to/file.neo`), Neo looks for a `neo.toml` in that file's directory and its parents and uses its `root` (and `neo` version pin, if set). If there is no manifest, the file's own directory is the root. `--root <dir>` overrides the root in both cases.

## Visibility: `pub` and `pub import`

Declarations (`let`, `enum`, `struct`, `union`, `interface`, `module`) are **private to their file** unless marked `pub`:

```neo
// src/types.neo
pub enum Op {
  Add = 0,
  Sub = 1,
}

pub struct Pair {
  a: Int(32),
  b: Int(32),
}

// Private helper — cannot be imported by other files
struct InternalTemp {
  v: Bits(8),
}
```

Importing a private declaration is an error. To re-export something you imported, use `pub import`:

```neo
// src/reexport.neo
pub import types::Pair as ReexportedPair;
```

## File-level bindings

Use a file-level `let` to share a compile-time integer, boolean or logic type. The initializer must evaluate to `UInt`, `Bool` or `LogicType`. A bare `32` is a `UInt`. A sized `32#8` is a hardware value and cannot initialize a file-level binding.

```neo
// src/config.neo
let WordBytes = 4;
pub let Word = Int(8 * WordBytes);
pub let Entries = 6;
pub let Forward = true;
```

```neo
// src/main.neo
import config::{Word, Entries as N, Forward};

@top module Read(t: Timing) {
  input rows(t): Array(Word, N);
  input address(t): Bits(clog2(N));
  input bypass(t): Word;
  input hit(t);
  output data(t): Word;
} {
  if Forward {
    assign data = if hit { bypass } else { rows.select(address) };
  } else {
    assign data = rows.select(address);
  }
}
```

Bindings are evaluated in source order in the declaring file. Put dependencies such as `WordBytes` before the binding that uses them. An imported type alias keeps its definition even when the importing file has a different local name for the width. The usual visibility, renaming and re-export rules apply.

## Import Syntax & Path Resolution

Imports go at the top of a file. A path names a file (without `.neo`) and then an item in it, separated by `::`:

```neo
// Single item import
import types::Op;

// Renamed import using `as`
import types::Op as AluOp;

// Grouped imports from the same file
import types::{Op, Pair as DataPair};

// Nested directory module (resolves to `<root>/alu/adder.neo`)
import alu::adder::Alu;

// Relative to the current file's directory (`self::`)
import self::helpers::Mux2;

// Relative to parent directories (`super::`, repeatable)
import super::common::{Word, Byte};
```

### Path Resolution Rules

- **Root-relative** (`foo::bar::Item`): Resolves to `<root>/foo/bar.neo` and imports `Item`.
- **Sibling-relative** (`self::foo::Item`): Resolves to `<current_file_dir>/foo.neo`.
- **Parent-relative** (`super::...::foo::Item`): Moves up one directory per leading `super::` from `<current_file_dir>`, then resolves `foo.neo`.
- Import paths can't reach outside `<root>` (e.g., with too many `super::` segments).
- Files can't import each other in a cycle. Within a file, module bodies can refer to later declarations. File-level binding initializers see imports and earlier declarations.

## Example Layout

```text
my-project/
├── neo.toml
└── src/
    ├── main.neo          # Entry file with @top module
    ├── types.neo         # pub enum / pub struct definitions
    ├── reexport.neo      # pub import re-exports
    └── alu/
        └── adder.neo     # pub module Alu
```

Running `neo check` or `neo build` in `my-project/` uses `neo.toml` to find `src/main.neo`, follows its imports, and builds every `@top` module in it.
