#include "neo_dyno_bridge.h"

#include "aig/AIGContext.h"
#include "dyno/Constant.h"
#include "dyno/Context.h"
#include "hw/HWAbstraction.h"
#include "hw/HWContext.h"
#include "hw/HWParser.h"
#include "hw/HWPrinter.h"
#include "hw/HWTypeIDs.h"
#include "hw/passes/CheckPass.h"
#include "meta/MetaContext.h"
#include "op/OpContext.h"
#include "support/ErrorRecovery.h"
#include "type/TypeContext.h"

#include <cstdlib>
#include <cstring>
#include <limits>
#include <sstream>
#include <stdexcept>
#include <string>
#include <string_view>
#include <vector>

namespace {

constexpr uint32_t kInvalidHandle = std::numeric_limits<uint32_t>::max();

struct NeoDynoFatalError : std::runtime_error {
  using std::runtime_error::runtime_error;
};

thread_local std::string g_last_fatal_reason;
thread_local SmallVec<CallableRef<void()>, 16> g_fatal_callbacks;

char *dup_string(const std::string &s, size_t *out_len = nullptr) {
  char *buf = static_cast<char *>(std::malloc(s.size() + 1));
  if (!buf)
    return nullptr;
  std::memcpy(buf, s.data(), s.size());
  buf[s.size()] = '\0';
  if (out_len)
    *out_len = s.size();
  return buf;
}

} // namespace

// Provide exception-based implementations of Dyno's ErrorRecovery hooks so
// errors in CheckPass / HWParser / HWInstrBuilder are caught cleanly at the
// C ABI boundary instead of calling exit(-1).
const char *last_fatal_error_reason() { return g_last_fatal_reason.c_str(); }

void print_note(const char *, std::optional<dyno::DebugSourceLoc>) {}
void print_note(const std::string &, std::optional<dyno::DebugSourceLoc>) {}

__attribute__((noreturn)) void report_fatal_error(const char *reason) {
  g_last_fatal_reason =
      (reason && reason[0] != '\0') ? reason : "dyno fatal error";
  auto callbacks = std::move(g_fatal_callbacks);
  g_fatal_callbacks.clear();
  for (auto cb : Range{callbacks}.reverse())
    cb();
  std::string msg = std::move(g_last_fatal_reason);
  g_last_fatal_reason.clear();
  throw NeoDynoFatalError(msg);
}

__attribute__((noreturn)) void report_fatal_error() {
  if (g_last_fatal_reason.empty())
    g_last_fatal_reason = "dyno fatal error";
  auto callbacks = std::move(g_fatal_callbacks);
  g_fatal_callbacks.clear();
  for (auto cb : Range{callbacks}.reverse())
    cb();
  std::string msg = std::move(g_last_fatal_reason);
  g_last_fatal_reason.clear();
  throw NeoDynoFatalError(msg);
}

__attribute__((noreturn)) void report_fatal_error(const std::string &reason) {
  report_fatal_error(reason.c_str());
}

__attribute__((noreturn)) void report_fatal_error(dyno::Context &,
                                                  const dyno::InstrRef &,
                                                  const char *reason) {
  report_fatal_error(reason);
}

__attribute__((noreturn)) void report_fatal_error(dyno::Context &ctx,
                                                  const dyno::InstrRef &atInstr,
                                                  const std::string &reason) {
  report_fatal_error(ctx, atInstr, reason.c_str());
}

void push_fatal_error_callback(CallableRef<void()> cb) {
  g_fatal_callbacks.emplace_back(cb);
}
void pop_fatal_error_callback() {
  if (!g_fatal_callbacks.empty())
    g_fatal_callbacks.pop_back();
}

struct InsertPointGuard {
  dyno::HWInstrBuilderStack &build;
  InsertPointGuard(dyno::HWInstrBuilderStack &b,
                   dyno::BlockRef_iterator<true> pt)
      : build(b) {
    build.pushInsertPoint(pt);
  }
  ~InsertPointGuard() { build.popInsertPoint(); }
  InsertPointGuard(const InsertPointGuard &) = delete;
  InsertPointGuard &operator=(const InsertPointGuard &) = delete;
};

struct NeoDynoCtx {
  // Dialect contexts must outlive `ctx` and `build`, so declare them first.
  dyno::CoreDialectContext core_ctx;
  dyno::HWDialectContext hw_ctx;
  dyno::OpDialectContext op_ctx;
  dyno::AIGDialectContext aig_ctx;
  dyno::MetaDialectContext meta_ctx;
  dyno::TypeDialectContext type_ctx;

  dyno::Context ctx;
  dyno::HWInstrBuilderStack build;

  std::vector<dyno::ModuleRef> modules;
  std::vector<dyno::RegisterRef> regs;
  std::vector<dyno::TriggerIRef> triggers;
  std::vector<dyno::HWValue> vals;
  std::vector<dyno::IfInstrRef> ifs;
  std::vector<dyno::SwitchInstrRef> switches;

  std::string last_error;
  bool has_src_loc = false;
  std::string src_file;
  uint32_t src_line = 0;
  uint32_t src_col = 0;

  void maybe_add_src_loc(dyno::InstrRef iref) {
    if (has_src_loc && !src_file.empty()) {
      core_ctx.instrSourceLocInfo.addSrcLoc(iref, src_file, src_line, src_col,
                                            src_line, src_col);
    }
  }

  NeoDynoCtx() : ctx(), build(ctx) {
    ctx.registerDialect(core_ctx);
    ctx.registerDialect(hw_ctx);
    ctx.registerDialect(op_ctx);
    ctx.registerDialect(aig_ctx);
    // meta must be registered after core/hw/op/aig (matches dyno-opt.cpp).
    ctx.registerDialect(meta_ctx);
    ctx.registerDialect(type_ctx);
    ctx.getCtx<dyno::TypeDialectContext>().baseTypeNames.registerDialect(
        dyno::DIALECT_HW, dyno::hw::hwTypeDialectTypeNames);
  }

private:
  template <typename T>
  static uint32_t push_handle(std::vector<T> &vec, T val) {
    if (vec.size() >= kInvalidHandle)
      throw std::overflow_error("Dyno handle table exhausted");
    uint32_t idx = static_cast<uint32_t>(vec.size());
    vec.push_back(std::move(val));
    return idx;
  }

public:
  uint32_t push_val(dyno::HWValue v) { return push_handle(vals, v); }
  uint32_t push_mod(dyno::ModuleRef m) { return push_handle(modules, m); }
  uint32_t push_reg(dyno::RegisterRef r) { return push_handle(regs, r); }
  uint32_t push_trig(dyno::TriggerIRef t) { return push_handle(triggers, t); }
  uint32_t push_if(dyno::IfInstrRef i) { return push_handle(ifs, i); }
  uint32_t push_switch(dyno::SwitchInstrRef s) {
    return push_handle(switches, s);
  }

  dyno::HWValue get_val(uint32_t h) const {
    if (h >= vals.size())
      throw std::out_of_range("invalid Dyno HWValue handle");
    return vals[h];
  }

  dyno::RegisterRef get_reg(uint32_t h) const {
    if (h >= regs.size())
      throw std::out_of_range("invalid Dyno Register handle");
    return regs[h];
  }

  dyno::ModuleRef get_mod(uint32_t h) const {
    if (h >= modules.size())
      throw std::out_of_range("invalid Dyno Module handle");
    return modules[h];
  }

  dyno::TriggerIRef get_trig(uint32_t h) const {
    if (h >= triggers.size())
      throw std::out_of_range("invalid Dyno Trigger handle");
    return triggers[h];
  }
};

template <typename F> static uint32_t guard_handle(NeoDynoCtx *ctx, F &&fn) {
  if (!ctx)
    return kInvalidHandle;
  try {
    return fn(*ctx);
  } catch (const std::exception &e) {
    ctx->last_error = e.what();
    return kInvalidHandle;
  } catch (...) {
    ctx->last_error = "unknown C++ exception in neo-dyno";
    return kInvalidHandle;
  }
}

template <typename F> static int guard_status(NeoDynoCtx *ctx, F &&fn) {
  if (!ctx)
    return -1;
  try {
    fn(*ctx);
    return 0;
  } catch (const std::exception &e) {
    ctx->last_error = e.what();
    return -1;
  } catch (...) {
    ctx->last_error = "unknown C++ exception in neo-dyno";
    return -1;
  }
}

extern "C" {

__attribute__((visibility("default"))) NeoDynoCtx *neo_dyno_ctx_new(void) {
  try {
    return new NeoDynoCtx();
  } catch (...) {
    return nullptr;
  }
}

__attribute__((visibility("default"))) void neo_dyno_ctx_free(NeoDynoCtx *ctx) {
  delete ctx;
}

__attribute__((visibility("default"))) const char *
neo_dyno_last_error(const NeoDynoCtx *ctx) {
  if (!ctx || ctx->last_error.empty())
    return nullptr;
  return ctx->last_error.c_str();
}

__attribute__((visibility("default"))) uint32_t
neo_dyno_build_module(NeoDynoCtx *ctx, const char *name_ptr, size_t name_len,
                      const char *file_ptr, size_t file_len, uint32_t line,
                      uint32_t col) {
  return guard_handle(ctx, [&](NeoDynoCtx &c) -> uint32_t {
    if (!name_ptr && name_len > 0)
      throw std::invalid_argument("null module name pointer");
    if (!file_ptr && file_len > 0)
      throw std::invalid_argument("null source file pointer");
    std::string_view name = (name_ptr && name_len > 0)
                                ? std::string_view(name_ptr, name_len)
                                : std::string_view{};
    auto mod = c.build.buildModule(name);
    if (file_ptr && file_len > 0) {
      std::string_view file(file_ptr, file_len);
      c.core_ctx.instrSourceLocInfo.addSrcLoc(mod.iref(), file, line, col, line,
                                              col);
    }
    c.build.setInsertPoint(mod.iref().block().end());
    return c.push_mod(mod);
  });
}

__attribute__((visibility("default"))) int
neo_dyno_set_insert_module_end(NeoDynoCtx *ctx, uint32_t mod_handle) {
  return guard_status(ctx, [&](NeoDynoCtx &c) {
    auto mod = c.get_mod(mod_handle);
    c.build.setInsertPoint(mod.iref().block().end());
  });
}

__attribute__((visibility("default"))) uint32_t
neo_dyno_build_port(NeoDynoCtx *ctx, uint32_t mod_handle, int is_output,
                    uint32_t width, const char *name_ptr, size_t name_len) {
  return guard_handle(ctx, [&](NeoDynoCtx &c) -> uint32_t {
    if (!name_ptr && name_len > 0)
      throw std::invalid_argument("null port name pointer");
    auto mod = c.get_mod(mod_handle);
    auto opc = is_output ? dyno::HW_OUTPUT_REGISTER_DEF
                         : dyno::HW_INPUT_REGISTER_DEF;
    InsertPointGuard ip_guard(c.build, mod.iref().ports_end());
    auto reg = c.build.buildPort(mod.iref(), opc, width);
    c.maybe_add_src_loc(reg.iref());
    if (name_ptr && name_len > 0) {
      c.hw_ctx.regNameInfo.addName(reg, std::string_view(name_ptr, name_len));
    }
    return c.push_reg(reg);
  });
}

__attribute__((visibility("default"))) uint32_t
neo_dyno_build_register(NeoDynoCtx *ctx, uint32_t width, const char *name_ptr,
                        size_t name_len) {
  return guard_handle(ctx, [&](NeoDynoCtx &c) -> uint32_t {
    if (!name_ptr && name_len > 0)
      throw std::invalid_argument("null register name pointer");
    auto reg = c.build.buildRegister(width);
    c.maybe_add_src_loc(reg.iref());
    if (name_ptr && name_len > 0) {
      c.hw_ctx.regNameInfo.addName(reg, std::string_view(name_ptr, name_len));
    }
    return c.push_reg(reg);
  });
}

__attribute__((visibility("default"))) uint32_t
neo_dyno_build_trigger(NeoDynoCtx *ctx, const uint32_t *reg_handles,
                       const uint8_t *sens_modes, size_t count) {
  return guard_handle(ctx, [&](NeoDynoCtx &c) -> uint32_t {
    if (count == 0)
      throw std::invalid_argument("trigger sensitivity list cannot be empty");
    if (!reg_handles || !sens_modes)
      throw std::invalid_argument("null trigger pointer");
    dyno::SensList sens;
    for (size_t i = 0; i < count; i++) {
      auto reg = c.get_reg(reg_handles[i]);
      auto mode = sens_modes[i] == NEO_DYNO_SENS_NEGEDGE
                      ? dyno::SensMode::NEGEDGE
                      : dyno::SensMode::POSEDGE;
      sens.signals.emplace_back(reg, mode);
    }
    auto trig = c.build.buildTrigger(sens);
    if (!trig)
      throw std::runtime_error("buildTrigger returned nullref");
    return c.push_trig(trig);
  });
}

__attribute__((visibility("default"))) int
neo_dyno_build_instance(NeoDynoCtx *ctx, uint32_t child_mod_handle,
                        const uint32_t *port_reg_handles, size_t port_count,
                        const char *name_ptr, size_t name_len) {
  return guard_status(ctx, [&](NeoDynoCtx &c) {
    if (port_count > 0 && !port_reg_handles)
      throw std::invalid_argument("null instance port handle array");
    if (!name_ptr && name_len > 0)
      throw std::invalid_argument("null instance name pointer");
    auto child_mod = c.get_mod(child_mod_handle);
    SmallVec<dyno::RegisterRef, 16> port_regs;
    port_regs.reserve(port_count);
    for (size_t i = 0; i < port_count; i++) {
      port_regs.push_back(c.get_reg(port_reg_handles[i]));
    }
    StringRef inst_name =
        (name_ptr && name_len > 0) ? StringRef(name_ptr, name_len)
                                   : StringRef::emptyRef();
    auto inst = c.build.buildInstance(
        child_mod, ArrayRef<dyno::RegisterRef>(port_regs.begin(), port_regs.end()),
        inst_name);
    c.maybe_add_src_loc(inst);
  });
}

__attribute__((visibility("default"))) int
neo_dyno_begin_comb_process(NeoDynoCtx *ctx) {
  return guard_status(ctx, [&](NeoDynoCtx &c) {
    auto proc = c.build.buildProcess(dyno::HW_COMB_PROCESS_DEF);
    c.maybe_add_src_loc(proc);
    c.build.setInsertPoint(proc.block().end());
  });
}

__attribute__((visibility("default"))) int
neo_dyno_begin_seq_process(NeoDynoCtx *ctx, uint32_t trig_handle) {
  return guard_status(ctx, [&](NeoDynoCtx &c) {
    auto trig = c.get_trig(trig_handle);
    auto proc = c.build.buildProcess(dyno::HW_SEQ_PROCESS_DEF, trig);
    c.maybe_add_src_loc(proc);
    c.build.setInsertPoint(proc.block().end());
  });
}

__attribute__((visibility("default"))) uint32_t
neo_dyno_const_from_bits(NeoDynoCtx *ctx, const char *bits_ptr, size_t width) {
  return guard_handle(ctx, [&](NeoDynoCtx &c) -> uint32_t {
    if (width == 0) {
      return c.push_val(dyno::ConstantRef::zeroBitZero());
    }
    if (!bits_ptr)
      throw std::invalid_argument("null bit string pointer");
    auto parsed = dyno::BigInt::parseBin(ArrayRef<const char>(bits_ptr, width));
    if (!parsed)
      throw std::invalid_argument("invalid binary bit string for Dyno constant");
    auto cref = c.ctx.getStore<dyno::Constant>().findOrInsert(*parsed);
    return c.push_val(cref);
  });
}

__attribute__((visibility("default"))) uint32_t
neo_dyno_const_u64(NeoDynoCtx *ctx, uint64_t val, uint32_t width) {
  return guard_handle(ctx, [&](NeoDynoCtx &c) -> uint32_t {
    if (width == 0) {
      return c.push_val(dyno::ConstantRef::zeroBitZero());
    }
    auto cref =
        dyno::ConstantBuilder{c.ctx.getStore<dyno::Constant>()}.val(width, val).get();
    return c.push_val(cref);
  });
}

__attribute__((visibility("default"))) uint32_t
neo_dyno_build_load(NeoDynoCtx *ctx, uint32_t reg_handle, uint32_t width,
                    uint32_t lo) {
  return guard_handle(ctx, [&](NeoDynoCtx &c) -> uint32_t {
    auto reg = c.get_reg(reg_handle);
    dyno::WireRef w = (lo == 0 && reg.getNumBits() == width)
                          ? c.build.buildLoad(reg)
                          : c.build.buildLoad(reg, width, lo);
    return c.push_val(w);
  });
}

__attribute__((visibility("default"))) int
neo_dyno_build_store(NeoDynoCtx *ctx, uint32_t reg_handle, uint32_t val_handle,
                     int is_defer, uint32_t lo) {
  return guard_status(ctx, [&](NeoDynoCtx &c) {
    auto reg = c.get_reg(reg_handle);
    auto val = c.get_val(val_handle);
    auto st = c.build.buildStore(reg, val, is_defer != 0, dyno::nullref, lo);
    c.maybe_add_src_loc(st);
  });
}

__attribute__((visibility("default"))) uint32_t
neo_dyno_build_unary(NeoDynoCtx *ctx, uint32_t op, uint32_t operand_handle) {
  return guard_handle(ctx, [&](NeoDynoCtx &c) -> uint32_t {
    auto x = c.get_val(operand_handle);
    dyno::ConstantBuilder cbuild{c.ctx.getStore<dyno::Constant>()};
    dyno::HWValue res;
    switch (op) {
    case NEO_DYNO_UNARY_BIT_NOT:
      res = c.build.buildNot(x);
      break;
    case NEO_DYNO_UNARY_LOG_NOT:
      res = c.build.buildICmp(x, cbuild.zeroLike(x).get(), dyno::BigInt::ICMP_EQ);
      break;
    case NEO_DYNO_UNARY_RED_AND:
      res = c.build.buildICmp(x, cbuild.onesLike(x).get(), dyno::BigInt::ICMP_EQ);
      break;
    case NEO_DYNO_UNARY_RED_OR:
      res = c.build.buildICmp(x, cbuild.zeroLike(x).get(), dyno::BigInt::ICMP_NE);
      break;
    case NEO_DYNO_UNARY_RED_XOR:
      res = c.build.buildRedXor(x);
      break;
    default:
      throw std::invalid_argument("unknown unary op");
    }
    return c.push_val(res);
  });
}

__attribute__((visibility("default"))) uint32_t
neo_dyno_build_binary(NeoDynoCtx *ctx, uint32_t op, uint32_t lhs_handle,
                      uint32_t rhs_handle) {
  return guard_handle(ctx, [&](NeoDynoCtx &c) -> uint32_t {
    auto a = c.get_val(lhs_handle);
    auto b = c.get_val(rhs_handle);
    dyno::HWValue res;
    switch (op) {
    case NEO_DYNO_BIN_BIT_AND:
      res = c.build.buildAnd(a, b);
      break;
    case NEO_DYNO_BIN_BIT_OR:
      res = c.build.buildOr(a, b);
      break;
    case NEO_DYNO_BIN_BIT_XOR:
      res = c.build.buildXor(a, b);
      break;
    case NEO_DYNO_BIN_ADD:
      res = c.build.buildAdd(a, b);
      break;
    case NEO_DYNO_BIN_SUB:
      res = c.build.buildSub(a, b);
      break;
    case NEO_DYNO_BIN_MUL:
      res = c.build.buildMul(a, b);
      break;
    case NEO_DYNO_BIN_UDIV:
      res = c.build.buildUDiv(a, b);
      break;
    case NEO_DYNO_BIN_UMOD:
      res = c.build.buildUMod(a, b);
      break;
    case NEO_DYNO_BIN_SHL:
      res = c.build.buildSLL(a, b);
      break;
    case NEO_DYNO_BIN_LSHR:
      res = c.build.buildSRL(a, b);
      break;
    case NEO_DYNO_BIN_ASHR:
      res = c.build.buildSRA(a, b);
      break;
    case NEO_DYNO_BIN_EQ:
      res = c.build.buildICmp(a, b, dyno::BigInt::ICMP_EQ);
      break;
    case NEO_DYNO_BIN_NEQ:
      res = c.build.buildICmp(a, b, dyno::BigInt::ICMP_NE);
      break;
    case NEO_DYNO_BIN_ULT:
      res = c.build.buildICmp(a, b, dyno::BigInt::ICMP_ULT);
      break;
    case NEO_DYNO_BIN_ULE:
      res = c.build.buildICmp(a, b, dyno::BigInt::ICMP_ULE);
      break;
    case NEO_DYNO_BIN_UGT:
      res = c.build.buildICmp(a, b, dyno::BigInt::ICMP_UGT);
      break;
    case NEO_DYNO_BIN_UGE:
      res = c.build.buildICmp(a, b, dyno::BigInt::ICMP_UGE);
      break;
    case NEO_DYNO_BIN_SLT:
      res = c.build.buildICmp(a, b, dyno::BigInt::ICMP_SLT);
      break;
    case NEO_DYNO_BIN_SLE:
      res = c.build.buildICmp(a, b, dyno::BigInt::ICMP_SLE);
      break;
    case NEO_DYNO_BIN_SGT:
      res = c.build.buildICmp(a, b, dyno::BigInt::ICMP_SGT);
      break;
    case NEO_DYNO_BIN_SGE:
      res = c.build.buildICmp(a, b, dyno::BigInt::ICMP_SGE);
      break;
    default:
      throw std::invalid_argument("unknown binary op");
    }
    return c.push_val(res);
  });
}

__attribute__((visibility("default"))) uint32_t
neo_dyno_build_splice(NeoDynoCtx *ctx, uint32_t operand_handle, uint32_t len,
                      uint32_t lo) {
  return guard_handle(ctx, [&](NeoDynoCtx &c) -> uint32_t {
    auto x = c.get_val(operand_handle);
    auto res = c.build.buildSplice(x, len, lo);
    return c.push_val(res);
  });
}

__attribute__((visibility("default"))) uint32_t
neo_dyno_build_concat(NeoDynoCtx *ctx, const uint32_t *val_handles,
                      size_t count) {
  return guard_handle(ctx, [&](NeoDynoCtx &c) -> uint32_t {
    if (count > 0 && !val_handles)
      throw std::invalid_argument("null concat handle array");
    SmallVec<dyno::HWValue, 8> vals;
    vals.reserve(count);
    for (size_t i = 0; i < count; i++) {
      vals.push_back(c.get_val(val_handles[i]));
    }
    auto res = c.build.buildConcat(ArrayRef<dyno::HWValue>(vals.begin(), vals.end()));
    return c.push_val(res);
  });
}

__attribute__((visibility("default"))) uint32_t
neo_dyno_build_repeat(NeoDynoCtx *ctx, uint32_t operand_handle,
                      uint32_t count) {
  return guard_handle(ctx, [&](NeoDynoCtx &c) -> uint32_t {
    auto x = c.get_val(operand_handle);
    auto res = c.build.buildRepeat(x, count);
    return c.push_val(res);
  });
}

__attribute__((visibility("default"))) uint32_t
neo_dyno_build_zext(NeoDynoCtx *ctx, uint32_t operand_handle, uint32_t width) {
  return guard_handle(ctx, [&](NeoDynoCtx &c) -> uint32_t {
    auto x = c.get_val(operand_handle);
    auto res = c.build.buildZExt(width, x);
    return c.push_val(res);
  });
}

__attribute__((visibility("default"))) uint32_t
neo_dyno_build_sext(NeoDynoCtx *ctx, uint32_t operand_handle, uint32_t width) {
  return guard_handle(ctx, [&](NeoDynoCtx &c) -> uint32_t {
    auto x = c.get_val(operand_handle);
    auto res = c.build.buildSExt(width, x);
    return c.push_val(res);
  });
}

__attribute__((visibility("default"))) uint32_t
neo_dyno_build_mux(NeoDynoCtx *ctx, uint32_t cond_handle, uint32_t then_handle,
                   uint32_t else_handle) {
  return guard_handle(ctx, [&](NeoDynoCtx &c) -> uint32_t {
    auto cond = c.get_val(cond_handle);
    auto t = c.get_val(then_handle);
    auto e = c.get_val(else_handle);
    auto res = c.build.buildMux(cond, t, e);
    return c.push_val(res);
  });
}

__attribute__((visibility("default"))) uint32_t
neo_dyno_begin_if(NeoDynoCtx *ctx, uint32_t cond_handle, int has_else) {
  return guard_handle(ctx, [&](NeoDynoCtx &c) -> uint32_t {
    auto cond = c.get_val(cond_handle);
    auto if_instr = has_else ? c.build.buildIfElse(cond) : c.build.buildIf(cond);
    uint32_t idx = c.push_if(if_instr);
    c.build.pushInsertPoint(if_instr.getTrueBlock().end());
    return idx;
  });
}

__attribute__((visibility("default"))) int
neo_dyno_if_else(NeoDynoCtx *ctx, uint32_t if_handle) {
  return guard_status(ctx, [&](NeoDynoCtx &c) {
    if (if_handle >= c.ifs.size())
      throw std::out_of_range("invalid Dyno If handle");
    c.build.setInsertPoint(c.ifs[if_handle].getFalseBlock().end());
  });
}

__attribute__((visibility("default"))) int neo_dyno_end_if(NeoDynoCtx *ctx) {
  return guard_status(ctx, [&](NeoDynoCtx &c) { c.build.popInsertPoint(); });
}

__attribute__((visibility("default"))) uint32_t
neo_dyno_begin_switch(NeoDynoCtx *ctx, uint32_t cond_handle) {
  return guard_handle(ctx, [&](NeoDynoCtx &c) -> uint32_t {
    auto cond = c.get_val(cond_handle);
    auto sw = c.build.buildSwitch(cond);
    uint32_t idx = c.push_switch(sw);
    c.build.pushInsertPoint(sw.block().end());
    return idx;
  });
}

__attribute__((visibility("default"))) int
neo_dyno_begin_case(NeoDynoCtx *ctx, uint32_t switch_handle,
                    const uint32_t *label_handles, size_t label_count) {
  return guard_status(ctx, [&](NeoDynoCtx &c) {
    if (label_count > 0 && !label_handles)
      throw std::invalid_argument("null case label handle array");
    if (switch_handle >= c.switches.size())
      throw std::out_of_range("invalid Dyno Switch handle");
    auto sw = c.switches[switch_handle];
    SmallVec<dyno::HWValue, 8> labels;
    labels.reserve(label_count);
    for (size_t i = 0; i < label_count; i++) {
      labels.push_back(c.get_val(label_handles[i]));
    }
    c.build.setInsertPoint(sw.block().end());
    auto case_instr = c.build.buildCase(
        ArrayRef<dyno::HWValue>(labels.begin(), labels.end()), dyno::OP_CASE);
    c.build.pushInsertPoint(case_instr.block().end());
  });
}

__attribute__((visibility("default"))) int neo_dyno_end_case(NeoDynoCtx *ctx) {
  return guard_status(ctx, [&](NeoDynoCtx &c) { c.build.popInsertPoint(); });
}

__attribute__((visibility("default"))) int
neo_dyno_begin_case_default(NeoDynoCtx *ctx, uint32_t switch_handle) {
  return guard_status(ctx, [&](NeoDynoCtx &c) {
    if (switch_handle >= c.switches.size())
      throw std::out_of_range("invalid Dyno Switch handle");
    auto sw = c.switches[switch_handle];
    c.build.setInsertPoint(sw.block().end());
    auto def_instr = c.build.buildDefaultCase();
    c.build.pushInsertPoint(def_instr.block().end());
  });
}

__attribute__((visibility("default"))) int
neo_dyno_end_switch(NeoDynoCtx *ctx) {
  return guard_status(ctx, [&](NeoDynoCtx &c) { c.build.popInsertPoint(); });
}

__attribute__((visibility("default"))) int neo_dyno_check(NeoDynoCtx *ctx) {
  return guard_status(ctx, [&](NeoDynoCtx &c) {
    dyno::CheckPass check{c.ctx};
    check.run();
  });
}

__attribute__((visibility("default"))) char *neo_dyno_print(NeoDynoCtx *ctx,
                                                            size_t *out_len) {
  if (!ctx)
    return nullptr;
  try {
    std::ostringstream oss;
    dyno::HWCtxPrinter printer{ctx->ctx, oss};
    printer.printCtx();
    return dup_string(oss.str(), out_len);
  } catch (const std::exception &e) {
    ctx->last_error = e.what();
    return nullptr;
  } catch (...) {
    ctx->last_error = "unknown C++ exception during HWCtxPrinter::printCtx";
    return nullptr;
  }
}

__attribute__((visibility("default"))) int
neo_dyno_verify_parse_text(const char *text_ptr, size_t text_len,
                           char **err_out) {
  if (err_out)
    *err_out = nullptr;
  if (text_len > 0 && !text_ptr) {
    if (err_out)
      *err_out = dup_string("null Dyno text pointer");
    return -1;
  }
  try {
    NeoDynoCtx parsed;
    dyno::HWParser parser{parsed.ctx};
    const char *safe_ptr = (text_ptr && text_len > 0) ? text_ptr : "";
    parser.parse(ArrayRef<char>(const_cast<char *>(safe_ptr), text_len),
                 "<neo-dyno>");
    for (auto mod : parsed.ctx.getStore<dyno::Module>()) {
      mod.iref().rebuildCache();
    }
    dyno::CheckPass check{parsed.ctx};
    check.run();
    return 0;
  } catch (const std::exception &e) {
    if (err_out)
      *err_out = dup_string(e.what());
    return -1;
  } catch (...) {
    if (err_out)
      *err_out = dup_string("unknown C++ exception during HWParser/CheckPass");
    return -1;
  }
}

__attribute__((visibility("default"))) void
neo_dyno_set_src_loc(NeoDynoCtx *ctx, const char *file_ptr, size_t file_len,
                     uint32_t line, uint32_t col) {
  if (!ctx)
    return;
  if (!file_ptr || file_len == 0) {
    ctx->has_src_loc = false;
    ctx->src_file.clear();
    return;
  }
  ctx->src_file.assign(file_ptr, file_len);
  ctx->src_line = line;
  ctx->src_col = col;
  ctx->has_src_loc = true;
}

__attribute__((visibility("default"))) void
neo_dyno_clear_src_loc(NeoDynoCtx *ctx) {
  if (!ctx)
    return;
  ctx->has_src_loc = false;
  ctx->src_file.clear();
}

__attribute__((visibility("default"))) void neo_dyno_free_string(char *ptr) {
  std::free(ptr);
}

} // extern "C"
