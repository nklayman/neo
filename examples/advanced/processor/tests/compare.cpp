// Replay tb.sv's Icarus stimuli through the generated native simulator.
#include "Top.sim.hpp"
#include <cstdio>
#include <iostream>
#include <sstream>
#include <string>
#include <tuple>
#include <vector>

int main() {
    TopSim dut;
    std::vector<TopSim::Inputs> inputs;
    std::vector<TopSim::Outputs> expected;
    for (int i = 0; i < 3; ++i) dut.step_reset();

    unsigned cycles = 0, retired = 0;
    std::string line;
    while (std::getline(std::cin, line)) {
        unsigned n, pc, valid, insn, ready, dual, early, commit, redirect, commit_pc, rd, data;
        if (line.starts_with("PASS ")) {
            unsigned expected_retired, expected_cycles;
            if (std::sscanf(line.c_str(), "PASS %u retired, %u cycles", &expected_retired,
                            &expected_cycles) == 2 && retired && expected_retired == retired &&
                expected_cycles == cycles) {
                TopSim batch;
                for (int i = 0; i < 3; ++i) batch.step_reset();
                std::vector<TopSim::Outputs> actual(cycles);
                batch.step_batch(inputs.data(), actual.data(), cycles);
                auto fields = [](const TopSim::Outputs& o) {
                    return std::tie(o.pc, o.fetch_ready, o.commit, o.commit_pc, o.commit_rd,
                                    o.commit_data, o.redirect, o.dual_issue, o.out_of_order);
                };
                for (unsigned i = 0; i < cycles; ++i) {
                    if (fields(actual[i]) != fields(expected[i])) {
                        std::cerr << "Batch diverged from scalar after edge " << i + 1 << '\n';
                        return 1;
                    }
                }
                return 0;
            }
            break;
        }
        std::istringstream row(line);
        std::string marker, extra;
        if (!(row >> marker >> n >> std::hex >> pc >> valid >> insn >> ready >> dual >> early
                  >> commit >> redirect >> commit_pc >> rd >> data) ||
            marker != "TRACE" || (row >> extra) || n != ++cycles) {
            std::cerr << "Invalid CPU trace line: " << line << '\n';
            return 1;
        }
        dut.fetch_valid = valid;
        dut.insn = insn;
        dut.eval_comb();
        if (dut.pc != pc || dut.fetch_ready != ready || dut.dual_issue != dual ||
            dut.out_of_order != early || dut.commit != commit || dut.redirect != redirect ||
            (commit && (dut.commit_pc != commit_pc || dut.commit_rd != rd || dut.commit_data != data))) {
            std::cerr << "Icarus " << line << '\n';
            std::fprintf(stderr, "Native TRACE %u %08x %u %08x %u %u %u %u %u %08x %02x %08x\n",
                         n, dut.pc, valid, insn, dut.fetch_ready, dut.dual_issue, dut.out_of_order,
                         dut.commit, dut.redirect, dut.commit_pc, dut.commit_rd, dut.commit_data);
            return 1;
        }
        retired += commit;
        inputs.push_back({dut.fetch_valid, dut.insn});
        dut.step();
        // The batch API returns outputs after the edge, while Icarus samples before it.
        expected.push_back({dut.pc, dut.fetch_ready, dut.commit, dut.commit_pc, dut.commit_rd,
                            dut.commit_data, dut.redirect, dut.dual_issue, dut.out_of_order});
    }
    std::cerr << "Incomplete CPU trace after " << cycles << " cycles, " << retired << " retirements\n";
    return 1;
}
