// Exhaustive RV32IM Out-of-Order CPU verification & benchmark harness.
// Supports both Neo native C++20 simulator (default: Top.sim.hpp) and Verilator (-DSIM_VERILATOR).
// Verifies 100% retirement-by-retirement match against a golden sequential RV32IM interpreter
// and 100% cycle-by-cycle output equivalence between neo-sim and Verilator.

#include <algorithm>
#include <array>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <fstream>
#include <iostream>
#include <string>
#include <vector>

#ifdef SIM_VERILATOR
#include "VTop.h"
using Model = VTop;
static constexpr const char* kSimName = "Verilator";
#else
#include "Top.sim.hpp"
using Model = TopSim;
static constexpr const char* kSimName = "neo-sim";
#endif

static constexpr uint32_t kMemSize = 65536;
static constexpr uint32_t kMemMask = kMemSize - 1;

// ---------------------------------------------------------------------------
// RV32IM instruction encoders for hand-crafted ISA & hazard tests
// ---------------------------------------------------------------------------
static inline uint32_t enc_r(uint32_t f7, uint32_t rs2, uint32_t rs1, uint32_t f3, uint32_t rd, uint32_t op = 0x33) {
    return ((f7 & 0x7Fu) << 25) | ((rs2 & 0x1Fu) << 20) | ((rs1 & 0x1Fu) << 15) |
           ((f3 & 0x7u) << 12) | ((rd & 0x1Fu) << 7) | (op & 0x7Fu);
}
static inline uint32_t enc_i(int32_t imm, uint32_t rs1, uint32_t f3, uint32_t rd, uint32_t op) {
    return ((uint32_t(imm) & 0xFFFu) << 20) | ((rs1 & 0x1Fu) << 15) |
           ((f3 & 0x7u) << 12) | ((rd & 0x1Fu) << 7) | (op & 0x7Fu);
}
static inline uint32_t enc_s(int32_t imm, uint32_t rs2, uint32_t rs1, uint32_t f3, uint32_t op = 0x23) {
    uint32_t u = uint32_t(imm);
    return (((u >> 5) & 0x7Fu) << 25) | ((rs2 & 0x1Fu) << 20) | ((rs1 & 0x1Fu) << 15) |
           ((f3 & 0x7u) << 12) | ((u & 0x1Fu) << 7) | (op & 0x7Fu);
}
static inline uint32_t enc_b(int32_t imm, uint32_t rs2, uint32_t rs1, uint32_t f3, uint32_t op = 0x63) {
    uint32_t u = uint32_t(imm);
    return (((u >> 12) & 1u) << 31) | (((u >> 5) & 0x3Fu) << 25) | ((rs2 & 0x1Fu) << 20) |
           ((rs1 & 0x1Fu) << 15) | ((f3 & 0x7u) << 12) | (((u >> 1) & 0xFu) << 8) |
           (((u >> 11) & 1u) << 7) | (op & 0x7Fu);
}
static inline uint32_t enc_u(uint32_t imm, uint32_t rd, uint32_t op) {
    return (imm & 0xFFFFF000u) | ((rd & 0x1Fu) << 7) | (op & 0x7Fu);
}
static inline uint32_t enc_j(int32_t imm, uint32_t rd, uint32_t op = 0x6F) {
    uint32_t u = uint32_t(imm);
    return (((u >> 20) & 1u) << 31) | (((u >> 1) & 0x3FFu) << 21) | (((u >> 11) & 1u) << 20) |
           (((u >> 12) & 0xFFu) << 12) | ((rd & 0x1Fu) << 7) | (op & 0x7Fu);
}

static inline void emit_li(std::vector<uint32_t>& p, uint32_t rd, uint32_t val) {
    int32_t lo = int32_t(int16_t(val & 0xFFFu) << 4) >> 4;
    uint32_t hi = val - uint32_t(lo);
    if (hi != 0) {
        p.push_back(enc_u(hi, rd, 0x37));
        if (lo != 0) p.push_back(enc_i(lo, rd, 0, rd, 0x13));
    } else {
        p.push_back(enc_i(lo, 0, 0, rd, 0x13));
    }
}

// ---------------------------------------------------------------------------
// Unified byte-addressed memory helper (aligned & unaligned little-endian)
// ---------------------------------------------------------------------------
struct FlatMem {
    std::vector<uint8_t> bytes;
    FlatMem() : bytes(kMemSize, 0) {}

    void load_words(const std::vector<uint32_t>& words, uint32_t base = 0) {
        std::fill(bytes.begin(), bytes.end(), 0);
        for (size_t i = 0; i < words.size(); ++i) {
            uint32_t a = (base + uint32_t(i) * 4u) & kMemMask;
            uint32_t w = words[i];
            bytes[(a + 0) & kMemMask] = uint8_t(w & 0xFFu);
            bytes[(a + 1) & kMemMask] = uint8_t((w >> 8) & 0xFFu);
            bytes[(a + 2) & kMemMask] = uint8_t((w >> 16) & 0xFFu);
            bytes[(a + 3) & kMemMask] = uint8_t((w >> 24) & 0xFFu);
        }
    }

    inline uint32_t read32(uint32_t addr) const {
        return uint32_t(bytes[(addr + 0) & kMemMask]) |
               (uint32_t(bytes[(addr + 1) & kMemMask]) << 8) |
               (uint32_t(bytes[(addr + 2) & kMemMask]) << 16) |
               (uint32_t(bytes[(addr + 3) & kMemMask]) << 24);
    }

    inline void write_masked(uint32_t addr, uint32_t data, uint8_t mask) {
        if (mask & 1u) bytes[(addr + 0) & kMemMask] = uint8_t(data & 0xFFu);
        if (mask & 2u) bytes[(addr + 1) & kMemMask] = uint8_t((data >> 8) & 0xFFu);
        if (mask & 4u) bytes[(addr + 2) & kMemMask] = uint8_t((data >> 16) & 0xFFu);
        if (mask & 8u) bytes[(addr + 3) & kMemMask] = uint8_t((data >> 24) & 0xFFu);
    }
};

// ---------------------------------------------------------------------------
// Golden sequential RV32IM ISA reference interpreter
// ---------------------------------------------------------------------------
struct RetireExpect {
    uint32_t pc = 0;
    uint8_t  rd = 0;
    uint32_t val = 0;
    bool     mem_we = false;
    uint32_t mem_addr = 0;
    uint32_t mem_data = 0;
    uint8_t  mem_wmask = 0;
    bool     halted = false;
};

struct GoldenRV32IM {
    uint32_t pc = 0;
    std::array<uint32_t, 32> regs{};
    FlatMem mem;
    bool halted = false;

    void reset(const std::vector<uint32_t>& prog) {
        pc = 0;
        regs.fill(0);
        mem.load_words(prog);
        halted = false;
    }

    static inline int32_t sext(uint32_t v, int bits) {
        int shift = 32 - bits;
        return int32_t(v << shift) >> shift;
    }

    RetireExpect step() {
        RetireExpect e{};
        e.pc = pc;
        uint32_t insn = mem.read32(pc);
        uint32_t opc = insn & 0x7Fu;
        uint32_t rd  = (insn >> 7) & 0x1Fu;
        uint32_t f3  = (insn >> 12) & 0x7u;
        uint32_t rs1 = (insn >> 15) & 0x1Fu;
        uint32_t rs2 = (insn >> 20) & 0x1Fu;
        uint32_t f7  = (insn >> 25) & 0x7Fu;

        uint32_t a = regs[rs1];
        uint32_t b = regs[rs2];
        uint32_t next_pc = pc + 4u;
        uint32_t val = 0;
        bool writes_rd = false;

        switch (opc) {
            case 0x37: { // LUI
                val = insn & 0xFFFFF000u;
                writes_rd = true;
                break;
            }
            case 0x17: { // AUIPC
                val = pc + (insn & 0xFFFFF000u);
                writes_rd = true;
                break;
            }
            case 0x6F: { // JAL
                uint32_t raw = (((insn >> 31) & 1u) << 20) |
                               (((insn >> 12) & 0xFFu) << 12) |
                               (((insn >> 20) & 1u) << 11) |
                               (((insn >> 21) & 0x3FFu) << 1);
                int32_t imm = sext(raw, 21);
                val = pc + 4u;
                next_pc = pc + uint32_t(imm);
                writes_rd = true;
                break;
            }
            case 0x67: { // JALR
                if (f3 == 0) {
                    int32_t imm = sext(insn >> 20, 12);
                    val = pc + 4u;
                    next_pc = (a + uint32_t(imm)) & 0xFFFFFFFEu;
                    writes_rd = true;
                }
                break;
            }
            case 0x63: { // BRANCH
                uint32_t raw = (((insn >> 31) & 1u) << 12) |
                               (((insn >> 7) & 1u) << 11) |
                               (((insn >> 25) & 0x3Fu) << 5) |
                               (((insn >> 8) & 0xFu) << 1);
                int32_t imm = sext(raw, 13);
                bool take = false;
                switch (f3) {
                    case 0: take = (a == b); break;
                    case 1: take = (a != b); break;
                    case 4: take = (int32_t(a) < int32_t(b)); break;
                    case 5: take = (int32_t(a) >= int32_t(b)); break;
                    case 6: take = (a < b); break;
                    case 7: take = (a >= b); break;
                    default: break;
                }
                if (take) next_pc = pc + uint32_t(imm);
                break;
            }
            case 0x03: { // LOAD
                int32_t imm = sext(insn >> 20, 12);
                uint32_t addr = a + uint32_t(imm);
                uint32_t w = mem.read32(addr);
                switch (f3) {
                    case 0: val = uint32_t(sext(w & 0xFFu, 8)); writes_rd = true; break;
                    case 1: val = uint32_t(sext(w & 0xFFFFu, 16)); writes_rd = true; break;
                    case 2: val = w; writes_rd = true; break;
                    case 4: val = w & 0xFFu; writes_rd = true; break;
                    case 5: val = w & 0xFFFFu; writes_rd = true; break;
                    default: break;
                }
                break;
            }
            case 0x23: { // STORE
                uint32_t raw = (((insn >> 25) & 0x7Fu) << 5) | ((insn >> 7) & 0x1Fu);
                int32_t imm = sext(raw, 12);
                uint32_t addr = a + uint32_t(imm);
                uint8_t mask = 0;
                if (f3 == 0) mask = 0x1;
                else if (f3 == 1) mask = 0x3;
                else if (f3 == 2) mask = 0xF;
                if (mask) {
                    e.mem_we = true;
                    e.mem_addr = addr;
                    e.mem_data = b;
                    e.mem_wmask = mask;
                    mem.write_masked(addr, b, mask);
                }
                break;
            }
            case 0x13: { // OP-IMM
                int32_t imm = sext(insn >> 20, 12);
                uint32_t uimm = uint32_t(imm);
                uint32_t sh = uimm & 31u;
                switch (f3) {
                    case 0: val = a + uimm; writes_rd = true; break;
                    case 1: if (f7 == 0x00) { val = a << sh; writes_rd = true; } break;
                    case 2: val = (int32_t(a) < imm) ? 1u : 0u; writes_rd = true; break;
                    case 3: val = (a < uimm) ? 1u : 0u; writes_rd = true; break;
                    case 4: val = a ^ uimm; writes_rd = true; break;
                    case 5:
                        if (f7 == 0x00) { val = a >> sh; writes_rd = true; }
                        else if (f7 == 0x20) { val = uint32_t(int32_t(a) >> sh); writes_rd = true; }
                        break;
                    case 6: val = a | uimm; writes_rd = true; break;
                    case 7: val = a & uimm; writes_rd = true; break;
                }
                break;
            }
            case 0x33: { // OP & M extension
                if (f7 == 0x01) {
                    writes_rd = true;
                    switch (f3) {
                        case 0: val = a * b; break;
                        case 1: val = uint32_t((int64_t(int32_t(a)) * int64_t(int32_t(b))) >> 32); break;
                        case 2: val = uint32_t((int64_t(int32_t(a)) * int64_t(uint64_t(b))) >> 32); break;
                        case 3: val = uint32_t((uint64_t(a) * uint64_t(b)) >> 32); break;
                        case 4:
                            if (b == 0) val = 0xFFFFFFFFu;
                            else if (a == 0x80000000u && b == 0xFFFFFFFFu) val = 0x80000000u;
                            else val = uint32_t(int32_t(a) / int32_t(b));
                            break;
                        case 5: val = (b == 0) ? 0xFFFFFFFFu : (a / b); break;
                        case 6:
                            if (b == 0) val = a;
                            else if (a == 0x80000000u && b == 0xFFFFFFFFu) val = 0u;
                            else val = uint32_t(int32_t(a) % int32_t(b));
                            break;
                        case 7: val = (b == 0) ? a : (a % b); break;
                    }
                } else if (f7 == 0x00) {
                    writes_rd = true;
                    switch (f3) {
                        case 0: val = a + b; break;
                        case 1: val = a << (b & 31u); break;
                        case 2: val = (int32_t(a) < int32_t(b)) ? 1u : 0u; break;
                        case 3: val = (a < b) ? 1u : 0u; break;
                        case 4: val = a ^ b; break;
                        case 5: val = a >> (b & 31u); break;
                        case 6: val = a | b; break;
                        case 7: val = a & b; break;
                    }
                } else if (f7 == 0x20) {
                    if (f3 == 0) { val = a - b; writes_rd = true; }
                    else if (f3 == 5) { val = uint32_t(int32_t(a) >> (b & 31u)); writes_rd = true; }
                }
                break;
            }
            case 0x0F: // FENCE
                break;
            case 0x73: { // SYSTEM
                if (f3 == 0 && rs1 == 0 && rd == 0 && ((insn >> 20) == 0 || (insn >> 20) == 1)) {
                    halted = true;
                    e.halted = true;
                }
                break;
            }
            default:
                break;
        }

        e.rd = writes_rd ? uint8_t(rd) : 0;
        e.val = val;
        if (writes_rd && rd != 0) regs[rd] = val;
        pc = next_pc;
        return e;
    }
};

// ---------------------------------------------------------------------------
// Cycle-by-cycle output snapshot for cross-simulator verification
// ---------------------------------------------------------------------------
struct CycleSnap {
    uint32_t pc;
    uint32_t dmem_raddr;
    uint32_t dmem_waddr;
    uint32_t dmem_wdata;
    uint32_t commit_pc;
    uint32_t commit_data;
    uint8_t  fetch_ready;
    uint8_t  dmem_re;
    uint8_t  dmem_we;
    uint8_t  dmem_wmask;
    uint8_t  commit;
    uint8_t  commit_rd;
    uint8_t  redirect;
    uint8_t  halted;
    uint8_t  dual_issue;
    uint8_t  out_of_order;

    bool operator==(const CycleSnap& o) const {
        return std::memcmp(this, &o, sizeof(CycleSnap)) == 0;
    }
};

static inline uint64_t fnv_mix(uint64_t h, uint64_t v) {
    h ^= v;
    h *= 1099511628211ULL;
    return h;
}

static inline CycleSnap sample_dut(const Model& dut) {
    CycleSnap s{};
    s.pc           = dut.pc;
    s.dmem_raddr   = dut.dmem_raddr;
    s.dmem_waddr   = dut.dmem_waddr;
    s.dmem_wdata   = dut.dmem_wdata;
    s.commit_pc    = dut.commit_pc;
    s.commit_data  = dut.commit_data;
    s.fetch_ready  = dut.fetch_ready & 1u;
    s.dmem_re      = dut.dmem_re & 1u;
    s.dmem_we      = dut.dmem_we & 1u;
    s.dmem_wmask   = dut.dmem_wmask & 0xFu;
    s.commit       = dut.commit & 1u;
    s.commit_rd    = dut.commit_rd & 0x1Fu;
    s.redirect     = dut.redirect & 1u;
    s.halted       = dut.halted & 1u;
    s.dual_issue   = dut.dual_issue & 1u;
    s.out_of_order = dut.out_of_order & 1u;
    return s;
}

static inline void reset_dut(Model& dut) {
#ifdef SIM_VERILATOR
    dut.clk_rst = 1;
    dut.fetch_valid = 0;
    dut.insn = 0;
    dut.dmem_rdata = 0;
    for (int i = 0; i < 3; ++i) {
        dut.clk = 0; dut.eval();
        dut.clk = 1; dut.eval();
    }
    dut.clk_rst = 0;
    dut.clk = 0; dut.eval();
#else
    dut.fetch_valid = 0;
    dut.insn = 0;
    dut.dmem_rdata = 0;
    for (int i = 0; i < 3; ++i) dut.step_reset();
#endif
}

static inline void step_dut(Model& dut) {
#ifdef SIM_VERILATOR
    dut.clk = 0; dut.eval();
    dut.clk = 1; dut.eval();
#else
    dut.step();
#endif
}

// ---------------------------------------------------------------------------
// Test suite runner (golden verification + cycle trace hash/dump/verify)
// ---------------------------------------------------------------------------
struct RunStats {
    uint64_t cycles = 0;
    uint64_t retired = 0;
    uint64_t redirects = 0;
    uint64_t dual = 0;
    uint64_t ooo = 0;
    uint64_t hash = 14695981039346656037ULL;
    uint32_t a0 = 0;
};

static RunStats run_verified(const std::string& name,
                             const std::vector<uint32_t>& prog,
                             bool random_bubbles,
                             uint64_t max_cycles,
                             std::ofstream* trace_out,
                             std::ifstream* trace_in) {
    Model dut;
    reset_dut(dut);

    FlatMem dut_mem;
    dut_mem.load_words(prog);

    GoldenRV32IM ref;
    ref.reset(prog);

    RunStats st{};
    uint32_t lfsr = 0xACE1BEEFu;
    uint8_t cur_valid = 1;
    bool saw_halt_retire = false;
    int post_halt_cycles = 0;

    for (uint64_t cyc = 1; cyc <= max_cycles; ++cyc) {
        CycleSnap snap = sample_dut(dut);

        // Hash every cycle's complete 16-port output state
        st.hash = fnv_mix(st.hash, snap.pc);
        st.hash = fnv_mix(st.hash, (uint64_t(snap.dmem_raddr) << 32) | snap.dmem_waddr);
        st.hash = fnv_mix(st.hash, (uint64_t(snap.dmem_wdata) << 32) | snap.commit_pc);
        st.hash = fnv_mix(st.hash, snap.commit_data);
        uint64_t flags = uint64_t(snap.fetch_ready) |
                         (uint64_t(snap.dmem_re) << 1) |
                         (uint64_t(snap.dmem_we) << 2) |
                         (uint64_t(snap.dmem_wmask) << 3) |
                         (uint64_t(snap.commit) << 7) |
                         (uint64_t(snap.commit_rd) << 8) |
                         (uint64_t(snap.redirect) << 13) |
                         (uint64_t(snap.halted) << 14) |
                         (uint64_t(snap.dual_issue) << 15) |
                         (uint64_t(snap.out_of_order) << 16);
        st.hash = fnv_mix(st.hash, flags);

        if (trace_out) {
            trace_out->write(reinterpret_cast<const char*>(&snap), sizeof(snap));
        }
        if (trace_in) {
            CycleSnap expected_snap{};
            if (!trace_in->read(reinterpret_cast<char*>(&expected_snap), sizeof(expected_snap))) {
                std::fprintf(stderr, "[%s] %s: trace file ended early at cycle %llu\n",
                             kSimName, name.c_str(), (unsigned long long)cyc);
                std::exit(1);
            }
            if (!(snap == expected_snap)) {
                std::fprintf(stderr,
                    "[%s] %s: CYCLE-BY-CYCLE MISMATCH vs reference trace at cycle %llu!\n"
                    "  got: pc=%08x ready=%u re=%u ra=%08x we=%u wa=%08x wd=%08x wm=%x cmt=%u cpc=%08x crd=%u cd=%08x red=%u hlt=%u dual=%u ooo=%u\n"
                    "  exp: pc=%08x ready=%u re=%u ra=%08x we=%u wa=%08x wd=%08x wm=%x cmt=%u cpc=%08x crd=%u cd=%08x red=%u hlt=%u dual=%u ooo=%u\n",
                    kSimName, name.c_str(), (unsigned long long)cyc,
                    snap.pc, snap.fetch_ready, snap.dmem_re, snap.dmem_raddr, snap.dmem_we, snap.dmem_waddr, snap.dmem_wdata, snap.dmem_wmask,
                    snap.commit, snap.commit_pc, snap.commit_rd, snap.commit_data, snap.redirect, snap.halted, snap.dual_issue, snap.out_of_order,
                    expected_snap.pc, expected_snap.fetch_ready, expected_snap.dmem_re, expected_snap.dmem_raddr, expected_snap.dmem_we, expected_snap.dmem_waddr, expected_snap.dmem_wdata, expected_snap.dmem_wmask,
                    expected_snap.commit, expected_snap.commit_pc, expected_snap.commit_rd, expected_snap.commit_data, expected_snap.redirect, expected_snap.halted, expected_snap.dual_issue, expected_snap.out_of_order);
                std::exit(1);
            }
        }

        if (snap.dual_issue) ++st.dual;
        if (snap.out_of_order) ++st.ooo;
        if (snap.redirect) ++st.redirects;

        if (saw_halt_retire) {
            if (!snap.halted) {
                std::fprintf(stderr, "[%s] %s: expected halted=1 after halt retire at cycle %llu\n",
                             kSimName, name.c_str(), (unsigned long long)cyc);
                std::exit(1);
            }
            if (snap.commit || snap.dmem_we || snap.dmem_re || snap.fetch_ready) {
                std::fprintf(stderr, "[%s] %s: unexpected activity while halted at cycle %llu\n",
                             kSimName, name.c_str(), (unsigned long long)cyc);
                std::exit(1);
            }
            if (++post_halt_cycles >= 3) {
                st.cycles = cyc - 3;
                st.a0 = ref.regs[10];
                // Verify entire RAM matches golden RAM byte-for-byte
                if (dut_mem.bytes != ref.mem.bytes) {
                    std::fprintf(stderr, "[%s] %s: final RAM contents diverge from golden model!\n",
                                 kSimName, name.c_str());
                    std::exit(1);
                }
                return st;
            }
        } else {
            if (snap.halted) {
                std::fprintf(stderr, "[%s] %s: premature halted=1 at cycle %llu\n",
                             kSimName, name.c_str(), (unsigned long long)cyc);
                std::exit(1);
            }
            if (snap.commit) {
                RetireExpect exp = ref.step();
                ++st.retired;
                if (snap.commit_pc != exp.pc || snap.commit_rd != exp.rd ||
                    (exp.rd != 0 && snap.commit_data != exp.val)) {
                    std::fprintf(stderr,
                        "[%s] %s: RETIRE MISMATCH at cycle %llu (retire #%llu):\n"
                        "  expected: pc=0x%08x rd=x%u val=0x%08x\n"
                        "  got:      pc=0x%08x rd=x%u val=0x%08x\n",
                        kSimName, name.c_str(), (unsigned long long)cyc, (unsigned long long)st.retired,
                        exp.pc, exp.rd, exp.val, snap.commit_pc, snap.commit_rd, snap.commit_data);
                    std::exit(1);
                }
                if (bool(snap.dmem_we) != exp.mem_we || snap.dmem_wmask != exp.mem_wmask) {
                    std::fprintf(stderr,
                        "[%s] %s: STORE CTRL MISMATCH at cycle %llu pc=0x%08x: exp we=%d mask=%x, got we=%u mask=%x\n",
                        kSimName, name.c_str(), (unsigned long long)cyc, exp.pc,
                        int(exp.mem_we), exp.mem_wmask, snap.dmem_we, snap.dmem_wmask);
                    std::exit(1);
                }
                if (exp.mem_we) {
                    uint32_t data_mask = (exp.mem_wmask == 1) ? 0xFFu :
                                         (exp.mem_wmask == 3) ? 0xFFFFu : 0xFFFFFFFFu;
                    if (snap.dmem_waddr != exp.mem_addr ||
                        (snap.dmem_wdata & data_mask) != (exp.mem_data & data_mask)) {
                        std::fprintf(stderr,
                            "[%s] %s: STORE DATA MISMATCH at cycle %llu pc=0x%08x: exp addr=%08x data=%08x, got addr=%08x data=%08x\n",
                            kSimName, name.c_str(), (unsigned long long)cyc, exp.pc,
                            exp.mem_addr, exp.mem_data, snap.dmem_waddr, snap.dmem_wdata);
                        std::exit(1);
                    }
                }
                if (exp.halted) saw_halt_retire = true;
            } else {
                if (snap.dmem_we || snap.dmem_wmask != 0) {
                    std::fprintf(stderr, "[%s] %s: spurious store without commit at cycle %llu\n",
                                 kSimName, name.c_str(), (unsigned long long)cyc);
                    std::exit(1);
                }
            }
        }

        // Drive inputs from purely state-only outputs
        if (random_bubbles) {
            lfsr = lfsr * 1664525u + 1013904223u;
            if (snap.fetch_ready || !cur_valid) {
                cur_valid = ((lfsr >> 29) != 0) ? 1 : 0;
            }
        } else {
            cur_valid = 1;
        }
        dut.fetch_valid = cur_valid;
        dut.insn = dut_mem.read32(snap.pc);
        dut.dmem_rdata = snap.dmem_re ? dut_mem.read32(snap.dmem_raddr) : 0u;

        // Commit retiring store to external RAM on clock edge
        if (snap.dmem_we) {
            dut_mem.write_masked(snap.dmem_waddr, snap.dmem_wdata, snap.dmem_wmask);
        }

        step_dut(dut);
    }

    std::fprintf(stderr, "[%s] %s: TIMEOUT after %llu cycles (ref_pc=0x%08x)\n",
                 kSimName, name.c_str(), (unsigned long long)max_cycles, ref.pc);
    std::exit(1);
}

// ---------------------------------------------------------------------------
// Test Program Builders
// ---------------------------------------------------------------------------

// Suite 1: Exhaustive RV32I ALU-reg, ALU-imm, LUI, AUIPC, FENCE, invalid opcode, x0, EBREAK
static std::vector<uint32_t> build_suite1_alu() {
    std::vector<uint32_t> p;
    const uint32_t vals[] = {
        0x00000000u, 0x00000001u, 0xFFFFFFFFu, 0x80000000u,
        0x7FFFFFFFu, 0x12345678u, 0xFEDCBA98u, 0x0000001Fu
    };
    const int n = int(sizeof(vals) / sizeof(vals[0]));
    // x0 immutability
    p.push_back(enc_i(42, 0, 0, 0, 0x13));
    p.push_back(enc_u(0xABCDE000u, 0, 0x37));
    p.push_back(enc_u(0x00001000u, 1, 0x17)); // AUIPC
    p.push_back(enc_i(0, 0, 0, 0, 0x0F));     // FENCE
    p.push_back(0xFFFFFFFFu);                 // Unknown opcode -> safe NOP

    for (int i = 0; i < n; ++i) {
        emit_li(p, 1, vals[i]);
        // ALU-imm ops
        p.push_back(enc_i(-123, 1, 0, 3, 0x13));               // ADDI
        p.push_back(enc_i(-1,   1, 2, 4, 0x13));               // SLTI
        p.push_back(enc_i(-1,   1, 3, 5, 0x13));               // SLTIU
        p.push_back(enc_i(0x5A5,1, 4, 6, 0x13));               // XORI
        p.push_back(enc_i(0x3C3,1, 6, 7, 0x13));               // ORI
        p.push_back(enc_i(0x0FF,1, 7, 8, 0x13));               // ANDI
        p.push_back(enc_i(0,    1, 1, 9, 0x13));               // SLLI 0
        p.push_back(enc_i(13,   1, 1, 10, 0x13));              // SLLI 13
        p.push_back(enc_i(31,   1, 1, 11, 0x13));              // SLLI 31
        p.push_back(enc_i(5,    1, 5, 12, 0x13));              // SRLI 5
        p.push_back(enc_i(0x400 | 5, 1, 5, 13, 0x13));         // SRAI 5
        p.push_back(enc_i(0x400 | 31,1, 5, 14, 0x13));         // SRAI 31

        for (int j = 0; j < n; ++j) {
            emit_li(p, 2, vals[j]);
            p.push_back(enc_r(0x00, 2, 1, 0, 15)); // ADD
            p.push_back(enc_r(0x20, 2, 1, 0, 16)); // SUB
            p.push_back(enc_r(0x00, 2, 1, 1, 17)); // SLL
            p.push_back(enc_r(0x00, 2, 1, 2, 18)); // SLT
            p.push_back(enc_r(0x00, 2, 1, 3, 19)); // SLTU
            p.push_back(enc_r(0x00, 2, 1, 4, 20)); // XOR
            p.push_back(enc_r(0x00, 2, 1, 5, 21)); // SRL
            p.push_back(enc_r(0x20, 2, 1, 5, 22)); // SRA
            p.push_back(enc_r(0x00, 2, 1, 6, 23)); // OR
            p.push_back(enc_r(0x00, 2, 1, 7, 24)); // AND
        }
    }
    p.push_back(0x00100073u); // EBREAK
    return p;
}

// Suite 2: Exhaustive RV32M (all 8 ops across all signed/unsigned/zero/overflow edge cases)
static std::vector<uint32_t> build_suite2_rv32m() {
    std::vector<uint32_t> p;
    const uint32_t vals[] = {
        0x00000000u, 0x00000001u, 0xFFFFFFFFu, 0x80000000u, 0x7FFFFFFFu,
        0x00000007u, 0xFFFFFFF9u, 0x00000003u, 0xFFFFFFFDu, 0x12345678u, 0xEDCBA988u
    };
    const int n = int(sizeof(vals) / sizeof(vals[0]));
    for (int i = 0; i < n; ++i) {
        emit_li(p, 1, vals[i]);
        for (int j = 0; j < n; ++j) {
            emit_li(p, 2, vals[j]);
            for (uint32_t f3 = 0; f3 < 8; ++f3) {
                p.push_back(enc_r(0x01, 2, 1, f3, 10 + f3));
            }
            // Also interleave an independent ALU op to exercise dual-issue
            p.push_back(enc_r(0x00, 2, 1, 4, 20));
        }
    }
    p.push_back(0x00000073u); // ECALL
    return p;
}

// Suite 3: All 6 branches + JAL + JALR (odd target LSB clear) + recursion (RAS) + indirect calls (iBTB)
static std::vector<uint32_t> build_suite3_ctrl() {
    std::vector<uint32_t> p;
    emit_li(p, 1, 0x80000000u); // negative signed, large unsigned
    emit_li(p, 2, 0x7FFFFFFFu); // positive signed, smaller unsigned
    emit_li(p, 3, 0x80000000u); // equal to x1
    emit_li(p, 10, 0u);         // accumulator

    // Helper macro-like lambda: test a branch both taken and not taken
    auto add_branch_pair = [&](uint32_t f3, uint32_t ra, uint32_t rb, uint32_t tag_t, uint32_t tag_nt) {
        p.push_back(enc_b(8, rb, ra, f3));              // if taken -> skip next
        p.push_back(enc_i(int32_t(tag_nt), 10, 0, 10, 0x13));
        p.push_back(enc_i(int32_t(tag_t), 10, 0, 10, 0x13));
    };

    // BEQ: x1==x3 (taken), x1==x2 (not taken)
    add_branch_pair(0, 1, 3, 1, 2);
    add_branch_pair(0, 1, 2, 4, 8);
    // BNE: x1!=x2 (taken), x1!=x3 (not taken)
    add_branch_pair(1, 1, 2, 1, 2);
    add_branch_pair(1, 1, 3, 4, 8);
    // BLT (signed): x1 < x2 (taken), x2 < x1 (not taken), x1 < x3 (not taken)
    add_branch_pair(4, 1, 2, 1, 2);
    add_branch_pair(4, 2, 1, 4, 8);
    add_branch_pair(4, 1, 3, 16, 32);
    // BGE (signed): x2 >= x1 (taken), x1 >= x3 (taken), x1 >= x2 (not taken)
    add_branch_pair(5, 2, 1, 1, 2);
    add_branch_pair(5, 1, 3, 4, 8);
    add_branch_pair(5, 1, 2, 16, 32);
    // BLTU (unsigned): x2 < x1 (taken), x1 < x2 (not taken)
    add_branch_pair(6, 2, 1, 1, 2);
    add_branch_pair(6, 1, 2, 4, 8);
    // BGEU (unsigned): x1 >= x2 (taken), x1 >= x3 (taken), x2 >= x1 (not taken)
    add_branch_pair(7, 1, 2, 1, 2);
    add_branch_pair(7, 1, 3, 4, 8);
    add_branch_pair(7, 2, 1, 16, 32);

    // Test JALR LSB clearing: compute PC + 13 (odd!), jump should land at PC + 12
    uint32_t auipc_pc = uint32_t(p.size() * 4);
    (void)auipc_pc;
    p.push_back(enc_u(0, 5, 0x17));        // auipc x5, 0
    p.push_back(enc_i(13, 5, 0, 5, 0x13)); // addi x5, x5, 13 (odd target!)
    p.push_back(enc_i(0, 5, 0, 6, 0x67));  // jalr x6, 0(x5) -> lands on instruction +3
    p.push_back(enc_i(77, 10, 0, 10, 0x13)); // target! (PC+12)

    // Nested JAL / JALR calls to exercise RAS + iBTB indirect call loop
    // Loop calling fn_a via JALR ra, 0(t0) 12 times
    emit_li(p, 7, 12); // loop count
    size_t set_fn_idx = p.size();
    p.push_back(0); // placeholder: auipc t0, 0
    p.push_back(0); // placeholder: addi t0, t0, offset_to_fn
    size_t loop_idx = p.size();
    p.push_back(enc_i(0, 5, 0, 1, 0x67));  // jalr ra, 0(t0) (indirect call -> trains iBTB & pushes RAS)
    p.push_back(enc_i(-1, 7, 0, 7, 0x13)); // addi x7, x7, -1
    p.push_back(enc_b(-8, 0, 7, 1));       // bne x7, x0, loop_idx
    p.push_back(0x00000073u);              // ECALL

    // fn_a: calls fn_b via JAL ra, then returns via JALR x0, 0(ra)
    size_t fn_a_idx = p.size();
    p[set_fn_idx]     = enc_u(0, 5, 0x17);
    p[set_fn_idx + 1] = enc_i(int32_t((fn_a_idx - set_fn_idx) * 4), 5, 0, 5, 0x13);
    p.push_back(enc_i(0, 1, 0, 8, 0x13));  // mv x8, ra
    p.push_back(enc_j(12, 1));             // jal ra, fn_b (+12)
    p.push_back(enc_i(0, 8, 0, 1, 0x13));  // mv ra, x8
    p.push_back(enc_i(0, 1, 0, 0, 0x67));  // ret (jalr x0, 0(ra))
    // fn_b:
    p.push_back(enc_i(5, 10, 0, 10, 0x13)); // addi x10, x10, 5
    p.push_back(enc_i(0, 1, 0, 0, 0x67));   // ret (jalr x0, 0(ra))
    (void)loop_idx;
    return p;
}

// Suite 4: Aligned & unaligned LB/LH/LW/LBU/LHU/SB/SH/SW + store-to-load ordering
static std::vector<uint32_t> build_suite4_mem() {
    std::vector<uint32_t> p;
    emit_li(p, 1, 0x4000u); // base address
    emit_li(p, 2, 0x89ABCDEFu);
    emit_li(p, 3, 0x76543210u);
    emit_li(p, 4, 0x000080F5u);

    // Aligned and unaligned stores at offsets 0..7
    p.push_back(enc_s(0, 2, 1, 2)); // SW @ +0
    p.push_back(enc_s(4, 3, 1, 2)); // SW @ +4
    // Immediate read-after-write at all alignments
    for (int off = 0; off <= 4; ++off) {
        p.push_back(enc_i(off, 1, 0, 5, 0x03)); // LB
        p.push_back(enc_i(off, 1, 4, 6, 0x03)); // LBU
        p.push_back(enc_i(off, 1, 1, 7, 0x03)); // LH
        p.push_back(enc_i(off, 1, 5, 8, 0x03)); // LHU
        p.push_back(enc_i(off, 1, 2, 9, 0x03)); // LW (unaligned for off=1,2,3!)
    }
    // Unaligned SB/SH/SW overwrites + immediate reloads
    p.push_back(enc_s(1, 4, 1, 0)); // SB @ +1
    p.push_back(enc_i(0, 1, 2, 10, 0x03)); // LW @ +0
    p.push_back(enc_s(1, 4, 1, 1)); // SH @ +1 (unaligned halfword!)
    p.push_back(enc_i(0, 1, 2, 11, 0x03)); // LW @ +0
    p.push_back(enc_s(3, 2, 1, 2)); // SW @ +3 (unaligned word!)
    p.push_back(enc_i(0, 1, 2, 12, 0x03)); // LW @ +0
    p.push_back(enc_i(3, 1, 2, 13, 0x03)); // LW @ +3
    p.push_back(enc_i(4, 1, 2, 14, 0x03)); // LW @ +4
    // Multiple back-to-back OoO stores followed by loads to same address
    p.push_back(enc_s(16, 2, 1, 2));
    p.push_back(enc_s(16, 3, 1, 2));
    p.push_back(enc_s(17, 4, 1, 1));
    p.push_back(enc_i(16, 1, 2, 15, 0x03));
    p.push_back(0x00000073u); // ECALL
    return p;
}

// Suite 5: Heavy OoO RAW/WAR/WAW hazards, same-cycle bypass, FlushPipe flushes
static std::vector<uint32_t> build_suite5_ooo_stress() {
    std::vector<uint32_t> p;
    emit_li(p, 1, 17);
    emit_li(p, 2, 29);
    emit_li(p, 3, 5);
    emit_li(p, 4, 0x5000u);

    // Loop with heavy WAW/WAR/RAW across mul pipe & ALU, plus a mispredicted branch
    // while 3 multiplies are simultaneously in flight inside FlushPipe!
    emit_li(p, 20, 24); // iterations
    size_t loop_start = p.size();
    // 3 back-to-back multiplies into x5, x6, x7 (fills 3-stage FlushPipe!)
    p.push_back(enc_r(0x01, 2, 1, 0, 5));   // mul x5, x1, x2
    p.push_back(enc_r(0x01, 3, 2, 0, 6));   // mul x6, x2, x3
    p.push_back(enc_r(0x01, 1, 3, 4, 7));   // div x7, x3, x1
    // WAW overwrite of x5 while older mul to x5 is still in flight!
    p.push_back(enc_r(0x00, 1, 5, 0, 8));   // add x8, x5, x1 (reads OLD x5)
    p.push_back(enc_i(13, 2, 0, 5, 0x13));  // addi x5, x2, 13 (WAW on x5!)
    p.push_back(enc_r(0x00, 5, 8, 4, 9));   // xor x9, x8, x5 (reads NEW x5 + x8)
    // WAR: overwrite x1 and x2 after scheduling muls reading them
    p.push_back(enc_i(3, 1, 0, 1, 0x13));   // addi x1, x1, 3
    p.push_back(enc_i(7, 2, 0, 2, 0x13));   // addi x2, x2, 7
    p.push_back(enc_r(0x00, 6, 7, 0, 10));  // add x10, x7, x6
    p.push_back(enc_r(0x00, 9, 10, 0, 10)); // add x10, x10, x9
    p.push_back(enc_s(0, 10, 4, 2));        // sw x10, 0(x4)
    p.push_back(enc_i(0, 4, 2, 11, 0x03));  // lw x11, 0(x4)
    // Alternating branch (forces frequent BHT mispredicts with speculative muls behind it!)
    p.push_back(enc_i(1, 20, 7, 12, 0x13)); // andi x12, x20, 1
    p.push_back(enc_b(16, 0, 12, 0));       // beq x12, x0, +16
    p.push_back(enc_r(0x01, 11, 1, 0, 13)); // mul x13, x11, x1 (speculative on taken!)
    p.push_back(enc_r(0x01, 13, 2, 0, 14)); // mul x14, x13, x2
    p.push_back(enc_r(0x00, 14, 11, 4, 11));// xor x11, x11, x14
    p.push_back(enc_r(0x00, 11, 3, 0, 3));  // add x3, x3, x11
    p.push_back(enc_i(-1, 20, 0, 20, 0x13));// addi x20, x20, -1
    int32_t back_off = -int32_t((p.size() - loop_start) * 4);
    p.push_back(enc_b(back_off, 0, 20, 1)); // bne x20, x0, loop_start
    p.push_back(0x00000073u);               // ECALL
    return p;
}

// Suite 6: Real clang-22 -O2 compiled RV32IM C benchmark
// (CRC32-256B + Quicksort-64 + 8x8 MatMul + Recursive Fib(14) + Indirect FnPtr Dispatch + Div/Rem)
static const std::vector<uint32_t> kClangBenchmarkProg = {
    0x0000f137u, 0x008000efu, 0x00000073u, 0xfd010113u, 0x02112623u, 0x02812423u, 0x02912223u, 0x03212023u,
    0x01312e23u, 0x01412c23u, 0x01512a23u, 0x01612823u, 0x01712623u, 0x3c6ef5b7u, 0x00196637u, 0x00002537u,
    0x1357a6b7u, 0x35f58493u, 0x60d60913u, 0xbdf68993u, 0x10050593u, 0x032989b3u, 0x009989b3u, 0x0189d613u,
    0x00c50023u, 0x00150513u, 0xfeb516e3u, 0x00900a13u, 0x00aa1a13u, 0x210000efu, 0x00050413u, 0x00002537u,
    0x50050513u, 0x032989b3u, 0x009989b3u, 0x013a2023u, 0x004a0a13u, 0xfeaa18e3u, 0x03f00593u, 0x00000513u,
    0x2c4000efu, 0x00000a13u, 0x00900513u, 0x000025b7u, 0x00a51513u, 0x50058593u, 0x00052603u, 0x005a1693u,
    0x41468a33u, 0x00450513u, 0x01460a33u, 0xfeb516e3u, 0x00000513u, 0x00b00593u, 0x00500813u, 0xffffb8b7u,
    0x01700613u, 0xd79506b7u, 0x01300713u, 0x000102b7u, 0x00a59793u, 0x00b81813u, 0x21788893u, 0xfff28293u,
    0x04000313u, 0x00351393u, 0x02b50e33u, 0x40a383b3u, 0x005e0e13u, 0xfed38393u, 0x010e1e93u, 0x01039f13u,
    0x02debeb3u, 0x410f5f13u, 0x014ede93u, 0x031f0f33u, 0x02ee8eb3u, 0x010f5f13u, 0x41de0e33u, 0x007f0f33u,
    0x010f1f13u, 0x01ff5e93u, 0x414f5f13u, 0x01df0eb3u, 0x00150513u, 0x005e7e33u, 0x02ce8eb3u, 0x41d383b3u,
    0x01039393u, 0x4103d393u, 0x00782023u, 0x01c7a023u, 0x00478793u, 0x00480813u, 0xf86516e3u, 0x2d0000efu,
    0x00050493u, 0x00e00513u, 0x404000efu, 0x00050913u, 0x00000a93u, 0x61400513u, 0x00052583u, 0x00300993u,
    0x00b12423u, 0x00452583u, 0xcafec537u, 0x02000b13u, 0xabe50513u, 0x00b12223u, 0x4c300b93u, 0x01c0006fu,
    0x0005a603u, 0x00098593u, 0x000600e7u, 0x01398993u, 0x001a8a93u, 0x01798a63u, 0x00810593u, 0xff6ae2e3u,
    0x00410593u, 0xfddff06fu, 0x00000593u, 0x00000613u, 0x000027b7u, 0x00600693u, 0x01600713u, 0xeef78793u,
    0x00f40833u, 0x02600893u, 0x02c0006fu, 0x00300293u, 0xffb68313u, 0x025842b3u, 0x01434333u, 0x02d37333u,
    0x00168693u, 0x00c28633u, 0x00b305b3u, 0x00f80833u, 0x01168863u, 0xfce68ce3u, 0xfea68293u, 0xfd5ff06fu,
    0x0124c6b3u, 0x0086c6b3u, 0x0146c6b3u, 0x00a6c533u, 0x00c54533u, 0x00b54533u, 0x02c12083u, 0x02812403u,
    0x02412483u, 0x02012903u, 0x01c12983u, 0x01812a03u, 0x01412a83u, 0x01012b03u, 0x00c12b83u, 0x03010113u,
    0x00008067u, 0xfff00293u, 0x00002537u, 0xedb885b7u, 0x076dc637u, 0x0edb96b7u, 0x1db71737u, 0x3b6e27b7u,
    0x76dc4837u, 0x32058593u, 0x41960613u, 0x83268693u, 0x06470713u, 0x0c878793u, 0x19080813u, 0x10050893u,
    0x00054303u, 0x00150513u, 0x0062c2b3u, 0x01f29313u, 0x0012d393u, 0x01e29e13u, 0x01d29e93u, 0x01c29f13u,
    0x41f35313u, 0x00b37333u, 0x00734333u, 0x01b29393u, 0x01a29293u, 0x41fe5e13u, 0x41fede93u, 0x41ff5f13u,
    0x41f3d393u, 0x41f2d293u, 0x00be7e33u, 0x00cefeb3u, 0x00df7f33u, 0x00e3f3b3u, 0x00f2f2b3u, 0x01df4eb3u,
    0x00135f13u, 0x01d3c3b3u, 0x01a31313u, 0x01ee4e33u, 0x0072c2b3u, 0x41f35313u, 0x006e5393u, 0x01037333u,
    0x01ae1e13u, 0x0072c2b3u, 0x41fe5393u, 0x005342b3u, 0x00b3f333u, 0x005342b3u, 0xf71514e3u, 0xfff2c513u,
    0x00008067u, 0xfe010113u, 0x00112e23u, 0x00812c23u, 0x00912a23u, 0x01212823u, 0x01312623u, 0x01412423u,
    0x00058413u, 0x000024b7u, 0x00900913u, 0x00a91913u, 0x40448993u, 0x00c0006fu, 0x000a0513u, 0x088a5863u,
    0x08855663u, 0x008505b3u, 0x00159593u, 0xffc5f593u, 0x009585b3u, 0x4005a603u, 0x00050a13u, 0x00040593u,
    0x0080006fu, 0x0545ce63u, 0x002a1713u, 0x01270733u, 0x000a0693u, 0x00072783u, 0x00168693u, 0x00470713u,
    0xfec7cae3u, 0xfff68a13u, 0x00259893u, 0x013888b3u, 0x00058813u, 0xffc8a283u, 0xffc88893u, 0xfff80813u,
    0xfe564ae3u, 0x00180593u, 0xfb45cee3u, 0xfe572e23u, 0x00f8a023u, 0x00080593u, 0x00068a13u, 0xfa9ff06fu,
    0xf6b55ce3u, 0xf41ff0efu, 0xf71ff06fu, 0x01c12083u, 0x01812403u, 0x01412483u, 0x01012903u, 0x00c12983u,
    0x00812a03u, 0x02010113u, 0x00008067u, 0xfd010113u, 0x02812623u, 0x02912423u, 0x03212223u, 0x03312023u,
    0x01412e23u, 0x01512c23u, 0x01612a23u, 0x01712823u, 0x01812623u, 0x01912423u, 0x00000593u, 0x00000613u,
    0x00000513u, 0x000036b7u, 0x00500793u, 0x02068713u, 0x00b79793u, 0xc8068813u, 0x00800893u, 0x00561313u,
    0x00e302b3u, 0x00f30333u, 0x00080393u, 0x00068e13u, 0x00058e93u, 0x00032f03u, 0x00432f83u, 0x00832403u,
    0x00c32483u, 0xf803a903u, 0xfa03a983u, 0xfc03aa03u, 0xfe03aa83u, 0x01032b03u, 0x01432b83u, 0x01832c03u,
    0x01c32c83u, 0x03e90f33u, 0x03f98fb3u, 0x028a0433u, 0x029a84b3u, 0x0003a903u, 0x0203a983u, 0x0403aa03u,
    0x0603aa83u, 0x03690933u, 0x037989b3u, 0x038a0a33u, 0x039a8ab3u, 0x01ef8f33u, 0x00848433u, 0x01298933u,
    0x01e40f33u, 0x012a0933u, 0x01e90f33u, 0x01ea8f33u, 0x01ee2023u, 0x01ee8f33u, 0x007e8e93u, 0x004e0e13u,
    0x00af4533u, 0x00438393u, 0xf65e16e3u, 0x00160613u, 0x00d58593u, 0x02068693u, 0xf51612e3u, 0x02c12403u,
    0x02812483u, 0x02412903u, 0x02012983u, 0x01c12a03u, 0x01812a83u, 0x01412b03u, 0x01012b83u, 0x00c12c03u,
    0x00812c83u, 0x03010113u, 0x00008067u, 0xff010113u, 0x00112623u, 0x00812423u, 0x00912223u, 0x01212023u,
    0x00200593u, 0x00050413u, 0x00000493u, 0x00b56e63u, 0x00100913u, 0xfff40513u, 0xfd5ff0efu, 0xffe40413u,
    0x009504b3u, 0xfe8968e3u, 0x00940533u, 0x00c12083u, 0x00812403u, 0x00412483u, 0x00012903u, 0x01010113u,
    0x00008067u, 0x00551613u, 0x00b505b3u, 0x00b605b3u, 0x00755513u, 0x00a5c533u, 0x00008067u, 0x00451613u,
    0x40b50533u, 0x00a60533u, 0x00559593u, 0x00b54533u, 0x00008067u, 0x000005e4u, 0x000005fcu,
};

// Fast untraceable timed benchmark loop (zero golden-checker overhead)
static void run_benchmark_timed(const std::vector<uint32_t>& prog, int trials, int replays) {
    FlatMem mem;
    std::vector<double> mcycles_list;
    uint64_t bench_cycles = 0;
    uint64_t bench_retired = 0;

    for (int t = 0; t <= trials; ++t) {
        using namespace std::chrono;
        uint64_t total_cycles = 0;
        uint64_t total_retired = 0;

        auto t0 = steady_clock::now();
        for (int r = 0; r < replays; ++r) {
            Model dut;
            reset_dut(dut);
            mem.load_words(prog);
            dut.fetch_valid = 1;
            uint64_t cyc = 0, ret = 0;
            while (!dut.halted) {
                const uint32_t pc = dut.pc;
                const uint8_t re = dut.dmem_re;
                const uint32_t raddr = dut.dmem_raddr;
                const uint8_t we = dut.dmem_we;
                const uint32_t waddr = dut.dmem_waddr;
                const uint32_t wdata = dut.dmem_wdata;
                const uint8_t wmask = dut.dmem_wmask;
                ret += (dut.commit & 1u);

                dut.insn = mem.read32(pc);
                dut.dmem_rdata = re ? mem.read32(raddr) : 0u;
                if (we) mem.write_masked(waddr, wdata, wmask);
                step_dut(dut);
                ++cyc;
            }
            total_cycles += cyc;
            total_retired += ret;
        }
        auto t1 = steady_clock::now();
        double ns = double(duration_cast<nanoseconds>(t1 - t0).count());
        bench_cycles = total_cycles / uint64_t(replays);
        bench_retired = total_retired / uint64_t(replays);
        if (t > 0) { // skip warmup trial 0
            mcycles_list.push_back(double(total_cycles) * 1000.0 / ns);
        }
    }

    std::sort(mcycles_list.begin(), mcycles_list.end());
    double med_mcps = mcycles_list[mcycles_list.size() / 2];
    double ipc = double(bench_retired) / double(bench_cycles);
    std::printf("[%s] BENCHMARK (%d replays/trial, %d trials): %llu retired / %llu cycles (IPC=%.3f) | median %.3f Mcycles/s (%.1f ns/cycle)\n",
                kSimName, replays, trials,
                (unsigned long long)bench_retired, (unsigned long long)bench_cycles,
                ipc, med_mcps, 1000.0 / med_mcps);
}

int main(int argc, char** argv) {
#ifdef SIM_VERILATOR
    Verilated::threadContextp()->threads(1);
#endif

    std::string dump_path, verify_path;
    int bench_trials = 7;
    int bench_replays = 10;
    for (int i = 1; i < argc; ++i) {
        if (std::strcmp(argv[i], "--dump-trace") == 0 && i + 1 < argc) {
            dump_path = argv[++i];
        } else if (std::strcmp(argv[i], "--verify-trace") == 0 && i + 1 < argc) {
            verify_path = argv[++i];
        } else if (std::strcmp(argv[i], "--trials") == 0 && i + 1 < argc) {
            bench_trials = std::atoi(argv[++i]);
        } else if (std::strcmp(argv[i], "--replays") == 0 && i + 1 < argc) {
            bench_replays = std::atoi(argv[++i]);
        }
    }

    std::ofstream trace_out;
    std::ifstream trace_in;
    if (!dump_path.empty()) {
        trace_out.open(dump_path, std::ios::binary);
        if (!trace_out) { std::perror("open dump-trace"); return 2; }
    }
    if (!verify_path.empty()) {
        trace_in.open(verify_path, std::ios::binary);
        if (!trace_in) { std::perror("open verify-trace"); return 2; }
    }

    struct Suite {
        std::string name;
        std::vector<uint32_t> prog;
        bool bubbles;
        uint64_t max_cycles;
    };

    std::vector<Suite> suites = {
        {"suite1_rv32i_alu",    build_suite1_alu(),       false, 50000},
        {"suite2_rv32m_edge",   build_suite2_rv32m(),     false, 50000},
        {"suite3_ctrl_ras_btb", build_suite3_ctrl(),      false, 50000},
        {"suite4_mem_unalign",  build_suite4_mem(),       false, 50000},
        {"suite5_ooo_bubbles",  build_suite5_ooo_stress(), true, 50000},
        {"suite6_clang_c_bench",kClangBenchmarkProg,      false, 500000},
    };

    uint64_t combined_hash = 14695981039346656037ULL;
    for (const auto& s : suites) {
        RunStats st = run_verified(s.name, s.prog, s.bubbles, s.max_cycles,
                                   dump_path.empty() ? nullptr : &trace_out,
                                   verify_path.empty() ? nullptr : &trace_in);
        double ipc = double(st.retired) / double(st.cycles);
        std::printf("[%s] PASS %-20s | ret=%6llu cyc=%6llu IPC=%.3f dual=%4llu ooo=%5llu redir=%3llu a0=0x%08x hash=%016llx\n",
                    kSimName, s.name.c_str(),
                    (unsigned long long)st.retired, (unsigned long long)st.cycles, ipc,
                    (unsigned long long)st.dual, (unsigned long long)st.ooo,
                    (unsigned long long)st.redirects, st.a0, (unsigned long long)st.hash);
        combined_hash = fnv_mix(combined_hash, st.hash);
    }

    if (!verify_path.empty()) {
        char extra = 0;
        if (trace_in.read(&extra, 1)) {
            std::fprintf(stderr, "[%s] ERROR: trace file has unexpected trailing bytes!\n", kSimName);
            return 1;
        }
        std::printf("[%s] 100%% CYCLE-BY-CYCLE TRACE MATCH VERIFIED (%s)\n", kSimName, verify_path.c_str());
    }
    std::printf("[%s] ALL 6 SUITES PASSED GOLDEN RV32IM CHECK | combined_hash=%016llx\n",
                kSimName, (unsigned long long)combined_hash);

    if (bench_trials > 0 && bench_replays > 0) {
        run_benchmark_timed(kClangBenchmarkProg, bench_trials, bench_replays);
    }
    return 0;
}
