import { createHighlight } from './highlight.mts'

export interface OutputTabItem {
  id: 'sv' | 'firrtl'
  label: string
  filename: string
  playgroundFormat: 'sv' | 'firrtl'
  noteHtml: string
  rawCode: string
  html: string
}

export interface OutputShowcaseData {
  sourceFilename: string
  sourceCode: string
  sourceHtml: string
  tabs: OutputTabItem[]
}

const sourceCode = `@top
module SkidBuf(clk: Clock(reset: sync)) {
  consumes inp: Decoupled(Int(32), clk);
  provides out: Decoupled(Int(32), clk);
} {
  reg full(Dynamic(clk)): Bits(1) = 0;
  reg data(Dynamic(clk)): Int(32);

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
}`

const rawOutputs: Array<{
  id: OutputTabItem['id']
  label: string
  filename: string
  lang: string
  playgroundFormat: OutputTabItem['playgroundFormat']
  note: string
  rawCode: string
}> = [
  {
    id: 'sv',
    label: 'SystemVerilog',
    filename: 'SkidBuf.sv',
    lang: 'system-verilog',
    playgroundFormat: 'sv',
    note: 'Clean ports, readable `always_comb`, and separate `always_ff` blocks so `data` pays zero reset fanout.',
    rawCode: `// source: skid_buf.neo:1:1
module SkidBuf (
  input logic clk,
  input logic clk_rst,
  // interface inp (Decoupled)
  output logic inp_ready,
  input logic [32:0] inp_req,  // Option(Int(32)) { tag[0]: 0=Invalid 1=Valid, Valid[32:1] }
  // interface out (Decoupled)
  input logic out_ready,
  output logic [32:0] out_req  // Option(Int(32)) { tag[0]: 0=Invalid 1=Valid, Valid[32:1] }
);
  logic full;
  logic [31:0] data;
  assign inp_ready = !full | out_ready;
  always_comb begin
    if (full) begin
      out_req = {data, 1'b1};
    end else begin
      out_req = inp_req;
    end
  end
  // resettable registers (sync reset: clk_rst)
  always_ff @(posedge clk) begin
    if (clk_rst) begin
      full <= 1'b0;
    end else begin
      if (inp_ready) begin
        if (inp_req[0]) begin  // Option::Valid
          full <= !out_ready;
        end else if (out_ready) begin
          full <= 1'b0;
        end
      end
    end
  end
  // unreset registers
  always_ff @(posedge clk) begin
    if (inp_ready) begin
      if (inp_req[0]) begin  // Option::Valid
        data <= inp_req[32:1];  // inp_req.Valid
      end
    end
  end
endmodule`,
  },
  {
    id: 'firrtl',
    label: 'FIRRTL 3.3.0',
    filename: 'SkidBuf.fir',
    lang: 'text',
    playgroundFormat: 'firrtl',
    note: 'Standard FIRRTL 3.3.0 ready for CIRCT (firtool) and downstream ASIC or FPGA synthesis flows.',
    rawCode: `FIRRTL version 3.3.0
circuit SkidBuf :
  public module SkidBuf : @[skid_buf.neo 1:1]
    input clk : Clock
    input clk_rst : UInt<1>
    output inp_ready : UInt<1> @[skid_buf.neo 3:17]
    input inp_req : UInt<33> @[skid_buf.neo 3:17] ; Option(Int(32)) { tag[0]: 0=Invalid 1=Valid, Valid[32:1] }
    input out_ready : UInt<1> @[skid_buf.neo 4:17]
    output out_req : UInt<33> @[skid_buf.neo 4:17] ; Option(Int(32)) { tag[0]: 0=Invalid 1=Valid, Valid[32:1] }
    reg full : UInt<1>, clk @[skid_buf.neo 6:7]
    reg data : UInt<32>, clk @[skid_buf.neo 7:7]
    connect inp_ready, or(eq(full, UInt<1>(0)), out_ready) @[skid_buf.neo 9:10]
    invalidate out_req
    when full : @[skid_buf.neo 11:3]
      connect out_req, cat(data, UInt<1>(1))
    else :
      connect out_req, inp_req
    when clk_rst : @[skid_buf.neo 15:3]
      connect full, UInt<1>(0)
    else when inp_ready :
      when bits(inp_req, 0, 0) : ; Option::Valid
        connect full, eq(out_ready, UInt<1>(0))
      else : ; Option::Invalid
        when out_ready :
          connect full, UInt<1>(0)
    when inp_ready : @[skid_buf.neo 15:3]
      when bits(inp_req, 0, 0) : ; Option::Valid
        connect data, bits(inp_req, 32, 1) ; inp_req.Valid`,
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

declare const data: OutputShowcaseData
export { data }

export default {
  async load(): Promise<OutputShowcaseData> {
    const highlight = await createHighlight()
    return {
      sourceFilename: 'skid_buf.neo',
      sourceCode,
      sourceHtml: highlight(sourceCode, 'neo'),
      tabs: rawOutputs.map(({ lang, note, ...rest }) => ({
        ...rest,
        noteHtml: formatInlineCode(note),
        html: highlight(rest.rawCode, lang),
      })),
    }
  },
}
