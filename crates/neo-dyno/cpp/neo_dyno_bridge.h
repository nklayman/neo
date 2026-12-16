#pragma once

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct NeoDynoCtx NeoDynoCtx;

typedef enum NeoDynoUnaryOp {
    NEO_DYNO_UNARY_BIT_NOT = 0,
    NEO_DYNO_UNARY_LOG_NOT = 1,
    NEO_DYNO_UNARY_RED_AND = 2,
    NEO_DYNO_UNARY_RED_OR = 3,
    NEO_DYNO_UNARY_RED_XOR = 4,
} NeoDynoUnaryOp;

typedef enum NeoDynoBinaryOp {
    NEO_DYNO_BIN_BIT_AND = 0,
    NEO_DYNO_BIN_BIT_OR = 1,
    NEO_DYNO_BIN_BIT_XOR = 2,
    NEO_DYNO_BIN_ADD = 3,
    NEO_DYNO_BIN_SUB = 4,
    NEO_DYNO_BIN_MUL = 5,
    NEO_DYNO_BIN_UDIV = 6,
    NEO_DYNO_BIN_UMOD = 7,
    NEO_DYNO_BIN_SHL = 8,
    NEO_DYNO_BIN_LSHR = 9,
    NEO_DYNO_BIN_ASHR = 10,
    NEO_DYNO_BIN_EQ = 11,
    NEO_DYNO_BIN_NEQ = 12,
    NEO_DYNO_BIN_ULT = 13,
    NEO_DYNO_BIN_ULE = 14,
    NEO_DYNO_BIN_UGT = 15,
    NEO_DYNO_BIN_UGE = 16,
    NEO_DYNO_BIN_SLT = 17,
    NEO_DYNO_BIN_SLE = 18,
    NEO_DYNO_BIN_SGT = 19,
    NEO_DYNO_BIN_SGE = 20,
} NeoDynoBinaryOp;

typedef enum NeoDynoSensMode {
    NEO_DYNO_SENS_POSEDGE = 0,
    NEO_DYNO_SENS_NEGEDGE = 1,
} NeoDynoSensMode;

NeoDynoCtx *neo_dyno_ctx_new(void);
void neo_dyno_ctx_free(NeoDynoCtx *ctx);

/* Returns last error message (borrowed from ctx), or NULL if none. */
const char *neo_dyno_last_error(const NeoDynoCtx *ctx);

/* Builds a module and sets insert point to its block end. Returns UINT32_MAX on error. */
uint32_t neo_dyno_build_module(
    NeoDynoCtx *ctx,
    const char *name_ptr,
    size_t name_len,
    const char *file_ptr,
    size_t file_len,
    uint32_t line,
    uint32_t col);

/* Sets insert point to the end of a module's top-level block. */
int neo_dyno_set_insert_module_end(NeoDynoCtx *ctx, uint32_t mod_handle);

/* Builds an input or output port register inside the current module. */
uint32_t neo_dyno_build_port(
    NeoDynoCtx *ctx,
    uint32_t mod_handle,
    int is_output,
    uint32_t width,
    const char *name_ptr,
    size_t name_len);

/* Builds an internal REGISTER_DEF inside the current module. */
uint32_t neo_dyno_build_register(
    NeoDynoCtx *ctx,
    uint32_t width,
    const char *name_ptr,
    size_t name_len);

/* Builds a TRIGGER_DEF inside the current module. */
uint32_t neo_dyno_build_trigger(
    NeoDynoCtx *ctx,
    const uint32_t *reg_handles,
    const uint8_t *sens_modes,
    size_t count);

/* Builds an INSTANCE inside the current module. */
int neo_dyno_build_instance(
    NeoDynoCtx *ctx,
    uint32_t child_mod_handle,
    const uint32_t *port_reg_handles,
    size_t port_count,
    const char *name_ptr,
    size_t name_len);

/* Builds a COMB_PROCESS_DEF and moves insert point to its block end. */
int neo_dyno_begin_comb_process(NeoDynoCtx *ctx);

/* Builds a SEQ_PROCESS_DEF bound to trig_handle and moves insert point to its block end. */
int neo_dyno_begin_seq_process(NeoDynoCtx *ctx, uint32_t trig_handle);

/* Creates a two-state ConstantRef from an MSB-first '0'/'1' bit string. */
uint32_t neo_dyno_const_from_bits(
    NeoDynoCtx *ctx,
    const char *bits_ptr,
    size_t width);

/* Creates an unsigned ConstantRef of `width` bits from `val`. */
uint32_t neo_dyno_const_u64(NeoDynoCtx *ctx, uint64_t val, uint32_t width);

/* Emits a LOAD (whole or bit-sliced at offset `lo`) from a register. */
uint32_t neo_dyno_build_load(
    NeoDynoCtx *ctx,
    uint32_t reg_handle,
    uint32_t width,
    uint32_t lo);

/* Emits a STORE or STORE_DEFER (whole or bit-sliced at offset `lo`) to a register. */
int neo_dyno_build_store(
    NeoDynoCtx *ctx,
    uint32_t reg_handle,
    uint32_t val_handle,
    int is_defer,
    uint32_t lo);

uint32_t neo_dyno_build_unary(NeoDynoCtx *ctx, uint32_t op, uint32_t operand_handle);
uint32_t neo_dyno_build_binary(
    NeoDynoCtx *ctx,
    uint32_t op,
    uint32_t lhs_handle,
    uint32_t rhs_handle);

uint32_t neo_dyno_build_splice(
    NeoDynoCtx *ctx,
    uint32_t operand_handle,
    uint32_t len,
    uint32_t lo);

uint32_t neo_dyno_build_concat(
    NeoDynoCtx *ctx,
    const uint32_t *val_handles,
    size_t count);

uint32_t neo_dyno_build_repeat(
    NeoDynoCtx *ctx,
    uint32_t operand_handle,
    uint32_t count);

uint32_t neo_dyno_build_zext(NeoDynoCtx *ctx, uint32_t operand_handle, uint32_t width);
uint32_t neo_dyno_build_sext(NeoDynoCtx *ctx, uint32_t operand_handle, uint32_t width);

uint32_t neo_dyno_build_mux(
    NeoDynoCtx *ctx,
    uint32_t cond_handle,
    uint32_t then_handle,
    uint32_t else_handle);

/* Control flow builders using HWInstrBuilderStack. */
uint32_t neo_dyno_begin_if(NeoDynoCtx *ctx, uint32_t cond_handle, int has_else);
int neo_dyno_if_else(NeoDynoCtx *ctx, uint32_t if_handle);
int neo_dyno_end_if(NeoDynoCtx *ctx);

uint32_t neo_dyno_begin_switch(NeoDynoCtx *ctx, uint32_t cond_handle);
int neo_dyno_begin_case(
    NeoDynoCtx *ctx,
    uint32_t switch_handle,
    const uint32_t *label_handles,
    size_t label_count);
int neo_dyno_end_case(NeoDynoCtx *ctx);
int neo_dyno_begin_case_default(NeoDynoCtx *ctx, uint32_t switch_handle);
int neo_dyno_end_switch(NeoDynoCtx *ctx);

/* Configures or clears active source location attached to emitted Dyno instructions. */
void neo_dyno_set_src_loc(
    NeoDynoCtx *ctx,
    const char *file_ptr,
    size_t file_len,
    uint32_t line,
    uint32_t col);
void neo_dyno_clear_src_loc(NeoDynoCtx *ctx);

/* Runs Dyno's CheckPass on all active modules in ctx. Returns 0 on success, non-zero on error. */
int neo_dyno_check(NeoDynoCtx *ctx);

/* Prints the entire Dyno context using HWCtxPrinter. Free result with neo_dyno_free_string. */
char *neo_dyno_print(NeoDynoCtx *ctx, size_t *out_len);

/* Parses textual Dyno-IR with HWParser and runs CheckPass. Returns 0 on success.
   On error, writes a malloc'd message into *err_out (free with neo_dyno_free_string). */
int neo_dyno_verify_parse_text(const char *text_ptr, size_t text_len, char **err_out);

void neo_dyno_free_string(char *ptr);

#ifdef __cplusplus
}
#endif
