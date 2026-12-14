// Replay Icarus post-edge samples. Each executable measures one stepping API.
#include <algorithm>
#include <chrono>
#include <cstdint>
#include <iostream>
#include <vector>

#ifdef BENCH_VERILATOR
#include "VTop.h"
using Model = VTop;
struct Input {
    uint8_t fetch_valid;
    uint32_t insn;
};
struct Output {
    uint32_t pc;
    uint8_t fetch_ready, commit;
    uint32_t commit_pc;
    uint8_t commit_rd;
    uint32_t commit_data;
    uint8_t redirect, dual_issue, out_of_order;
};

static void tick(Model& m) {
    m.clk = 0;
    m.eval();
    m.clk = 1;
    m.eval();
}
#else
#include "Top.sim.hpp"
using Model = TopSim;
using Input = Model::Inputs;
using Output = Model::Outputs;
#endif

static void replay(Model& m, const std::vector<Input>& in, std::vector<Output>& out) {
#ifdef BENCH_BATCH
    m.step_batch(in.data(), out.data(), in.size());
#else
    for (size_t i = 0; i < in.size(); ++i) {
        m.fetch_valid = in[i].fetch_valid;
        m.insn = in[i].insn;
#ifdef BENCH_VERILATOR
        tick(m);
#else
        m.step();
#endif
        out[i] = {m.pc, m.fetch_ready, m.commit, m.commit_pc, m.commit_rd,
                  m.commit_data, m.redirect, m.dual_issue, m.out_of_order};
    }
#endif
}

int main() {
    unsigned cycles, repeats;
    if (!(std::cin >> cycles >> repeats) || !cycles || !repeats) return 2;
    std::vector<Input> in(cycles);
    std::vector<Output> expected(cycles), actual(cycles);
    for (unsigned i = 0; i < cycles; ++i) {
        unsigned valid, ready, commit, rd, redirect, dual, early;
        auto& o = expected[i];
        if (!(std::cin >> std::hex >> valid >> in[i].insn >> o.pc >> ready >> commit
                       >> o.commit_pc >> rd >> o.commit_data >> redirect >> dual >> early)) {
            std::cerr << "Invalid Icarus sample at edge " << i + 1 << '\n';
            return 2;
        }
        in[i].fetch_valid = valid;
        o.fetch_ready = ready;
        o.commit = commit;
        o.commit_rd = rd;
        o.redirect = redirect;
        o.dual_issue = dual;
        o.out_of_order = early;
    }
#ifdef BENCH_VERILATOR
    Verilated::threadContextp()->threads(1);
#endif
    using namespace std::chrono;
    nanoseconds elapsed{};
    for (unsigned r = 0; r <= repeats; ++r) {
        // Reset leaves RAM intact. Reconstruct the model for every replay.
        Model m;
#ifdef BENCH_VERILATOR
        m.clk_rst = 1;
        for (int i = 0; i < 3; ++i) tick(m);
        m.clk_rst = 0;
#else
        for (int i = 0; i < 3; ++i) m.step_reset();
#endif
        std::fill(actual.begin(), actual.end(), Output{.pc = UINT32_MAX});
        const auto start = steady_clock::now();
        replay(m, in, actual);
        const auto end = steady_clock::now();
        if (r != 0) elapsed += duration_cast<nanoseconds>(end - start);

        for (unsigned i = 0; i < cycles; ++i) {
            const auto& a = actual[i];
            const auto& b = expected[i];
            if (a.pc != b.pc || a.fetch_ready != b.fetch_ready || a.commit != b.commit ||
                a.commit_pc != b.commit_pc || a.commit_rd != b.commit_rd ||
                a.commit_data != b.commit_data || a.redirect != b.redirect ||
                a.dual_issue != b.dual_issue || a.out_of_order != b.out_of_order) {
                std::cerr << "Icarus mismatch after edge " << i + 1 << " on replay " << r << '\n';
                return 1;
            }
        }
    }
    std::cout << elapsed.count() << '\n';
}
