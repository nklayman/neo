# flr - Frontend Language for [ROHD](https://intel.github.io/rohd-website/)

flr is a hardware design language that genererates ROHD modules, which can be simulated efficiently or elaborated to human-readable SystemVerilog.

It currently supports:
- defining modules with inputs and outputs
- defining module-level logics
- standard operators, ternaries, concatenation, bit-selects
- combinational and sequential blocks with if and case expressions
- a type system that validates the width of all assignments and operations
- a VSCode extention that displays errors inside your editor (using LSP)
- logic arrays

It will soon support:
- parameterization through a flexible embedded scripting language
- logic structs
- functions, both static and tied to types
- advanced types such as tagged unions, with pattern matching (inspired by Rust)

## Example:

```
module MyModule {
    input clk: clock;
    input rst; // Default type is bits{1}
    input action: bits{2};
    input operands: [int{64}; 2];
    output result: int{64};

    // Sequential logic, combinational is done with the "comb" keyword
    on clk {
        if rst {
            result = 0#64; // Constant format is [value]#[width]
        } else {
            // case and if can "return" values, reducing duplicate assignments and making code more readable
            result = case action {
                0 => operands[0] + operands[1],
                1 => operands[0] - operands[1],
                2 => operands[0]{63:32} ## operands[1]{31:0}, // ## is concat, {} are used for bit selects
                3 => operands[0]{31}#*32 ## operands[0]{31:0}, // #*[count] is used for repeating a value [count] times
                // Case conditions have inferred width from the case control signal
            };

            // That is equivalent to:
            case action {
                0 => {
                    result = operands[0] + operands[1];
                },
                1 => {
                    result = operands[0] - operands[1];
                },
                2 => {
                    result = operands[0]{63:32} ## operands[1]{31:0};
                },
                3 => {
                    result = operands[0]{31}#*32 ## operands[0]{31:0};
                },
            };
        }
    }
}
```

To run flr on a file, cd into the `cli` directory and run `dart run flr_cli <files>`. You can also run `dart pub global activate --source path .` which will make the `flr` binary available on your path. Note that this command needs to be rerun each time you make a change to the source code.