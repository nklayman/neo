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
    rawCode: `// source: skid.neo:1:1
module SkidBuf (
  input logic clk,
  input logic clk_rst,
  output logic inp_ready,
  input logic [32:0] inp_req,
  input logic out_ready,
  output logic [32:0] out_req
);
  logic full;
  logic [31:0] data;
  assign inp_ready = ((!full) | out_ready);
  always_comb begin
    if (full) begin
      out_req = {data, 1'b1};
    end else begin
      out_req = inp_req;
    end
  end
  always_ff @(posedge clk) begin
    if (clk_rst) begin
      full <= 1'b0;
    end else begin
      if (inp_ready) begin
        case (inp_req[0])
          1'b1: begin
            full <= (!out_ready);
          end
          1'b0: begin
            if (out_ready) begin
              full <= 1'b0;
            end
          end
        endcase
      end
    end
  end
  always_ff @(posedge clk) begin
    if (inp_ready) begin
      case (inp_req[0])
        1'b1: begin
          data <= inp_req[32:1];
        end
        1'b0: begin
        end
      endcase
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
  public module SkidBuf : @[skid.neo 1:1]
    input clk : Clock
    input clk_rst : UInt<1>
    output inp_ready : UInt<1>
    input inp_req : UInt<33>
    input out_ready : UInt<1>
    output out_req : UInt<33>
    reg full : UInt<1>, clk
    reg data : UInt<32>, clk
    connect inp_ready, or(eq(full, UInt<1>(0)), out_ready)
    invalidate out_req
    when full :
      connect out_req, cat(data, UInt<1>(1))
    else :
      connect out_req, inp_req
    when clk_rst :
      connect full, UInt<1>(0)
    else :
      when inp_ready :
        node _case_0 = bits(inp_req, 0, 0)
        when eq(_case_0, UInt<1>(1)) :
          connect full, eq(out_ready, UInt<1>(0))
        else :
          when eq(_case_0, UInt<1>(0)) :
            when out_ready :
              connect full, UInt<1>(0)
    when inp_ready :
      node _case_1 = bits(inp_req, 0, 0)
      when eq(_case_1, UInt<1>(1)) :
        connect data, bits(inp_req, 32, 1)
      else :
        when eq(_case_1, UInt<1>(0)) :
          skip`,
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
