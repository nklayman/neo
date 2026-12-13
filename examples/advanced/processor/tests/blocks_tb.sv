module tb;
  reg clk = 0, clk_rst = 1, accept = 0, allocate = 1, flush = 0, deq_ready = 0;
  reg [2:0] request = 7, released = 0;
  reg [8:0] enq_req = {8'hff, 1'b1};
  wire [8:0] deq_req;
  wire enq_ready;
  wire [2:0] granted, allocated;
  wire [1:0] available;
  Top dut(.*);
  task tick;
    #2; clk = 1; #1; clk = 0; #1;
  endtask
  initial begin
    tick;
    clk_rst = 0;
    if (available !== 3 || granted !== 1 || allocated !== 1 || !enq_ready) $fatal;
    tick;
    if (available !== 2 || granted !== 1 || allocated !== 2 || enq_ready) $fatal;
    enq_req = {8'h12, 1'b1};
    accept = 1;
    tick;
    if (granted !== 2 || allocated !== 4 || deq_req !== 9'h1ff) $fatal;
    deq_ready = 1;
    tick;
    if (granted !== 4 || allocated !== 0 || available !== 0 || deq_req !== enq_req) $fatal;
    flush = 1;
    released = 3;
    #1;
    if (enq_ready || deq_req[0]) $fatal;
    tick;
    flush = 0;
    released = 0;
    #1;
    if (granted !== 1 || allocated !== 1 || available !== 2 || deq_req[0]) $fatal;
    $display("PASS blocks");
  end
endmodule
