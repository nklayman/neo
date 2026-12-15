// Self-checking RV32IM SystemVerilog testbench with golden sequential reference model.
module tb;
  reg clk = 0, clk_rst = 1, fetch_valid = 0;
  wire [31:0] pc, dmem_raddr, dmem_waddr, dmem_wdata, commit_pc, commit_data;
  wire [4:0]  commit_rd;
  wire [3:0]  dmem_wmask;
  wire fetch_ready, dmem_re, dmem_we, commit, redirect, halted, dual_issue, out_of_order;

  localparam IMEM_WORDS = 256;
  localparam DMEM_BYTES = 1024;
  localparam DMEM_MASK  = DMEM_BYTES - 1;

  reg [31:0] imem [0:IMEM_WORDS-1];
  reg [7:0]  dmem [0:DMEM_BYTES-1];
  reg [7:0]  ref_dmem [0:DMEM_BYTES-1];
  reg [31:0] ref_regs [0:31];

  wire [31:0] insn = (pc[31:2] < IMEM_WORDS) ? imem[pc[9:2]] : 32'h00000013;
  wire [31:0] dmem_rdata = dmem_re ? {
    dmem[(dmem_raddr + 3) & DMEM_MASK],
    dmem[(dmem_raddr + 2) & DMEM_MASK],
    dmem[(dmem_raddr + 1) & DMEM_MASK],
    dmem[(dmem_raddr + 0) & DMEM_MASK]
  } : 32'd0;

  Top dut(.*);
  always #5 clk = ~clk;

  // RV32IM instruction encoders
  function automatic [31:0] enc_r(input [6:0] f7, input [4:0] rs2, rs1, input [2:0] f3, input [4:0] rd, input [6:0] op);
    enc_r = {f7, rs2, rs1, f3, rd, op};
  endfunction
  function automatic [31:0] enc_i(input integer imm, input [4:0] rs1, input [2:0] f3, input [4:0] rd, input [6:0] op);
    enc_i = {imm[11:0], rs1, f3, rd, op};
  endfunction
  function automatic [31:0] enc_s(input integer imm, input [4:0] rs2, rs1, input [2:0] f3, input [6:0] op);
    enc_s = {imm[11:5], rs2, rs1, f3, imm[4:0], op};
  endfunction
  function automatic [31:0] enc_b(input integer imm, input [4:0] rs2, rs1, input [2:0] f3, input [6:0] op);
    enc_b = {imm[12], imm[10:5], rs2, rs1, f3, imm[4:1], imm[11], op};
  endfunction
  function automatic [31:0] enc_u(input [31:0] imm, input [4:0] rd, input [6:0] op);
    enc_u = {imm[31:12], rd, op};
  endfunction
  function automatic [31:0] enc_j(input integer imm, input [4:0] rd, input [6:0] op);
    enc_j = {imm[20], imm[10:1], imm[11], imm[19:12], rd, op};
  endfunction

  integer i, pc_idx;
  task automatic emit(input [31:0] word);
    begin
      imem[pc_idx] = word;
      pc_idx = pc_idx + 1;
    end
  endtask

  integer cycles = 0, retired = 0, redirects = 0, dual = 0, early = 0;
  reg [31:0] seed = 32'h12345678;

  initial begin
    for (i = 0; i < IMEM_WORDS; i = i + 1) imem[i] = 32'h00000013;
    for (i = 0; i < DMEM_BYTES; i = i + 1) begin
      dmem[i] = 8'd0;
      ref_dmem[i] = 8'd0;
    end
    for (i = 0; i < 32; i = i + 1) ref_regs[i] = 32'd0;

    pc_idx = 0;
    // Basic ALU-imm, LUI, AUIPC, x0 write suppression
    emit(enc_i(13, 0, 3'b000, 1, 7'h13));             // 0x00: addi x1, x0, 13
    emit(enc_i(-7, 0, 3'b000, 2, 7'h13));             // 0x04: addi x2, x0, -7
    emit(enc_i(99, 1, 3'b000, 0, 7'h13));             // 0x08: addi x0, x1, 99 (must keep x0=0)
    emit(enc_u(32'h12345000, 3, 7'h37));              // 0x0c: lui  x3, 0x12345000
    emit(enc_u(32'h00001000, 4, 7'h17));              // 0x10: auipc x4, 0x1000
    // Trigger dual-issue & OoO: long RV32M op followed by independent ALU ops
    emit(enc_r(7'h01, 2, 1, 3'b000, 5, 7'h33));       // 0x14: mul  x5, x1, x2 (-91)
    emit(enc_r(7'h00, 2, 1, 3'b000, 6, 7'h33));       // 0x18: add  x6, x1, x2 (6)
    emit(enc_r(7'h20, 2, 1, 3'b000, 7, 7'h33));       // 0x1c: sub  x7, x1, x2 (20)
    emit(enc_r(7'h01, 2, 1, 3'b001, 8, 7'h33));       // 0x20: mulh x8, x1, x2 (-1)
    emit(enc_r(7'h01, 2, 1, 3'b010, 9, 7'h33));       // 0x24: mulhsu x9, x1, x2
    emit(enc_r(7'h01, 2, 1, 3'b011, 10, 7'h33));      // 0x28: mulhu x10, x1, x2
    emit(enc_r(7'h01, 2, 5, 3'b100, 11, 7'h33));      // 0x2c: div  x11, x5, x2 (13)
    emit(enc_r(7'h01, 1, 5, 3'b101, 12, 7'h33));      // 0x30: divu x12, x5, x1
    emit(enc_r(7'h01, 2, 1, 3'b110, 13, 7'h33));      // 0x34: rem  x13, x1, x2
    emit(enc_r(7'h01, 0, 1, 3'b100, 14, 7'h33));      // 0x38: div  x14, x1, x0 (-1)
    emit(enc_r(7'h01, 0, 1, 3'b110, 15, 7'h33));      // 0x3c: rem  x15, x1, x0 (13)
    // INT_MIN / -1 corner case
    emit(enc_u(32'h80000000, 16, 7'h37));             // 0x40: lui  x16, 0x80000000
    emit(enc_i(-1, 0, 3'b000, 17, 7'h13));            // 0x44: addi x17, x0, -1
    emit(enc_r(7'h01, 17, 16, 3'b100, 18, 7'h33));    // 0x48: div  x18, INT_MIN, -1 (INT_MIN)
    emit(enc_r(7'h01, 17, 16, 3'b110, 19, 7'h33));    // 0x4c: rem  x19, INT_MIN, -1 (0)
    // Shifts & comparisons
    emit(enc_i(3, 1, 3'b001, 20, 7'h13));             // 0x50: slli x20, x1, 3
    emit(enc_i(2, 16, 3'b101, 21, 7'h13));            // 0x54: srli x21, x16, 2
    emit(enc_i(32'h402, 16, 3'b101, 22, 7'h13));      // 0x58: srai x22, x16, 2
    emit(enc_r(7'h00, 1, 2, 3'b010, 23, 7'h33));      // 0x5c: slt  x23, x2, x1 (1)
    emit(enc_r(7'h00, 1, 2, 3'b011, 24, 7'h33));      // 0x60: sltu x24, x2, x1 (0)
    // Aligned & unaligned stores and loads
    emit(enc_i(64, 0, 3'b000, 25, 7'h13));            // 0x64: addi x25, x0, 64
    emit(enc_s(0, 3, 25, 3'b010, 7'h23));             // 0x68: sw   x3, 0(x25)
    emit(enc_s(1, 2, 25, 3'b000, 7'h23));             // 0x6c: sb   x2, 1(x25) (unaligned byte)
    emit(enc_s(2, 5, 25, 3'b001, 7'h23));             // 0x70: sh   x5, 2(x25) (halfword)
    emit(enc_i(1, 25, 3'b000, 26, 7'h03));            // 0x74: lb   x26, 1(x25)
    emit(enc_i(1, 25, 3'b100, 27, 7'h03));            // 0x78: lbu  x27, 1(x25)
    emit(enc_i(2, 25, 3'b001, 28, 7'h03));            // 0x7c: lh   x28, 2(x25)
    emit(enc_i(2, 25, 3'b101, 29, 7'h03));            // 0x80: lhu  x29, 2(x25)
    emit(enc_i(1, 25, 3'b010, 30, 7'h03));            // 0x84: lw   x30, 1(x25) (unaligned word!)
    // Loop with BNE + MUL to exercise BHT prediction, mispredict on exit, dual-issue
    emit(enc_i(10, 0, 3'b000, 10, 7'h13));            // 0x88: addi x10, x0, 10
    emit(enc_i(0, 0, 3'b000, 11, 7'h13));             // 0x8c: addi x11, x0, 0
    // loop @ 0x90:
    emit(enc_r(7'h01, 10, 10, 3'b000, 12, 7'h33));    // 0x90: mul  x12, x10, x10
    emit(enc_r(7'h00, 12, 11, 3'b000, 11, 7'h33));    // 0x94: add  x11, x11, x12
    emit(enc_i(-1, 10, 3'b000, 10, 7'h13));           // 0x98: addi x10, x10, -1
    emit(enc_b(-12, 0, 10, 3'b001, 7'h63));           // 0x9c: bne  x10, x0, -12 (-> 0x90)
    // Function call via JAL + return via JALR (tests RAS)
    emit(enc_j(16, 1, 7'h6f));                        // 0xa0: jal  x1, +16 (-> 0xb0)
    emit(enc_i(0, 0, 3'b000, 0, 7'h0f));              // 0xa4: fence (NOP)
    emit(32'h00000073);                               // 0xa8: ecall (HALT)
    emit(enc_i(123, 0, 3'b000, 31, 7'h13));           // 0xac: speculative after ecall (must NOT commit!)
    // callee @ 0xb0:
    emit(enc_i(42, 11, 3'b000, 11, 7'h13));           // 0xb0: addi x11, x11, 42
    emit(enc_i(0, 1, 3'b000, 0, 7'h67));              // 0xb4: jalr x0, 0(x1) (ret)

    repeat (3) @(negedge clk);
    clk_rst = 0;
    fetch_valid = 1;
  end

  // Data memory synchronous write on retirement
  always @(posedge clk) if (!clk_rst && dmem_we) begin
    if (dmem_wmask[0]) dmem[(dmem_waddr + 0) & DMEM_MASK] <= dmem_wdata[7:0];
    if (dmem_wmask[1]) dmem[(dmem_waddr + 1) & DMEM_MASK] <= dmem_wdata[15:8];
    if (dmem_wmask[2]) dmem[(dmem_waddr + 2) & DMEM_MASK] <= dmem_wdata[23:16];
    if (dmem_wmask[3]) dmem[(dmem_waddr + 3) & DMEM_MASK] <= dmem_wdata[31:24];
  end

  // Random fetch_valid bubbles
  always @(negedge clk) if (!clk_rst) begin
    seed = seed * 32'd1664525 + 32'd1013904223;
    if (fetch_ready || !fetch_valid) fetch_valid = (cycles < 16) || (seed[31:29] != 3'd0);
  end

  // Golden sequential RV32IM reference checker
  reg [31:0] ref_pc = 32'd0;
  reg ref_halted = 1'b0;
  reg [31:0] inst, a, b, imm, val, next_ref_pc, ld_word, st_addr;
  reg [4:0]  rd, rs1, rs2;
  reg [6:0]  opc, f7;
  reg [2:0]  f3;
  reg [3:0]  exp_wmask;
  reg exp_we;
  reg [63:0] prod64;

  always @(posedge clk) if (!clk_rst) begin
    cycles = cycles + 1;
    if (cycles > 3000) $fatal(1, "timeout at ref_pc=0x%08x", ref_pc);
    if (dual_issue) dual = dual + 1;
    if (out_of_order) early = early + 1;
    if (redirect) redirects = redirects + 1;

    if (ref_halted) begin
      if (!halted) $fatal(1, "expected halted=1 after ecall retirement");
      if (commit || dmem_we || dmem_re) $fatal(1, "unexpected activity while halted");
      if (dual == 0 || early == 0 || redirects == 0)
        $fatal(1, "missing coverage: dual=%0d early=%0d redirects=%0d", dual, early, redirects);
      $display("PASS %0d retired, %0d cycles, %0d dual, %0d out of order, %0d redirects",
               retired, cycles, dual, early, redirects);
      $finish;
    end

    if (commit) begin
      inst = imem[ref_pc[9:2]];
      opc  = inst[6:0];
      rd   = inst[11:7];
      f3   = inst[14:12];
      rs1  = inst[19:15];
      rs2  = inst[24:20];
      f7   = inst[31:25];
      a    = ref_regs[rs1];
      b    = ref_regs[rs2];
      val  = 32'd0;
      next_ref_pc = ref_pc + 32'd4;
      exp_we = 1'b0;
      exp_wmask = 4'b0000;
      st_addr = 32'd0;

      case (opc)
        7'h37: val = {inst[31:12], 12'd0};
        7'h17: val = ref_pc + {inst[31:12], 12'd0};
        7'h6f: begin
          imm = {{11{inst[31]}}, inst[31], inst[19:12], inst[20], inst[30:21], 1'b0};
          val = ref_pc + 32'd4;
          next_ref_pc = ref_pc + imm;
        end
        7'h67: begin
          imm = {{20{inst[31]}}, inst[31:20]};
          val = ref_pc + 32'd4;
          next_ref_pc = (a + imm) & 32'hFFFFFFFE;
        end
        7'h63: begin
          rd = 5'd0;
          imm = {{19{inst[31]}}, inst[31], inst[7], inst[30:25], inst[11:8], 1'b0};
          case (f3)
            3'b000: if (a == b) next_ref_pc = ref_pc + imm;
            3'b001: if (a != b) next_ref_pc = ref_pc + imm;
            3'b100: if ($signed(a) < $signed(b)) next_ref_pc = ref_pc + imm;
            3'b101: if ($signed(a) >= $signed(b)) next_ref_pc = ref_pc + imm;
            3'b110: if (a < b) next_ref_pc = ref_pc + imm;
            3'b111: if (a >= b) next_ref_pc = ref_pc + imm;
          endcase
        end
        7'h03: begin
          imm = {{20{inst[31]}}, inst[31:20]};
          ld_word = {
            ref_dmem[(a + imm + 3) & DMEM_MASK],
            ref_dmem[(a + imm + 2) & DMEM_MASK],
            ref_dmem[(a + imm + 1) & DMEM_MASK],
            ref_dmem[(a + imm + 0) & DMEM_MASK]
          };
          case (f3)
            3'b000: val = {{24{ld_word[7]}}, ld_word[7:0]};
            3'b001: val = {{16{ld_word[15]}}, ld_word[15:0]};
            3'b010: val = ld_word;
            3'b100: val = {24'd0, ld_word[7:0]};
            3'b101: val = {16'd0, ld_word[15:0]};
          endcase
        end
        7'h23: begin
          rd = 5'd0;
          imm = {{20{inst[31]}}, inst[31:25], inst[11:7]};
          st_addr = a + imm;
          val = b;
          exp_we = 1'b1;
          case (f3)
            3'b000: begin
              exp_wmask = 4'b0001;
              ref_dmem[(st_addr + 0) & DMEM_MASK] = b[7:0];
            end
            3'b001: begin
              exp_wmask = 4'b0011;
              ref_dmem[(st_addr + 0) & DMEM_MASK] = b[7:0];
              ref_dmem[(st_addr + 1) & DMEM_MASK] = b[15:8];
            end
            3'b010: begin
              exp_wmask = 4'b1111;
              ref_dmem[(st_addr + 0) & DMEM_MASK] = b[7:0];
              ref_dmem[(st_addr + 1) & DMEM_MASK] = b[15:8];
              ref_dmem[(st_addr + 2) & DMEM_MASK] = b[23:16];
              ref_dmem[(st_addr + 3) & DMEM_MASK] = b[31:24];
            end
          endcase
        end
        7'h13: begin
          imm = {{20{inst[31]}}, inst[31:20]};
          case (f3)
            3'b000: val = a + imm;
            3'b001: val = a << imm[4:0];
            3'b010: val = ($signed(a) < $signed(imm)) ? 32'd1 : 32'd0;
            3'b011: val = (a < imm) ? 32'd1 : 32'd0;
            3'b100: val = a ^ imm;
            3'b101: begin
              if (f7 == 7'h20) val = $signed(a) >>> imm[4:0];
              else val = a >> imm[4:0];
            end
            3'b110: val = a | imm;
            3'b111: val = a & imm;
          endcase
        end
        7'h33: begin
          if (f7 == 7'h01) begin
            case (f3)
              3'b000: val = a * b;
              3'b001: begin
                prod64 = {{32{a[31]}}, a} * {{32{b[31]}}, b};
                val = prod64[63:32];
              end
              3'b010: begin
                prod64 = {{32{a[31]}}, a} * {32'd0, b};
                val = prod64[63:32];
              end
              3'b011: begin
                prod64 = {32'd0, a} * {32'd0, b};
                val = prod64[63:32];
              end
              3'b100: begin
                if (b == 32'd0) val = 32'hFFFFFFFF;
                else if (a == 32'h80000000 && b == 32'hFFFFFFFF) val = 32'h80000000;
                else val = $signed(a) / $signed(b);
              end
              3'b101: val = (b == 32'd0) ? 32'hFFFFFFFF : (a / b);
              3'b110: begin
                if (b == 32'd0) val = a;
                else if (a == 32'h80000000 && b == 32'hFFFFFFFF) val = 32'd0;
                else val = $signed(a) % $signed(b);
              end
              3'b111: val = (b == 32'd0) ? a : (a % b);
            endcase
          end else begin
            case (f3)
              3'b000: val = (f7 == 7'h20) ? (a - b) : (a + b);
              3'b001: val = a << b[4:0];
              3'b010: val = ($signed(a) < $signed(b)) ? 32'd1 : 32'd0;
              3'b011: val = (a < b) ? 32'd1 : 32'd0;
              3'b100: val = a ^ b;
              3'b101: begin
                if (f7 == 7'h20) val = $signed(a) >>> b[4:0];
                else val = a >> b[4:0];
              end
              3'b110: val = a | b;
              3'b111: val = a & b;
            endcase
          end
        end
        7'h0f: rd = 5'd0;
        7'h73: begin
          rd = 5'd0;
          ref_halted = 1'b1;
        end
        default: rd = 5'd0;
      endcase

      if (commit_pc !== ref_pc || commit_rd !== rd || (rd != 0 && commit_data !== val))
        $fatal(1, "cycle %0d mismatch: expected pc=%08x rd=%0d val=%08x, got pc=%08x rd=%0d val=%08x",
               cycles, ref_pc, rd, val, commit_pc, commit_rd, commit_data);
      if (dmem_we !== exp_we || dmem_wmask !== exp_wmask ||
          (exp_we && (dmem_waddr !== st_addr || dmem_wdata !== val)))
        $fatal(1, "cycle %0d store mismatch: expected we=%b mask=%b addr=%08x data=%08x, got we=%b mask=%b addr=%08x data=%08x",
               cycles, exp_we, exp_wmask, st_addr, val, dmem_we, dmem_wmask, dmem_waddr, dmem_wdata);

      if (rd != 0) ref_regs[rd] = val;
      ref_pc = next_ref_pc;
      retired = retired + 1;
    end
  end
endmodule
