// Standalone golden RV32IM reference emulator & Doom verification harness.
// Verifies strict RV32IM execution (zero illegal ops, zero unaligned accesses,
// zero OOB accesses), measures exact instructions/frame on title screen and
// 3D DEMO1 gameplay, verifies input injection, and writes PPM screenshots.

#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <deque>
#include <fstream>
#include <iostream>
#include <set>
#include <string>
#include <vector>

static constexpr uint32_t RAM_SIZE = 32u * 1024u * 1024u; // 32 MiB
static constexpr uint32_t WAD_BASE = 0x10000000u;
static constexpr uint32_t WAD_END  = 0x12000000u;

static constexpr uint32_t MMIO_FB_PRESENT   = 0x20000000u;
static constexpr uint32_t MMIO_PALETTE_ADDR = 0x20000004u;
static constexpr uint32_t MMIO_TIMER_MS     = 0x20000008u;
static constexpr uint32_t MMIO_KEY_EVENT    = 0x2000000Cu;
static constexpr uint32_t MMIO_UART_TX      = 0x20000010u;
static constexpr uint32_t MMIO_WAD_SIZE     = 0x20000014u;
static constexpr uint32_t MMIO_FB_WIDTH     = 0x20000018u;
static constexpr uint32_t MMIO_FB_HEIGHT    = 0x2000001Cu;

static constexpr uint32_t FB_W = 320;
static constexpr uint32_t FB_H = 200;
static constexpr uint64_t CYCLES_PER_MS = 15000;

struct Rv32Sim {
    std::vector<uint8_t> ram;
    std::vector<uint8_t> wad;
    uint32_t regs[32] = {};
    uint32_t pc = 0;
    uint64_t instret = 0;
    bool halted = false;

    uint32_t palette_addr = 0;
    uint32_t fb_addr = 0;
    uint64_t frame_count = 0;
    uint64_t last_frame_instret = 0;
    std::vector<uint64_t> frame_insts;
    std::vector<uint8_t> last_frame_idx;
    std::vector<uint32_t> last_palette;

    std::deque<uint32_t> key_fifo;
    std::string uart_log;

    uint64_t unaligned_count = 0;
    uint64_t oob_count = 0;

    Rv32Sim() : ram(RAM_SIZE, 0), last_frame_idx(FB_W * FB_H, 0), last_palette(256, 0xFF000000u) {}

    void push_key(bool pressed, uint8_t doom_key) {
        key_fifo.push_back(0x80000000u | (pressed ? 0x100u : 0u) | doom_key);
    }

    [[noreturn]] void trap(const char *reason, uint32_t addr, uint32_t insn) {
        std::fprintf(stderr, "\n[TRAP] %s at pc=0x%08x insn=0x%08x addr=0x%08x instret=%llu\n",
                     reason, pc, insn, addr, (unsigned long long)instret);
        std::fprintf(stderr, "UART so far:\n%s\n", uart_log.c_str());
        std::exit(1);
    }

    inline uint8_t read8(uint32_t addr, uint32_t insn) {
        if (addr < RAM_SIZE) return ram[addr];
        if (addr >= WAD_BASE && addr < WAD_BASE + wad.size()) return wad[addr - WAD_BASE];
        oob_count++;
        trap("OOB read8", addr, insn);
    }

    inline uint16_t read16(uint32_t addr, uint32_t insn) {
        if (addr & 1u) { unaligned_count++; trap("Unaligned read16", addr, insn); }
        if (addr + 1 < RAM_SIZE) {
            uint16_t v;
            std::memcpy(&v, &ram[addr], 2);
            return v;
        }
        if (addr >= WAD_BASE && addr + 2 <= WAD_BASE + wad.size()) {
            uint16_t v;
            std::memcpy(&v, &wad[addr - WAD_BASE], 2);
            return v;
        }
        oob_count++;
        trap("OOB read16", addr, insn);
    }

    inline uint32_t read32(uint32_t addr, uint32_t insn) {
        if (addr & 3u) { unaligned_count++; trap("Unaligned read32", addr, insn); }
        if (addr + 3 < RAM_SIZE) {
            uint32_t v;
            std::memcpy(&v, &ram[addr], 4);
            return v;
        }
        if (addr >= WAD_BASE && addr + 4 <= WAD_BASE + wad.size()) {
            uint32_t v;
            std::memcpy(&v, &wad[addr - WAD_BASE], 4);
            return v;
        }
        switch (addr) {
            case MMIO_TIMER_MS:  return (uint32_t)(instret / CYCLES_PER_MS);
            case MMIO_WAD_SIZE:  return (uint32_t)wad.size();
            case MMIO_FB_WIDTH:  return FB_W;
            case MMIO_FB_HEIGHT: return FB_H;
            case MMIO_KEY_EVENT: {
                if (key_fifo.empty()) return 0u;
                uint32_t ev = key_fifo.front();
                key_fifo.pop_front();
                return ev;
            }
            default:
                oob_count++;
                trap("OOB read32", addr, insn);
        }
    }

    inline void write8(uint32_t addr, uint8_t val, uint32_t insn) {
        if (addr < RAM_SIZE) { ram[addr] = val; return; }
        oob_count++;
        trap("OOB/ROM write8", addr, insn);
    }

    inline void write16(uint32_t addr, uint16_t val, uint32_t insn) {
        if (addr & 1u) { unaligned_count++; trap("Unaligned write16", addr, insn); }
        if (addr + 1 < RAM_SIZE) { std::memcpy(&ram[addr], &val, 2); return; }
        oob_count++;
        trap("OOB/ROM write16", addr, insn);
    }

    inline void write32(uint32_t addr, uint32_t val, uint32_t insn) {
        if (addr & 3u) { unaligned_count++; trap("Unaligned write32", addr, insn); }
        if (addr + 3 < RAM_SIZE) { std::memcpy(&ram[addr], &val, 4); return; }
        switch (addr) {
            case MMIO_UART_TX: {
                char c = (char)(val & 0xFFu);
                uart_log.push_back(c);
                std::fputc(c, stdout);
                return;
            }
            case MMIO_PALETTE_ADDR: {
                if ((val & 3u) || val + 256u * 4u > RAM_SIZE) {
                    trap("Invalid palette addr", val, insn);
                }
                palette_addr = val;
                std::memcpy(last_palette.data(), &ram[val], 256u * 4u);
                return;
            }
            case MMIO_FB_PRESENT: {
                if (val + FB_W * FB_H > RAM_SIZE) {
                    trap("Invalid FB addr", val, insn);
                }
                fb_addr = val;
                std::memcpy(last_frame_idx.data(), &ram[val], FB_W * FB_H);
                uint64_t delta = instret - last_frame_instret;
                last_frame_instret = instret;
                frame_insts.push_back(delta);
                frame_count++;
                return;
            }
            default:
                oob_count++;
                trap("OOB/ROM write32", addr, insn);
        }
    }

    static inline int32_t sext(uint32_t v, int bits) {
        int shift = 32 - bits;
        return (int32_t)(v << shift) >> shift;
    }

    void step() {
        if (pc & 3u || pc + 4 > RAM_SIZE) {
            trap("Invalid PC fetch", pc, 0);
        }
        uint32_t insn;
        std::memcpy(&insn, &ram[pc], 4);
        uint32_t opcode = insn & 0x7Fu;
        uint32_t rd     = (insn >> 7) & 0x1Fu;
        uint32_t funct3 = (insn >> 12) & 0x7u;
        uint32_t rs1    = (insn >> 15) & 0x1Fu;
        uint32_t rs2    = (insn >> 20) & 0x1Fu;
        uint32_t funct7 = (insn >> 25) & 0x7Fu;
        uint32_t next_pc = pc + 4;

        switch (opcode) {
            case 0x37: // LUI
                regs[rd] = insn & 0xFFFFF000u;
                break;
            case 0x17: // AUIPC
                regs[rd] = pc + (insn & 0xFFFFF000u);
                break;
            case 0x6F: { // JAL
                int32_t imm = sext(
                    (((insn >> 31) & 1u) << 20) |
                    (((insn >> 12) & 0xFFu) << 12) |
                    (((insn >> 20) & 1u) << 11) |
                    (((insn >> 21) & 0x3FFu) << 1), 21);
                regs[rd] = next_pc;
                next_pc = pc + (uint32_t)imm;
                break;
            }
            case 0x67: { // JALR
                int32_t imm = sext(insn >> 20, 12);
                uint32_t target = (regs[rs1] + (uint32_t)imm) & ~1u;
                regs[rd] = next_pc;
                next_pc = target;
                break;
            }
            case 0x63: { // BRANCH
                int32_t imm = sext(
                    (((insn >> 31) & 1u) << 12) |
                    (((insn >> 7) & 1u) << 11) |
                    (((insn >> 25) & 0x3Fu) << 5) |
                    (((insn >> 8) & 0xFu) << 1), 13);
                uint32_t a = regs[rs1], b = regs[rs2];
                bool take = false;
                switch (funct3) {
                    case 0: take = (a == b); break;
                    case 1: take = (a != b); break;
                    case 4: take = ((int32_t)a < (int32_t)b); break;
                    case 5: take = ((int32_t)a >= (int32_t)b); break;
                    case 6: take = (a < b); break;
                    case 7: take = (a >= b); break;
                    default: trap("Illegal branch funct3", pc, insn);
                }
                if (take) next_pc = pc + (uint32_t)imm;
                break;
            }
            case 0x03: { // LOAD
                int32_t imm = sext(insn >> 20, 12);
                uint32_t addr = regs[rs1] + (uint32_t)imm;
                switch (funct3) {
                    case 0: regs[rd] = (uint32_t)(int32_t)(int8_t)read8(addr, insn); break;
                    case 1: regs[rd] = (uint32_t)(int32_t)(int16_t)read16(addr, insn); break;
                    case 2: regs[rd] = read32(addr, insn); break;
                    case 4: regs[rd] = (uint32_t)read8(addr, insn); break;
                    case 5: regs[rd] = (uint32_t)read16(addr, insn); break;
                    default: trap("Illegal load funct3", addr, insn);
                }
                break;
            }
            case 0x23: { // STORE
                int32_t imm = sext(((insn >> 25) << 5) | ((insn >> 7) & 0x1Fu), 12);
                uint32_t addr = regs[rs1] + (uint32_t)imm;
                switch (funct3) {
                    case 0: write8(addr, (uint8_t)regs[rs2], insn); break;
                    case 1: write16(addr, (uint16_t)regs[rs2], insn); break;
                    case 2: write32(addr, regs[rs2], insn); break;
                    default: trap("Illegal store funct3", addr, insn);
                }
                break;
            }
            case 0x13: { // OP-IMM
                int32_t imm = sext(insn >> 20, 12);
                uint32_t a = regs[rs1];
                uint32_t sh = (insn >> 20) & 0x1Fu;
                switch (funct3) {
                    case 0: regs[rd] = a + (uint32_t)imm; break;
                    case 2: regs[rd] = ((int32_t)a < imm) ? 1u : 0u; break;
                    case 3: regs[rd] = (a < (uint32_t)imm) ? 1u : 0u; break;
                    case 4: regs[rd] = a ^ (uint32_t)imm; break;
                    case 6: regs[rd] = a | (uint32_t)imm; break;
                    case 7: regs[rd] = a & (uint32_t)imm; break;
                    case 1:
                        if (funct7 != 0) trap("Illegal SLLI funct7", pc, insn);
                        regs[rd] = a << sh;
                        break;
                    case 5:
                        if (funct7 == 0x00) regs[rd] = a >> sh;
                        else if (funct7 == 0x20) regs[rd] = (uint32_t)((int32_t)a >> sh);
                        else trap("Illegal shift funct7", pc, insn);
                        break;
                }
                break;
            }
            case 0x33: { // OP (RV32I + RV32M)
                uint32_t a = regs[rs1], b = regs[rs2];
                if (funct7 == 0x01) { // M extension
                    switch (funct3) {
                        case 0: regs[rd] = (uint32_t)((int64_t)(int32_t)a * (int64_t)(int32_t)b); break;
                        case 1: regs[rd] = (uint32_t)(((int64_t)(int32_t)a * (int64_t)(int32_t)b) >> 32); break;
                        case 2: regs[rd] = (uint32_t)(((int64_t)(int32_t)a * (uint64_t)b) >> 32); break;
                        case 3: regs[rd] = (uint32_t)(((uint64_t)a * (uint64_t)b) >> 32); break;
                        case 4: { // DIV
                            int32_t sa = (int32_t)a, sb = (int32_t)b;
                            if (sb == 0) regs[rd] = 0xFFFFFFFFu;
                            else if (sa == INT32_MIN && sb == -1) regs[rd] = (uint32_t)INT32_MIN;
                            else regs[rd] = (uint32_t)(sa / sb);
                            break;
                        }
                        case 5: // DIVU
                            regs[rd] = (b == 0) ? 0xFFFFFFFFu : (a / b);
                            break;
                        case 6: { // REM
                            int32_t sa = (int32_t)a, sb = (int32_t)b;
                            if (sb == 0) regs[rd] = a;
                            else if (sa == INT32_MIN && sb == -1) regs[rd] = 0;
                            else regs[rd] = (uint32_t)(sa % sb);
                            break;
                        }
                        case 7: // REMU
                            regs[rd] = (b == 0) ? a : (a % b);
                            break;
                    }
                } else {
                    switch (funct3) {
                        case 0:
                            if (funct7 == 0x00) regs[rd] = a + b;
                            else if (funct7 == 0x20) regs[rd] = a - b;
                            else trap("Illegal ADD/SUB funct7", pc, insn);
                            break;
                        case 1:
                            if (funct7 != 0x00) trap("Illegal SLL funct7", pc, insn);
                            regs[rd] = a << (b & 0x1Fu);
                            break;
                        case 2:
                            if (funct7 != 0x00) trap("Illegal SLT funct7", pc, insn);
                            regs[rd] = ((int32_t)a < (int32_t)b) ? 1u : 0u;
                            break;
                        case 3:
                            if (funct7 != 0x00) trap("Illegal SLTU funct7", pc, insn);
                            regs[rd] = (a < b) ? 1u : 0u;
                            break;
                        case 4:
                            if (funct7 != 0x00) trap("Illegal XOR funct7", pc, insn);
                            regs[rd] = a ^ b;
                            break;
                        case 5:
                            if (funct7 == 0x00) regs[rd] = a >> (b & 0x1Fu);
                            else if (funct7 == 0x20) regs[rd] = (uint32_t)((int32_t)a >> (b & 0x1Fu));
                            else trap("Illegal SRL/SRA funct7", pc, insn);
                            break;
                        case 6:
                            if (funct7 != 0x00) trap("Illegal OR funct7", pc, insn);
                            regs[rd] = a | b;
                            break;
                        case 7:
                            if (funct7 != 0x00) trap("Illegal AND funct7", pc, insn);
                            regs[rd] = a & b;
                            break;
                    }
                }
                break;
            }
            case 0x0F: // FENCE
                break;
            case 0x73: // ECALL / EBREAK
                if (insn == 0x00000073u || insn == 0x00100073u) {
                    halted = true;
                    break;
                }
                trap("Illegal SYSTEM instruction", pc, insn);
            default:
                trap("Illegal opcode", pc, insn);
        }

        regs[0] = 0;
        pc = next_pc;
        instret++;
    }

    void save_ppm(const std::string &path) const {
        std::ofstream out(path, std::ios::binary);
        out << "P6\n" << FB_W << " " << FB_H << "\n255\n";
        for (size_t i = 0; i < FB_W * FB_H; i++) {
            uint32_t rgba = last_palette[last_frame_idx[i]];
            uint8_t rgb[3] = {
                (uint8_t)(rgba & 0xFFu),
                (uint8_t)((rgba >> 8) & 0xFFu),
                (uint8_t)((rgba >> 16) & 0xFFu),
            };
            out.write(reinterpret_cast<const char *>(rgb), 3);
        }
    }

    void frame_stats(size_t &unique_colors, size_t &nonblack) const {
        std::set<uint32_t> cols;
        nonblack = 0;
        for (size_t i = 0; i < FB_W * FB_H; i++) {
            uint32_t rgba = last_palette[last_frame_idx[i]] & 0x00FFFFFFu;
            cols.insert(rgba);
            if (rgba != 0) nonblack++;
        }
        unique_colors = cols.size();
    }
};

static std::vector<uint8_t> read_file_bytes(const char *path) {
    std::ifstream f(path, std::ios::binary | std::ios::ate);
    if (!f) {
        std::fprintf(stderr, "Failed to open %s\n", path);
        std::exit(1);
    }
    auto sz = f.tellg();
    f.seekg(0);
    std::vector<uint8_t> buf((size_t)sz);
    f.read(reinterpret_cast<char *>(buf.data()), sz);
    return buf;
}

int main(int argc, char **argv) {
    const char *bin_path = (argc > 1) ? argv[1] : "build/doom.bin";
    const char *wad_path = (argc > 2) ? argv[2] : "freedoom_demo.wad";
    const char *ppm_path = (argc > 3) ? argv[3] : "/tmp/doom_ref_frame.ppm";

    Rv32Sim sim;
    auto bin = read_file_bytes(bin_path);
    sim.wad = read_file_bytes(wad_path);
    if (bin.size() > RAM_SIZE) {
        std::fprintf(stderr, "Binary too large\n");
        return 1;
    }
    std::memcpy(sim.ram.data(), bin.data(), bin.size());

    std::printf("=== RV32IM Golden Reference Doom Verification ===\n");
    std::printf("Binary: %s (%zu bytes)\n", bin_path, bin.size());
    std::printf("WAD   : %s (%zu bytes)\n", wad_path, sim.wad.size());

    const uint64_t target_frames = 140;
    const uint64_t max_insts = 400000000ULL;

    std::vector<uint8_t> saved_title;
    std::vector<uint8_t> saved_demo_a;
    std::vector<uint8_t> saved_demo_b;
    std::vector<uint8_t> saved_before_key;
    std::vector<uint8_t> saved_after_key;

    uint64_t last_printed_frame = 0;

    while (!sim.halted && sim.frame_count < target_frames && sim.instret < max_insts) {
        sim.step();

        if (sim.frame_count != last_printed_frame) {
            last_printed_frame = sim.frame_count;
            uint64_t f = sim.frame_count;
            uint64_t cost = sim.frame_insts.back();

            if (f == 2) {
                saved_title = sim.last_frame_idx;
                sim.save_ppm("/tmp/doom_ref_title.ppm");
            }
            if (f == 92) {
                saved_demo_a = sim.last_frame_idx;
            }
            if (f == 112) {
                saved_demo_b = sim.last_frame_idx;
                sim.save_ppm(ppm_path);
            }
            if (f == 116) {
                saved_before_key = sim.last_frame_idx;
                // Press ESCAPE (27) to open the Doom main menu during 3D DEMO1
                sim.push_key(true, 27);
                sim.push_key(false, 27);
            }
            if (f == 122) {
                saved_after_key = sim.last_frame_idx;
                sim.save_ppm("/tmp/doom_ref_menu.ppm");
                // Navigate menu: ENTER (New Game) -> ENTER (Episode 1) -> ENTER (Skill)
                sim.push_key(true, 13);
                sim.push_key(false, 13);
            }
            if (f == 126) {
                sim.push_key(true, 13);
                sim.push_key(false, 13);
            }
            if (f == 130) {
                sim.push_key(true, 13);
                sim.push_key(false, 13);
            }

            if (f <= 4 || f == 40 || f == 85 || f == 92 || f == 100 || f == 112 || f == 116 || f == 122 || f == 135 || f == target_frames) {
                size_t uniq = 0, nb = 0;
                sim.frame_stats(uniq, nb);
                std::printf("[FRAME %3llu] delta_insts=%9llu total_insts=%11llu t_ms=%5llu uniq_rgb=%3zu nonblack=%5zu/%u\n",
                            (unsigned long long)f,
                            (unsigned long long)cost,
                            (unsigned long long)sim.instret,
                            (unsigned long long)(sim.instret / CYCLES_PER_MS),
                            uniq, nb, FB_W * FB_H);
            }
        }
    }

    if (sim.halted) {
        std::fprintf(stderr, "ERROR: Doom halted unexpectedly at frame %llu!\n",
                     (unsigned long long)sim.frame_count);
        return 1;
    }
    if (sim.frame_count < target_frames) {
        std::fprintf(stderr, "ERROR: Only reached %llu / %llu frames in %llu insts!\n",
                     (unsigned long long)sim.frame_count,
                     (unsigned long long)target_frames,
                     (unsigned long long)sim.instret);
        return 1;
    }

    // Compute averages: title screen (frames 3..25) vs unobstructed 3D DEMO1 gameplay (frames 90..115)
    auto avg_range = [&](size_t lo, size_t hi) -> uint64_t {
        uint64_t sum = 0;
        for (size_t i = lo; i < hi && i < sim.frame_insts.size(); i++) sum += sim.frame_insts[i];
        return sum / (hi - lo);
    };
    uint64_t boot_insts = sim.frame_insts[0];
    uint64_t title_avg = avg_range(2, 25);
    uint64_t demo_avg  = avg_range(89, 115);

    auto diff_pixels = [](const std::vector<uint8_t> &a, const std::vector<uint8_t> &b) -> size_t {
        size_t d = 0;
        for (size_t i = 0; i < a.size() && i < b.size(); i++) {
            if (a[i] != b[i]) d++;
        }
        return d;
    };

    size_t title_vs_demo = diff_pixels(saved_title, saved_demo_b);
    size_t demo_motion   = diff_pixels(saved_demo_a, saved_demo_b);
    size_t menu_diff     = diff_pixels(saved_before_key, saved_after_key);

    size_t final_uniq = 0, final_nb = 0;
    sim.frame_stats(final_uniq, final_nb);

    std::printf("\n=== Verification Summary ===\n");
    std::printf("Frames rendered          : %llu\n", (unsigned long long)sim.frame_count);
    std::printf("Boot -> Frame 1          : %llu instructions\n", (unsigned long long)boot_insts);
    std::printf("Title screen avg (f3-25) : %llu instructions/frame\n", (unsigned long long)title_avg);
    std::printf("3D DEMO1 avg (f90-115)   : %llu instructions/frame\n", (unsigned long long)demo_avg);
    std::printf("Pixels changed (title->3D): %zu / %u\n", title_vs_demo, FB_W * FB_H);
    std::printf("Pixels changed (3D motion): %zu / %u\n", demo_motion, FB_W * FB_H);
    std::printf("Pixels changed (ESC menu) : %zu / %u\n", menu_diff, FB_W * FB_H);
    std::printf("Final frame colors/nonblk : %zu unique RGB, %zu non-black pixels\n", final_uniq, final_nb);
    std::printf("Unaligned / OOB traps     : %llu / %llu\n",
                (unsigned long long)sim.unaligned_count,
                (unsigned long long)sim.oob_count);
    std::printf("Screenshots written       : /tmp/doom_ref_title.ppm, %s, /tmp/doom_ref_menu.ppm\n", ppm_path);

    if (final_uniq < 16 || final_nb < 10000 || title_vs_demo < 5000 || demo_motion < 1000) {
        std::fprintf(stderr, "ERROR: Rendered frames look blank or static!\n");
        return 1;
    }
    if (menu_diff < 500) {
        std::fprintf(stderr, "ERROR: Key injection (ESC menu) did not update screen!\n");
        return 1;
    }
    std::printf("PASS: Bare-metal RV32IM Doom booted, rendered 3D DEMO1 gameplay, and handled input cleanly!\n");
    return 0;
}
