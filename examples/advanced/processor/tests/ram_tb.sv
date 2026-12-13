module tb;
  reg clk = 0;
  reg [2:0] ra = 3;
  reg [5:0] wa = {3'd3,3'd3};
  reg [63:0] d = 64'h11223344_aabbccdd;
  reg [7:0] en = 8'b0011_1110;
  wire [31:0] q, single;
  Top dut(.*);
  task tick;
    #2; clk = 1; #1; clk = 0;
  endtask
  initial begin
    // Synchronous read sees old data. Overlapping bytes use the higher port.
    tick;
    if (q !== 0 || single !== 32'haabbcc00) $fatal;
    en = 0;
    tick;
    if (q !== 32'haabb3344) $fatal;
    ra = 6;
    wa = {3'd7,3'd6};
    en = 8'hff;
    tick;
    if (q !== 0 || single !== 32'haabbccdd) $fatal;
    en = 0;
    ra = 3;
    tick;
    if (q !== 32'haabb3344) $fatal;
    $display("PASS ram");
  end
endmodule
