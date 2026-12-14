// Architectural reference model. This only sees the public retirement trace.
module tb;
  reg clk = 0, clk_rst = 1, fetch_valid = 0;
  wire [31:0] pc, commit_pc, commit_data;
  wire [4:0] commit_rd;
  wire fetch_ready, commit, redirect, dual_issue, out_of_order;
  reg [31:0] rom[0:511], regs[0:31], mem[0:15];
  wire [31:0] insn = rom[pc[8:0]];
  Top dut(.*);
  always #5 clk = ~clk;

  function automatic [31:0] enc(input [2:0] op, input [4:0] rd, ra, rb, input [13:0] imm);
    enc = {op, rd, ra, rb, imm};
  endfunction
  integer i, cycles = 0, retired = 0, redirects = 0, dual = 0, early = 0;
  reg [31:0] seed = 32'h31415926;
  initial begin
    for (i = 0; i < 32; i++) regs[i] = 0;
    for (i = 0; i < 16; i++) mem[i] = 0;
    for (i = 0; i < 512; i++) begin
      // Limit the register set to cause frequent dependencies and WAW hazards.
      seed = seed * 1664525 + 1013904223;
      rom[i] = enc(seed[31:29], seed[2:0], seed[18:16], seed[25:23], seed[28:26]+1);
    end
    rom[0]  = enc(1, 1, 0, 0, -7);
    rom[1]  = enc(3, 2, 1, 1, 0);
    rom[2]  = enc(0, 3, 2, 1, 0);
    rom[3]  = enc(1, 2, 0, 0, 11);
    rom[4]  = enc(5, 0, 2, 3, 0);
    rom[5]  = enc(4, 4, 0, 0, 11);
    rom[6]  = enc(6, 0, 3, 4, 4);
    rom[7]  = enc(5, 0, 2, 1, 0);
    rom[8]  = enc(3, 3, 2, 2, 0);
    rom[9]  = enc(1, 1, 1, 0, 1);
    rom[10] = enc(4, 5, 2, 0, 0);
    rom[11] = enc(6, 0, 5, 1, 3);
    repeat (3) @(negedge clk);
    clk_rst = 0;
    fetch_valid = 1;
  end

  reg [31:0] ref_pc = 0, inst, a, b, imm, value;
  reg [4:0] dest;
  reg taken;
`ifdef NEO_CPU_BENCH
  // The simulator batch API returns post-edge outputs. Save the instruction
  // before pc changes, then sample all outputs after nonblocking assignments.
  reg [31:0] sampled_insn;
  always @(posedge clk) if (!clk_rst) begin
    sampled_insn = insn;
    $strobe("BENCH %h %h %h %h %h %h %h %h %h %h %h", fetch_valid, sampled_insn,
            pc, fetch_ready, commit, commit_pc, commit_rd, commit_data, redirect,
            dual_issue, out_of_order);
  end
`endif
  always @(negedge clk) if (!clk_rst) begin
    seed = seed * 1664525 + 1013904223;
    if (fetch_ready || !fetch_valid) fetch_valid = cycles < 20 || seed[31:30] != 0;
  end

  always @(posedge clk) if (!clk_rst) begin
    cycles++;
`ifdef NEO_CPU_TRACE
    // Sample the same pre-edge inputs and outputs as the reference model.
    $display("TRACE %0d %08x %0d %08x %0d %0d %0d %0d %0d %08x %02x %08x",
             cycles, pc, fetch_valid, insn, fetch_ready, dual_issue, out_of_order,
             commit, redirect, commit ? commit_pc : 32'd0,
             commit ? commit_rd : 5'd0, commit ? commit_data : 32'd0);
`endif
    if (cycles > 2500) $fatal(1, "timeout at pc %0d", ref_pc);
    if (dual_issue) dual++;
    if (out_of_order) early++;
    if (commit) begin
      inst = rom[ref_pc];
      a = regs[inst[23:19]];
      b = regs[inst[18:14]];
      imm = {{18{inst[13]}}, inst[13:0]};
      dest = inst[31:29] < 5 ? inst[28:24] : 0;
      taken = 0;
      case (inst[31:29])
        0: value = a + b;
        1: value = a + imm;
        2: value = a ^ b;
        3: value = a * b;
        4: value = mem[(a + imm) & 15];
        5: begin
          value = b;
          mem[(a + imm) & 15] = b;
        end
        6: begin
          value = ref_pc + imm;
          taken = a == b;
        end
        7: value = 0;
      endcase
      if ({commit_pc, commit_rd, commit_data, redirect} !== {ref_pc, dest, value, taken})
        $fatal(1, "cycle %d expected pc %d r%d=%h taken %b, got pc %d r%d=%h taken %b",
               cycles, ref_pc, dest, value, taken, commit_pc, commit_rd, commit_data, redirect);
      if (dest != 0) regs[dest] = value;
      ref_pc = taken ? value : ref_pc + 1;
      retired++;
      if (taken) redirects++;
      if (ref_pc >= 500) begin
        if (early == 0 || dual == 0 || redirects == 0) $fatal(1, "missing issue or redirect coverage");
`ifdef NEO_CPU_BENCH
        #1; // Let the final post-edge sample print before finishing.
`endif
        $display("PASS %0d retired, %0d cycles, %0d dual, %0d out of order, %0d redirects",
                 retired, cycles, dual, early, redirects);
        $finish;
      end
    end
  end
endmodule
