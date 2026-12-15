// RV32IM Out-of-Order CPU Doom Harness (shared by neo-sim and Verilator, native CLI and Emscripten WASM).
//
// Compile modes:
//   - Default: neo-sim (`Top.sim.hpp`, class `TopSim`)
//   - -DSIM_VERILATOR: Verilator (`VTop.h`, class `VTop`)
//   - -DDOOM_WASM: Exports C API for WebAssembly Web Worker (no main())
//   - -DDOOM_NATIVE: Standalone CLI runner/benchmark + PPM screenshot dumper

#include <algorithm>
#include <array>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <fstream>
#include <memory>
#include <string>
#include <vector>

#ifdef __EMSCRIPTEN__
#include <emscripten/emscripten.h>
#define DOOM_EXPORT extern "C" EMSCRIPTEN_KEEPALIVE
#else
#define DOOM_EXPORT extern "C"
#endif

#ifdef SIM_VERILATOR
#include "VTop.h"
#include "verilated.h"
using Model = VTop;
static constexpr const char* kEngineName = "Verilator";
#else
#include "Top.sim.hpp"
using Model = TopSim;
static constexpr const char* kEngineName = "neo-sim";
#endif

namespace {

constexpr uint32_t kRamSize = 32u * 1024u * 1024u; // 32 MiB RAM at 0x0000_0000
constexpr uint32_t kWadBase = 0x10000000u;         // WAD ROM at 0x1000_0000
constexpr uint32_t kMaxWadSize = 32u * 1024u * 1024u;
constexpr uint32_t kMaxRomSize = 2u * 1024u * 1024u;

constexpr uint32_t kMmioBase        = 0x20000000u;
constexpr uint32_t kMmioFbPresent   = 0x20000000u;
constexpr uint32_t kMmioPaletteAddr = 0x20000004u;
constexpr uint32_t kMmioTimerMs     = 0x20000008u;
constexpr uint32_t kMmioKeyEvent    = 0x2000000Cu;
constexpr uint32_t kMmioUartTx      = 0x20000010u;
constexpr uint32_t kMmioWadSize     = 0x20000014u;
constexpr uint32_t kMmioFbWidth     = 0x20000018u;
constexpr uint32_t kMmioFbHeight    = 0x2000001Cu;

constexpr uint32_t kFbWidth  = 320u;
constexpr uint32_t kFbHeight = 200u;
constexpr uint32_t kFbPixels = kFbWidth * kFbHeight;

constexpr uint32_t kKeyQueueCap  = 128u;
constexpr uint32_t kUartQueueCap = 16384u;

struct DoomMachine {
#ifdef SIM_VERILATOR
    std::unique_ptr<VerilatedContext> vctx;
#endif
    std::unique_ptr<Model> cpu;
    std::vector<uint8_t> ram;
    std::vector<uint8_t> rom_stage;
    std::vector<uint8_t> wad;
    uint32_t rom_size = 0;
    uint32_t wad_size = 0;
    uint32_t cycles_per_ms = 70000u;

    std::array<uint32_t, 256> palette{};
    std::array<uint32_t, kFbPixels> rgba_fb{};

    std::array<uint32_t, kKeyQueueCap> key_q{};
    uint32_t key_head = 0;
    uint32_t key_tail = 0;

    std::array<uint8_t, kUartQueueCap> uart_q{};
    uint32_t uart_head = 0;
    uint32_t uart_tail = 0;
    bool uart_stdout = false;

    uint64_t cycles = 0;
    uint64_t retired = 0;
    uint32_t frames = 0;
    uint32_t redirects = 0;
    uint32_t dual_issues = 0;
    uint32_t ooo_issues = 0;
    bool frame_presented = false;
    bool halted = false;

    DoomMachine() {
        ram.resize(kRamSize, 0);
        // Default grayscale palette before Doom installs PLAYPAL.
        for (uint32_t i = 0; i < 256u; ++i) {
            palette[i] = 0xFF000000u | (i << 16) | (i << 8) | i;
        }
    }

    inline void push_key(uint32_t doom_key, uint32_t pressed) {
        uint32_t next = (key_tail + 1u) & (kKeyQueueCap - 1u);
        if (next == key_head) return;
        key_q[key_tail] = 0x80000000u | ((pressed ? 1u : 0u) << 8) | (doom_key & 0xFFu);
        key_tail = next;
    }

    inline uint32_t pop_key() {
        if (key_head == key_tail) return 0u;
        uint32_t ev = key_q[key_head];
        key_head = (key_head + 1u) & (kKeyQueueCap - 1u);
        return ev;
    }

    inline void push_uart(uint8_t ch) {
        if (uart_stdout) {
            std::fputc(static_cast<int>(ch), stdout);
            if (ch == '\n') std::fflush(stdout);
        }
        uint32_t next = (uart_tail + 1u) & (kUartQueueCap - 1u);
        if (next == uart_head) {
            uart_head = (uart_head + 1u) & (kUartQueueCap - 1u);
        }
        uart_q[uart_tail] = ch;
        uart_tail = next;
    }

    uint32_t read_uart(uint8_t* dst, uint32_t max_len) {
        uint32_t n = 0;
        while (n < max_len && uart_head != uart_tail) {
            dst[n++] = uart_q[uart_head];
            uart_head = (uart_head + 1u) & (kUartQueueCap - 1u);
        }
        return n;
    }

    inline uint32_t fetch32(uint32_t addr) const noexcept {
        if (__builtin_expect(addr <= kRamSize - 4u, 1)) {
            uint32_t v;
            std::memcpy(&v, ram.data() + addr, 4);
            return v;
        }
        return 0x00000013u; // NOP
    }

    uint32_t load32_slow(uint32_t addr, uint64_t cur_cycles) {
        if (addr >= kWadBase && addr < kWadBase + kMaxWadSize) {
            uint32_t off = addr - kWadBase;
            if (off + 4u <= wad_size) {
                uint32_t v;
                std::memcpy(&v, wad.data() + off, 4);
                return v;
            }
            uint32_t v = 0;
            for (uint32_t i = 0; i < 4u; ++i) {
                if (off + i < wad_size) {
                    v |= uint32_t(wad[off + i]) << (8u * i);
                }
            }
            return v;
        }
        if ((addr & 0xFFFF0000u) == kMmioBase) {
            switch (addr) {
                case kMmioTimerMs:
                    return uint32_t(cur_cycles / uint64_t(cycles_per_ms));
                case kMmioKeyEvent:
                    return pop_key();
                case kMmioWadSize:
                    return wad_size;
                case kMmioFbWidth:
                    return kFbWidth;
                case kMmioFbHeight:
                    return kFbHeight;
                default:
                    return 0u;
            }
        }
        if (addr < kRamSize) {
            uint32_t v = 0;
            for (uint32_t i = 0; i < 4u && addr + i < kRamSize; ++i) {
                v |= uint32_t(ram[addr + i]) << (8u * i);
            }
            return v;
        }
        return 0u;
    }

    inline uint32_t load32(uint32_t addr, uint64_t cur_cycles) {
        if (__builtin_expect(addr <= kRamSize - 4u, 1)) {
            uint32_t v;
            std::memcpy(&v, ram.data() + addr, 4);
            return v;
        }
        return load32_slow(addr, cur_cycles);
    }

    void store_slow(uint32_t addr, uint32_t data, uint8_t mask) {
        if ((addr & 0xFFFF0000u) == kMmioBase) {
            switch (addr) {
                case kMmioPaletteAddr: {
                    if (data <= kRamSize - 256u * 4u) {
                        std::memcpy(palette.data(), ram.data() + data, 256u * 4u);
                    }
                    break;
                }
                case kMmioFbPresent: {
                    if (data <= kRamSize - kFbPixels) {
                        const uint8_t* src = ram.data() + data;
                        uint32_t* dst = rgba_fb.data();
                        const uint32_t* pal = palette.data();
                        for (uint32_t i = 0; i < kFbPixels; ++i) {
                            dst[i] = pal[src[i]];
                        }
                    }
                    frames += 1u;
                    frame_presented = true;
                    break;
                }
                case kMmioUartTx: {
                    push_uart(uint8_t(data & 0xFFu));
                    break;
                }
                default:
                    break;
            }
            return;
        }
        if (addr < kRamSize) {
            for (uint32_t i = 0; i < 4u; ++i) {
                if ((mask & (1u << i)) && (addr + i < kRamSize)) {
                    ram[addr + i] = uint8_t((data >> (8u * i)) & 0xFFu);
                }
            }
        }
    }

    inline void store(uint32_t addr, uint32_t data, uint8_t mask) {
        if (__builtin_expect(addr <= kRamSize - 4u, 1)) {
            if (__builtin_expect(mask == 0xFu, 1)) {
                std::memcpy(ram.data() + addr, &data, 4);
            } else if (mask == 0x1u) {
                ram[addr] = uint8_t(data);
            } else if (mask == 0x3u) {
                uint16_t h = uint16_t(data);
                std::memcpy(ram.data() + addr, &h, 2);
            } else {
                for (uint32_t i = 0; i < 4u; ++i) {
                    if (mask & (1u << i)) {
                        ram[addr + i] = uint8_t((data >> (8u * i)) & 0xFFu);
                    }
                }
            }
            return;
        }
        store_slow(addr, data, mask);
    }

    bool init(uint32_t in_rom_size, uint32_t in_wad_size, uint32_t in_cycles_per_ms) {
        if (in_rom_size == 0 || in_rom_size > kMaxRomSize || in_rom_size > rom_stage.size()) {
            return false;
        }
        if (in_wad_size > kMaxWadSize || in_wad_size > wad.size()) {
            return false;
        }
        rom_size = in_rom_size;
        wad_size = in_wad_size;
        cycles_per_ms = in_cycles_per_ms > 0 ? in_cycles_per_ms : 70000u;

        std::memset(ram.data(), 0, ram.size());
        std::memcpy(ram.data(), rom_stage.data(), rom_size);
        std::memset(rgba_fb.data(), 0, sizeof(rgba_fb));
        for (uint32_t i = 0; i < 256u; ++i) {
            palette[i] = 0xFF000000u | (i << 16) | (i << 8) | i;
        }

        key_head = key_tail = 0;
        uart_head = uart_tail = 0;
        cycles = 0;
        retired = 0;
        frames = 0;
        redirects = 0;
        dual_issues = 0;
        ooo_issues = 0;
        frame_presented = false;
        halted = false;

        cpu.reset();
#ifdef SIM_VERILATOR
        vctx = std::make_unique<VerilatedContext>();
        vctx->threads(1);
        cpu = std::make_unique<Model>(vctx.get());
        cpu->fetch_valid = 0;
        cpu->insn = 0x00000013u;
        cpu->dmem_rdata = 0;
        cpu->clk_rst = 1;
        for (int i = 0; i < 3; ++i) {
            cpu->clk = 0;
            cpu->eval();
            cpu->clk = 1;
            cpu->eval();
        }
        cpu->clk_rst = 0;
        cpu->eval();
#else
        cpu = std::make_unique<Model>();
        cpu->neo_capture_assertions = true;
        cpu->fetch_valid = 0;
        cpu->insn = 0x00000013u;
        cpu->dmem_rdata = 0;
        for (int i = 0; i < 3; ++i) {
            cpu->step_reset();
        }
#endif
        return true;
    }

    int step_cycles(uint32_t max_cycles) {
        if (!cpu || halted) return halted ? 2 : 0;

        Model& m = *cpu;
        uint8_t* const ram_ptr = ram.data();
        uint64_t cyc = cycles;
        uint64_t ret = retired;
        uint32_t redir = redirects;
        uint32_t dual = dual_issues;
        uint32_t ooo = ooo_issues;
        frame_presented = false;

        int status = 0;

#ifndef SIM_VERILATOR
        // neo-sim's fused driver: one inlined loop over the CPU's clock edges. The callback
        // sees the outputs of the current state and supplies this edge's inputs, so the
        // model's state-only logic stays in registers and outputs read here alone survive.
        uint32_t rdata = m.dmem_rdata;
        uint32_t stepped = 0;
        m.run([&](const Model::Outputs& o, Model::Inputs& in) -> bool {
            if (__builtin_expect(frame_presented, 0)) {
                status = 1;
                return false;
            }
            if (stepped == max_cycles) return false;
            if (__builtin_expect(o.halted != 0, 0)) {
                halted = true;
                status = 2;
                return false;
            }

            // 1. Provide instruction at current PC.
            const uint32_t pc = o.pc;
            uint32_t insn = 0x00000013u;
            if (__builtin_expect(pc <= kRamSize - 4u, 1)) std::memcpy(&insn, ram_ptr + pc, 4);
            in.fetch_valid = 1;
            in.insn = insn;

            // 2. Provide combinational data load if ROB head is issuing a load.
            if (__builtin_expect(o.dmem_re != 0, 0)) rdata = load32(o.dmem_raddr, cyc);
            in.dmem_rdata = rdata;

            // 3. Commit retiring store on this rising edge.
            if (__builtin_expect(o.dmem_we != 0, 0)) {
                store(o.dmem_waddr, o.dmem_wdata, static_cast<uint8_t>(o.dmem_wmask));
            }

            // 4. Sample retirement / issue metrics on this rising edge.
            ret += static_cast<uint64_t>(o.commit & 1u);
            redir += static_cast<uint32_t>(o.redirect & 1u);
            dual += static_cast<uint32_t>(o.dual_issue & 1u);
            ooo += static_cast<uint32_t>(o.out_of_order & 1u);
            ++cyc;
            ++stepped;
            return true;
        }, uint64_t(max_cycles) + 1u);
        // The loop also ends after `max_cycles` edges; report a frame or halt from the last one.
        if (status == 0 && frame_presented) status = 1;
        if (status == 0 && m.halted != 0) {
            halted = true;
            status = 2;
        }
#else
        m.fetch_valid = 1;

        for (uint32_t i = 0; i < max_cycles; ++i) {
            // 1. Provide instruction at current PC (state-only output).
            const uint32_t pc = m.pc;
            if (__builtin_expect(pc <= kRamSize - 4u, 1)) {
                uint32_t insn;
                std::memcpy(&insn, ram_ptr + pc, 4);
                m.insn = insn;
            } else {
                m.insn = 0x00000013u;
            }

            // 2. Provide combinational data load if ROB head is issuing a load.
            if (__builtin_expect(m.dmem_re != 0, 0)) {
                m.dmem_rdata = load32(m.dmem_raddr, cyc);
            }

            // 3. Commit retiring store on this rising edge.
            if (__builtin_expect(m.dmem_we != 0, 0)) {
                store(m.dmem_waddr, m.dmem_wdata, static_cast<uint8_t>(m.dmem_wmask));
            }

            // 4. Sample retirement / issue metrics on this rising edge.
            ret += static_cast<uint64_t>(m.commit & 1u);
            redir += static_cast<uint32_t>(m.redirect & 1u);
            dual += static_cast<uint32_t>(m.dual_issue & 1u);
            ooo += static_cast<uint32_t>(m.out_of_order & 1u);

            // 5. Advance RTL clock by one cycle.
            m.clk = 0;
            m.eval();
            m.clk = 1;
            m.eval();
            ++cyc;

            if (__builtin_expect(frame_presented, 0)) {
                status = 1;
                break;
            }
            if (__builtin_expect(m.halted != 0, 0)) {
                halted = true;
                status = 2;
                break;
            }
        }
#endif

        cycles = cyc;
        retired = ret;
        redirects = redir;
        dual_issues = dual;
        ooo_issues = ooo;
        return status;
    }
};

DoomMachine& machine() {
    static DoomMachine inst;
    return inst;
}

} // namespace

// ---------------------------------------------------------------------------
// Exported C API (used by Emscripten WASM Web Workers and optional FFI)
// ---------------------------------------------------------------------------
DOOM_EXPORT uint8_t* doom_get_rom_buf(uint32_t max_bytes) {
    auto& m = machine();
    uint32_t sz = std::min(max_bytes, kMaxRomSize);
    if (m.rom_stage.size() < sz) m.rom_stage.resize(sz);
    return m.rom_stage.data();
}

DOOM_EXPORT uint8_t* doom_get_wad_buf(uint32_t max_bytes) {
    auto& m = machine();
    uint32_t sz = std::min(max_bytes, kMaxWadSize);
    if (m.wad.size() < sz) m.wad.resize(sz);
    return m.wad.data();
}

DOOM_EXPORT int doom_init(uint32_t rom_size, uint32_t wad_size, uint32_t cycles_per_ms) {
    return machine().init(rom_size, wad_size, cycles_per_ms) ? 1 : 0;
}

DOOM_EXPORT int doom_step(uint32_t max_cycles) {
    return machine().step_cycles(max_cycles);
}

DOOM_EXPORT uint32_t* doom_get_fb_ptr() {
    return machine().rgba_fb.data();
}

DOOM_EXPORT void doom_push_key(uint32_t doom_key, uint32_t pressed) {
    machine().push_key(doom_key, pressed);
}

DOOM_EXPORT double doom_get_cycles() {
    return static_cast<double>(machine().cycles);
}

DOOM_EXPORT double doom_get_retired() {
    return static_cast<double>(machine().retired);
}

DOOM_EXPORT uint32_t doom_get_frames() {
    return machine().frames;
}

DOOM_EXPORT uint32_t doom_get_redirects() {
    return machine().redirects;
}

DOOM_EXPORT uint32_t doom_get_dual_issues() {
    return machine().dual_issues;
}

DOOM_EXPORT uint32_t doom_get_ooo_issues() {
    return machine().ooo_issues;
}

DOOM_EXPORT uint32_t doom_get_pc() {
    auto& m = machine();
    return m.cpu ? static_cast<uint32_t>(m.cpu->pc) : 0u;
}

DOOM_EXPORT uint32_t doom_read_uart(uint8_t* dst, uint32_t max_len) {
    return machine().read_uart(dst, max_len);
}

DOOM_EXPORT void doom_set_cycles_per_ms(uint32_t cycles_per_ms) {
    if (cycles_per_ms > 0) machine().cycles_per_ms = cycles_per_ms;
}

// ---------------------------------------------------------------------------
// Native CLI Runner / Benchmark / PPM Verification Driver
// ---------------------------------------------------------------------------
#ifdef DOOM_NATIVE

static bool read_file_bytes(const std::string& path, std::vector<uint8_t>& out) {
    std::ifstream f(path, std::ios::binary | std::ios::ate);
    if (!f) return false;
    auto size = f.tellg();
    if (size < 0) return false;
    out.resize(static_cast<size_t>(size));
    f.seekg(0, std::ios::beg);
    return bool(f.read(reinterpret_cast<char*>(out.data()), size));
}

static uint64_t hash_fb(const std::array<uint32_t, kFbPixels>& fb) {
    uint64_t h = 14695981039346656037ULL;
    for (uint32_t px : fb) {
        h ^= uint64_t(px);
        h *= 1099511628211ULL;
    }
    return h;
}

static bool save_ppm(const std::string& path, const std::array<uint32_t, kFbPixels>& fb) {
    std::ofstream f(path, std::ios::binary);
    if (!f) return false;
    f << "P6\n" << kFbWidth << " " << kFbHeight << "\n255\n";
    for (uint32_t px : fb) {
        char rgb[3] = {
            char(px & 0xFFu),
            char((px >> 8) & 0xFFu),
            char((px >> 16) & 0xFFu),
        };
        f.write(rgb, 3);
    }
    return bool(f);
}

int main(int argc, char** argv) {
    std::string rom_path = "build/doom.bin";
    std::string wad_path = "freedoom_demo.wad";
    uint32_t target_frames = 35;
    uint32_t cycles_per_ms = 70000;
    std::string ppm_path;
    bool quiet = false;

    for (int i = 1; i < argc; ++i) {
        std::string a = argv[i];
        if (a == "--rom" && i + 1 < argc) rom_path = argv[++i];
        else if (a == "--wad" && i + 1 < argc) wad_path = argv[++i];
        else if (a == "--frames" && i + 1 < argc) target_frames = uint32_t(std::stoul(argv[++i]));
        else if (a == "--cycles-per-ms" && i + 1 < argc) cycles_per_ms = uint32_t(std::stoul(argv[++i]));
        else if (a == "--ppm" && i + 1 < argc) ppm_path = argv[++i];
        else if (a == "--quiet") quiet = true;
    }

    auto& m = machine();
    if (!read_file_bytes(rom_path, m.rom_stage)) {
        std::fprintf(stderr, "Failed to read ROM: %s\n", rom_path.c_str());
        return 1;
    }
    if (!read_file_bytes(wad_path, m.wad)) {
        std::fprintf(stderr, "Failed to read WAD: %s\n", wad_path.c_str());
        return 1;
    }
    m.uart_stdout = !quiet;

    if (!m.init(uint32_t(m.rom_stage.size()), uint32_t(m.wad.size()), cycles_per_ms)) {
        std::fprintf(stderr, "Failed to initialize Doom machine\n");
        return 1;
    }

    using namespace std::chrono;
    const auto t0 = steady_clock::now();
    uint64_t prev_cycles = 0;
    uint64_t frame1_cycles = 0;
    uint64_t last_fb_hash = 0;

    while (m.frames < target_frames && !m.halted) {
        int st = m.step_cycles(1000000u);
        if (st == 1) {
            uint64_t delta = m.cycles - prev_cycles;
            prev_cycles = m.cycles;
            if (m.frames == 1) frame1_cycles = m.cycles;
            last_fb_hash = hash_fb(m.rgba_fb);
            if (!quiet && (m.frames <= 5 || m.frames % 10 == 0 || m.frames == target_frames)) {
                double elapsed = duration<double>(steady_clock::now() - t0).count();
                std::fprintf(stderr,
                    "[%s] frame %3u | cyc=%10llu (+%8llu) | ret=%10llu | IPC=%.3f | %.2f Mcyc/s | fb=%016llx\n",
                    kEngineName, m.frames,
                    static_cast<unsigned long long>(m.cycles),
                    static_cast<unsigned long long>(delta),
                    static_cast<unsigned long long>(m.retired),
                    m.cycles ? double(m.retired) / double(m.cycles) : 0.0,
                    elapsed > 0 ? (double(m.cycles) / 1e6) / elapsed : 0.0,
                    static_cast<unsigned long long>(last_fb_hash));
            }
        }
    }

    const double total_s = duration<double>(steady_clock::now() - t0).count();
    if (!ppm_path.empty()) {
        save_ppm(ppm_path, m.rgba_fb);
    }

    std::fprintf(stderr,
        "SUMMARY engine=%s frames=%u cycles=%llu retired=%llu ipc=%.4f mcycles_s=%.3f fps=%.2f boot_cycles=%llu redirects=%u dual=%u ooo=%u fb_hash=%016llx wall_s=%.3f\n",
        kEngineName, m.frames,
        static_cast<unsigned long long>(m.cycles),
        static_cast<unsigned long long>(m.retired),
        m.cycles ? double(m.retired) / double(m.cycles) : 0.0,
        total_s > 0 ? (double(m.cycles) / 1e6) / total_s : 0.0,
        total_s > 0 ? double(m.frames) / total_s : 0.0,
        static_cast<unsigned long long>(frame1_cycles),
        m.redirects, m.dual_issues, m.ooo_issues,
        static_cast<unsigned long long>(last_fb_hash),
        total_s);
    return 0;
}

#endif // DOOM_NATIVE
