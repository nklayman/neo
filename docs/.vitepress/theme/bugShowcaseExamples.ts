import { parseMarkedCode } from './markedCode'

export interface BugShowcaseDefinition {
  id: string
  playgroundId: string
  shortTitle: string
  playgroundTitle: string
  title: string
  description: string
  fixDescription: string
  guideLink: string
  guideLinkText: string
  source: string
  playgroundTop: string
  diag: string
}

export interface BugPlaygroundExample {
  id: string
  title: string
  code: string
  fixedCode: string
  precompiledDiag: string
}

export const BUG_SHOWCASE_DEFS: readonly BugShowcaseDefinition[] = [
  {
    id: 'multi-driver',
    playgroundId: 'bug-multi-driver',
    shortTitle: 'Generate loops',
    playgroundTitle: 'Generate loops (BankSwizzle)',
    title: 'A multi-driver bug in a generate loop',
    description:
      'This bank swizzle passes for every power of two, so typical tests miss it. When `n` is a multiple of 3, two loop iterations drive the same output; Neo checks every valid `n` and reports a colliding pair.',
    fixDescription:
      'Adding `n % 3 != 0` to the `where` clause makes `(i * 3) % n` a bijection for every valid `n`. Neo verifies both single-driver safety and complete coverage symbolically, and rejects any instantiation where `n` is divisible by 3.',
    guideLink: '/guide/parameterization#generate-loops-for',
    guideLinkText: 'Generate loops & symbolic bounds',
    source: `module BankSwizzle(T: LogicType, n: UInt, t: Timing)
where n >= 2{+, n % 3 != 0+} {
  input inp(t): Array(T, n);
  output out(t): Array(T, n);
} {
  <<for i in 0..n {>>
    assign out[(i * 3) % n] = inp[i];
  }
}`,
    playgroundTop: `@top
module Top(t: Timing) {
  input inp(t): Array(Int(8), 4);
  output out(t): Array(Int(8), 4);
} {
  mod swizzle = BankSwizzle(Int(8), 4, t);
  assign { swizzle.inp = inp; out = swizzle.out; }
}`,
    diag: `error[multi_assignment]: Signal \`out[3 * i % n]\` may be assigned by multiple iterations of \`for\` loop.
 --> main.neo:6:3
  |
6 |   for i in 0..n {
  |   ^^^^^^^^^^^^^^^
  = note: for example, when \`n = 3\`, \`i = 0\`, \`i' = 1\``,
  },
  {
    id: 'symbolic-width',
    playgroundId: 'bug-symbolic-width',
    shortTitle: 'Bit widths',
    playgroundTitle: 'Bit widths (BankedRead)',
    title: 'A symbolic bit-width mismatch',
    description:
      'Splitting a table into even and odd banks works for every power of two, and even odd sizes like 7, so typical tests miss it. At `n = 33`, `row` is 5 bits wide while the 16-entry odd bank expects 4; Neo checks every `n >= 4` and reports a counterexample.',
    fixDescription:
      'Slicing `row` to `clog2(n / 2)` bits matches the odd bank for every `n >= 4`, including `n = 33`, while Z3 proves the slice bounds stay valid across all parameter values.',
    guideLink: '/language-reference/verification#what-neo-checks',
    guideLinkText: 'Static validation & width checks',
    source: `module BankedRead(T: LogicType, n: UInt, t: Timing)
where n >= 4 {
  input table(t): Array(T, n);
  input addr(t): Bits(clog2(n));
  output out(t): T;
} {
  logic even(t): Array(T, (n + 1) / 2);
  logic odd(t): Array(T, n / 2);
  for i in 0..(n + 1) / 2 { assign even[i] = table[2 * i]; }
  for i in 0..n / 2 { assign odd[i] = table[2 * i + 1]; }
  logic bank(t): Bits(1) = addr{0:0};
  logic row(t): Bits(clog2(n) - 1) = addr{clog2(n) - 1 : 1};
  assign out = if bank {
    odd.select(<<row>>{+{clog2(n / 2) - 1 : 0}+})
  } else {
    even.select(row)
  };
}`,
    playgroundTop: `@top
module Top(t: Timing) {
  input table(t): Array(Int(8), 8);
  input addr(t): Bits(3);
  output out(t): Int(8);
} {
  mod mem = BankedRead(Int(8), 8, t);
  assign { mem.table = table; mem.addr = addr; out = mem.out; }
}`,
    diag: `error[type_mismatch]: \`select\` index must have width \`clog2(n / 2)\`, got \`clog2(n) - 1\`.
  --> main.neo:14:16
   |
14 |     odd.select(row)
   |                ^^^
   = note: for example, when \`n = 33\``,
  },
  {
    id: 'unreset-reg',
    playgroundId: 'bug-unreset-reg',
    shortTitle: 'Reset analysis',
    playgroundTitle: 'Reset analysis (SkidBuf)',
    title: 'An unreset control register',
    description:
      'If `full` powers up as `1`, this skid buffer sends garbage downstream. Neo requires a reset on `full` because it controls an `if`, while leaving `data` alone so you don\'t pay for reset fanout on a wide bus.',
    fixDescription:
      'Initializing `full = 0` guarantees the buffer starts empty out of reset, while `data` stays unreset because it is only read when `full` is `1`.',
    guideLink: '/guide/registers-and-resets',
    guideLinkText: 'Registers & resets',
    source: `module SkidBuf(T: LogicType, clk: Clock) {
  consumes inp: Decoupled(T, clk);
  provides out: Decoupled(T, clk);
} {
  <<reg full(Dynamic(clk)): Bits(1){+ = 0+};>>
  reg data(Dynamic(clk)): T;
  assign inp.ready = !full || out.ready;
  comb {
    out.req = if full { .Valid(data) } else { inp.req };
  }
  seq clk {
    if inp.ready {
      match inp.req {
        Valid(x) => { full = !out.ready; data = x; },
        Invalid => { if out.ready { full = 0; }; },
      };
    };
  }
}`,
    playgroundTop: `@top
module Top(clk: Clock(reset: sync)) {
  consumes inp: Decoupled(Int(32), clk);
  provides out: Decoupled(Int(32), clk);
} {
  mod buf = SkidBuf(Int(32), clk);
  connect(inp, buf.inp);
  connect(buf.out, out);
}`,
    diag: `error[unreset_control_register]: \`full\` controls the \`if\` condition on line 9, but has no reset value.
 --> main.neo:5:3
  |
5 |   reg full(Dynamic(clk)): Bits(1);
  |   ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  = note: give it a reset value (\`= v\`), or mark it \`noreset\` if it is always written before it is read`,
  },
  {
    id: 'handshake',
    playgroundId: 'bug-handshake',
    shortTitle: 'Handshakes',
    playgroundTitle: 'Handshakes (Arbiter)',
    title: 'A forgotten handshake signal',
    description:
      'This ready/valid (`Decoupled`) arbiter never drives `b.ready` when `a` has data, so `b` can\'t tell whether its request was accepted. Neo prevents inferred latches by requiring every `comb` branch to assign the same signals.',
    fixDescription:
      'Driving `b.ready = 0` when `a` wins backpressures `b` cleanly and ensures every branch assigns the same signals with no inferred latches.',
    guideLink: '/guide/decoupled',
    guideLinkText: 'Ready/valid interfaces',
    source: `module Arbiter(T: LogicType, clk: Clock) {
  consumes a: Decoupled(T, clk);
  consumes b: Decoupled(T, clk);
  provides out: Decoupled(T, clk);
} {
  comb {
    match a.req {
      <<Valid(x)>> => {
        out.req = .Valid(x);
        a.ready = out.ready;{+
        b.ready = 0;+}
      },
      Invalid => {
        out.req = b.req;
        a.ready = 0;
        b.ready = out.ready;
      },
    }
  }
}`,
    playgroundTop: `@top
module Top(clk: Clock) {
  consumes a: Decoupled(Int(16), clk);
  consumes b: Decoupled(Int(16), clk);
  provides out: Decoupled(Int(16), clk);
} {
  mod arb = Arbiter(Int(16), clk);
  connect(a, arb.a);
  connect(b, arb.b);
  connect(arb.out, out);
}`,
    diag: `error[inconsistent_conditional_assignments]: \`match\` arm inside \`comb\` does not assign \`b.ready\`.
 --> main.neo:8:7
  |
8 |       Valid(x) => {
  |       ^^^^^^^^
note: \`b.ready\` is assigned in another arm here
  --> main.neo:15:9
   |
15 |         b.ready = out.ready;
   |         -------`,
  },
  {
    id: 'cdc',
    playgroundId: 'bug-cdc',
    shortTitle: 'Clock domains',
    playgroundTitle: 'Clock domains (FaultMonitor)',
    title: 'An accidental clock-domain crossing',
    description:
      '`latched` is updated on `fast` and read directly on `slow` without a synchronizer, risking metastability. Neo tracks the clock domain of every signal and register and rejects the cross-domain read.',
    fixDescription:
      'Wrapping `latched` in `Synchronize(latched, slow)` inserts a two-stage flip-flop synchronizer into the `slow` clock domain so `alert` samples a synchronized signal.',
    guideLink: '/guide/timing-and-clocks#clock-domain-safety',
    guideLinkText: 'Timing & clock domains',
    source: `module FaultMonitor(fast: Clock, slow: Clock) {
  input err(Dynamic(fast)): Bits(1);
  output reg alert(Dynamic(slow)): Bits(1) = 0;
} {
  reg latched(Dynamic(fast)): Bits(1) = 0;
  seq fast {
    if err {
      latched = 1;
    };
  }
  seq slow {
    alert = {+Synchronize(+}<<latched>>{+, slow)+};
  }
}`,
    playgroundTop: `@top
module Top(fast: Clock(reset: sync), slow: Clock(reset: sync)) {
  input err(Dynamic(fast)): Bits(1);
  output alert(Dynamic(slow)): Bits(1);
} {
  mod mon = FaultMonitor(fast, slow);
  assign { mon.err = err; alert = mon.alert; }
}`,
    diag: `error[clock_domain_mismatch]: Cannot read signal in clock domain \`fast\` inside \`seq\` block clocked by \`slow\`.
  --> main.neo:12:13
   |
12 |     alert = latched;
   |             ^^^^^^^`,
  },
]

export const BUG_PLAYGROUND_EXAMPLES: readonly BugPlaygroundExample[] =
  BUG_SHOWCASE_DEFS.map((item) => {
    const { bugText, fixText } = parseMarkedCode(item.source)
    return {
      id: item.playgroundId,
      title: item.playgroundTitle,
      code: `${bugText}\n\n${item.playgroundTop}`,
      fixedCode: `${fixText}\n\n${item.playgroundTop}`,
      precompiledDiag: item.diag,
    }
  })
