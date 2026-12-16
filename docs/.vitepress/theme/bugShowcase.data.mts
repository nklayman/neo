import { createHighlight } from './highlight.mts'

interface BugDefinition {
  id: string
  shortTitle: string
  subtitle: string
  title: string
  description: string
  guideLink: string
  guideLinkText: string
  code: string
  diag: string
}

export interface BugShowcaseItem {
  id: string
  shortTitle: string
  subtitle: string
  title: string
  descriptionHtml: string
  guideLink: string
  guideLinkText: string
  code: string
  codeHtml: string
  diagHtml: string
}

const items: BugDefinition[] = [
  {
    id: 'multi-driver',
    shortTitle: 'Generate loops',
    subtitle: 'error[multi_assignment]',
    title: 'A multi-driver bug in a generate loop',
    description:
      'This bank swizzle passes for every power of two, so typical tests miss it. When `n` is a multiple of 3, two loop iterations drive the same output; Neo checks every valid `n` and reports a colliding pair.',
    guideLink: '/guide/parameterization#generate-loops-for',
    guideLinkText: 'Generate loops & symbolic bounds',
    code: `module BankSwizzle(T: LogicType, n: UInt, t: Timing)
where n >= 2 {
  input inp(t): Array(T, n);
  output out(t): Array(T, n);
} {
  for i in 0..n {
    assign out[(i * 3) % n] = inp[i];
  }
}`,
    diag: `error[multi_assignment]: Signal \`out[3 * i % n]\` may be assigned by multiple iterations of \`for\` loop.
 --> main.neo:6:3
  |
6 |   for i in 0..n {
  |   ^^^^^^^^^^^^^^^
  = note: for example, when \`n = 3\`, \`i = 1\`, \`i' = 2\``,
  },
  {
    id: 'unreset-reg',
    shortTitle: 'Reset analysis',
    subtitle: 'error[unreset_control_register]',
    title: 'An unreset control register',
    description:
      'If `full` powers up as `1`, this skid buffer sends garbage downstream. Neo requires a reset on `full` because it controls an `if`, while leaving `data` alone so you don\'t pay for reset fanout on a wide bus.',
    guideLink: '/guide/registers-and-resets',
    guideLinkText: 'Registers & resets',
    code: `module SkidBuf(T: LogicType, clk: Clock) {
  consumes inp: Decoupled(T, clk);
  provides out: Decoupled(T, clk);
} {
  reg full(Dynamic(clk)): Bits(1);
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
    diag: `error[unreset_control_register]: \`full\` controls the \`if\` condition on line 9, but has no reset value.
 --> main.neo:5:3
  |
5 |   reg full(Dynamic(clk)): Bits(1);
  |   ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  = note: give it a reset value (\`= v\`), or mark it \`noreset\` if it is always written before it is read`,
  },
  {
    id: 'handshake',
    shortTitle: 'Handshakes',
    subtitle: 'error[inconsistent_conditional_assignments]',
    title: 'A forgotten handshake signal',
    description:
      'This ready/valid (`Decoupled`) arbiter never drives `b.ready` when `a` has data, so `b` can\'t tell whether its request was accepted. Neo prevents inferred latches by requiring every `comb` branch to assign the same signals.',
    guideLink: '/guide/decoupled',
    guideLinkText: 'Ready/valid interfaces',
    code: `module Arbiter(T: LogicType, clk: Clock) {
  consumes a: Decoupled(T, clk);
  consumes b: Decoupled(T, clk);
  provides out: Decoupled(T, clk);
} {
  comb {
    match a.req {
      Valid(x) => {
        out.req = .Valid(x);
        a.ready = out.ready;
      },
      Invalid => {
        out.req = b.req;
        a.ready = 0;
        b.ready = out.ready;
      },
    }
  }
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
    shortTitle: 'Clock domains',
    subtitle: 'error[clock_domain_mismatch]',
    title: 'An accidental clock-domain crossing',
    description:
      '`count` is updated on `fast` and read on `slow` without a synchronizer, risking metastability and torn reads. Neo tracks the clock domain of every signal and register and rejects the cross-domain read.',
    guideLink: '/guide/timing-and-clocks#clock-domain-safety',
    guideLinkText: 'Timing & clock domains',
    code: `module EventCounter(fast: Clock, slow: Clock) {
  input event(Dynamic(fast)): Bits(1);
  output reg snapshot(Dynamic(slow)): Int(16) = 0#16;
} {
  reg count(Dynamic(fast)): Int(16) = 0#16;
  seq fast {
    if event {
      count = count + 1#16;
    };
  }
  seq slow {
    snapshot = count;
  }
}`,
    diag: `error[clock_domain_mismatch]: Cannot read signal in clock domain \`fast\` inside \`seq\` block clocked by \`slow\`.
  --> main.neo:12:16
   |
12 |     snapshot = count;
   |                ^^^^^`,
  },
]

function escapeHtml(text: string): string {
  return text
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
}

function formatInlineCode(text: string): string {
  return escapeHtml(text).replace(/`([^`]+)`/g, '<code>$1</code>')
}

declare const data: BugShowcaseItem[]
export { data }

export default {
  async load(): Promise<BugShowcaseItem[]> {
    const highlight = await createHighlight()
    return items.map(({ description, diag, ...rest }) => ({
      ...rest,
      descriptionHtml: formatInlineCode(description),
      codeHtml: highlight(rest.code, 'neo'),
      diagHtml: highlight(diag, 'neo-diag'),
    }))
  },
}
