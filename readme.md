# neo - Frontend Language for [ROHD](https://intel.github.io/rohd-website/)

neo is a hardware design language that genererates ROHD modules, which can be simulated efficiently or elaborated to human-readable SystemVerilog.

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

```neo
enum Action {
    Add = 0,
    Sub = 1,
    Concat = 2,
    Repeat = 3,
}

@top
module MyModule {
    input clk: clock;
    input rst; // Default type is bits{1}
    input action: Action;
    input operands: [int{64}; 2];
    output result: int{64};

    logic outFromSubModule: bits{64};

    mod subModule = MyOtherModule();

    assign subModule.clk = clk;
    assign subModule.in = 0#64;
    assign outFromSubModule = subModule.out;


    // Sequential logic, combinational is done with the "comb" keyword
    on clk {
        if rst {
            result = 0#64; // Constant format is [value]#[width]
        } else {
            // case and if can "return" values, reducing duplicate assignments and making code more readable
            result = case action {
                Action.Add => operands[0] + operands[1],
                Action.Sub => operands[0] - operands[1],
                Action.Concat => operands[0]{63:32} ## operands[1]{31:0}, // ## is concat, {} are used for bit selects
                Action.Repeat => operands[0]{0}#*64, // #*[count] is used for repeating a value [count] times
            };

            // That is equivalent to:
            case action {
                Action.Add => {
                    result = operands[0] + operands[1];
                },
                Action.Sub => {
                    result = operands[0] - operands[1];
                },
                Action.Concat => {
                    result = operands[0]{63:32} ## operands[1]{31:0};
                },
                Action.Repeat => {
                    result = operands[0]{31}#*32 ## operands[0]{31:0};
                },
            };
        }
    }
}

module MyOtherModule {
    input clk: clock;
    input in: bits{64};
    output out: bits{64} = in;
}
```

To run neo on a file, cd into the `cli` directory and run `dart run neo_cli <files>`. You can also run `dart pub global activate --source path .` which will make the `neo` binary available on your path. Note that this command needs to be rerun each time you make a change to the source code.