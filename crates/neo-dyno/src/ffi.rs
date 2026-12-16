use std::ffi::CStr;
use std::os::raw::{c_char, c_int};
use std::ptr;

use crate::DynoError;

#[repr(C)]
struct NeoDynoCtx {
    _private: [u8; 0],
}

const INVALID_HANDLE: u32 = u32::MAX;

#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FfiUnaryOp {
    BitNot = 0,
    LogNot = 1,
    RedAnd = 2,
    RedOr = 3,
    RedXor = 4,
}

#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FfiBinaryOp {
    BitAnd = 0,
    BitOr = 1,
    BitXor = 2,
    Add = 3,
    Sub = 4,
    Mul = 5,
    UDiv = 6,
    UMod = 7,
    Shl = 8,
    LShr = 9,
    AShr = 10,
    Eq = 11,
    Neq = 12,
    ULt = 13,
    ULte = 14,
    UGt = 15,
    UGte = 16,
    SLt = 17,
    SLte = 18,
    SGt = 19,
    SGte = 20,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FfiSensMode {
    Posedge = 0,
    Negedge = 1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ModHandle(u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct RegHandle(u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct TrigHandle(u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ValHandle(u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct IfHandle(u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct SwitchHandle(u32);

unsafe extern "C" {
    fn neo_dyno_ctx_new() -> *mut NeoDynoCtx;
    fn neo_dyno_ctx_free(ctx: *mut NeoDynoCtx);
    fn neo_dyno_last_error(ctx: *const NeoDynoCtx) -> *const c_char;

    fn neo_dyno_build_module(
        ctx: *mut NeoDynoCtx,
        name_ptr: *const c_char,
        name_len: usize,
        file_ptr: *const c_char,
        file_len: usize,
        line: u32,
        col: u32,
    ) -> u32;

    fn neo_dyno_set_insert_module_end(ctx: *mut NeoDynoCtx, mod_handle: u32) -> c_int;

    fn neo_dyno_build_port(
        ctx: *mut NeoDynoCtx,
        mod_handle: u32,
        is_output: c_int,
        width: u32,
        name_ptr: *const c_char,
        name_len: usize,
    ) -> u32;

    fn neo_dyno_build_register(
        ctx: *mut NeoDynoCtx,
        width: u32,
        name_ptr: *const c_char,
        name_len: usize,
    ) -> u32;

    fn neo_dyno_build_trigger(
        ctx: *mut NeoDynoCtx,
        reg_handles: *const u32,
        sens_modes: *const u8,
        count: usize,
    ) -> u32;

    fn neo_dyno_build_instance(
        ctx: *mut NeoDynoCtx,
        child_mod_handle: u32,
        port_reg_handles: *const u32,
        port_count: usize,
        name_ptr: *const c_char,
        name_len: usize,
    ) -> c_int;

    fn neo_dyno_begin_comb_process(ctx: *mut NeoDynoCtx) -> c_int;
    fn neo_dyno_begin_seq_process(ctx: *mut NeoDynoCtx, trig_handle: u32) -> c_int;

    fn neo_dyno_const_from_bits(
        ctx: *mut NeoDynoCtx,
        bits_ptr: *const c_char,
        width: usize,
    ) -> u32;
    fn neo_dyno_const_u64(ctx: *mut NeoDynoCtx, val: u64, width: u32) -> u32;

    fn neo_dyno_build_load(
        ctx: *mut NeoDynoCtx,
        reg_handle: u32,
        width: u32,
        lo: u32,
    ) -> u32;

    fn neo_dyno_build_store(
        ctx: *mut NeoDynoCtx,
        reg_handle: u32,
        val_handle: u32,
        is_defer: c_int,
        lo: u32,
    ) -> c_int;

    fn neo_dyno_build_unary(ctx: *mut NeoDynoCtx, op: u32, operand_handle: u32) -> u32;
    fn neo_dyno_build_binary(
        ctx: *mut NeoDynoCtx,
        op: u32,
        lhs_handle: u32,
        rhs_handle: u32,
    ) -> u32;

    fn neo_dyno_build_splice(
        ctx: *mut NeoDynoCtx,
        operand_handle: u32,
        len: u32,
        lo: u32,
    ) -> u32;

    fn neo_dyno_build_concat(
        ctx: *mut NeoDynoCtx,
        val_handles: *const u32,
        count: usize,
    ) -> u32;

    fn neo_dyno_build_repeat(
        ctx: *mut NeoDynoCtx,
        operand_handle: u32,
        count: u32,
    ) -> u32;

    fn neo_dyno_build_zext(ctx: *mut NeoDynoCtx, operand_handle: u32, width: u32) -> u32;
    fn neo_dyno_build_sext(ctx: *mut NeoDynoCtx, operand_handle: u32, width: u32) -> u32;

    fn neo_dyno_build_mux(
        ctx: *mut NeoDynoCtx,
        cond_handle: u32,
        then_handle: u32,
        else_handle: u32,
    ) -> u32;

    fn neo_dyno_begin_if(ctx: *mut NeoDynoCtx, cond_handle: u32, has_else: c_int) -> u32;
    fn neo_dyno_if_else(ctx: *mut NeoDynoCtx, if_handle: u32) -> c_int;
    fn neo_dyno_end_if(ctx: *mut NeoDynoCtx) -> c_int;

    fn neo_dyno_begin_switch(ctx: *mut NeoDynoCtx, cond_handle: u32) -> u32;
    fn neo_dyno_begin_case(
        ctx: *mut NeoDynoCtx,
        switch_handle: u32,
        label_handles: *const u32,
        label_count: usize,
    ) -> c_int;
    fn neo_dyno_end_case(ctx: *mut NeoDynoCtx) -> c_int;
    fn neo_dyno_begin_case_default(ctx: *mut NeoDynoCtx, switch_handle: u32) -> c_int;
    fn neo_dyno_end_switch(ctx: *mut NeoDynoCtx) -> c_int;

    fn neo_dyno_set_src_loc(
        ctx: *mut NeoDynoCtx,
        file_ptr: *const c_char,
        file_len: usize,
        line: u32,
        col: u32,
    );
    fn neo_dyno_clear_src_loc(ctx: *mut NeoDynoCtx);

    fn neo_dyno_check(ctx: *mut NeoDynoCtx) -> c_int;
    fn neo_dyno_print(ctx: *mut NeoDynoCtx, out_len: *mut usize) -> *mut c_char;

    #[cfg(test)]
    fn neo_dyno_verify_parse_text(
        text_ptr: *const c_char,
        text_len: usize,
        err_out: *mut *mut c_char,
    ) -> c_int;

    fn neo_dyno_free_string(ptr: *mut c_char);
}

pub(crate) struct DynoBuilder {
    ctx: *mut NeoDynoCtx,
}

impl Drop for DynoBuilder {
    fn drop(&mut self) {
        if !self.ctx.is_null() {
            unsafe { neo_dyno_ctx_free(self.ctx) };
            self.ctx = ptr::null_mut();
        }
    }
}

impl DynoBuilder {
    pub(crate) fn new() -> Result<Self, DynoError> {
        let ctx = unsafe { neo_dyno_ctx_new() };
        if ctx.is_null() {
            return Err(DynoError::InvalidIr(
                "failed to allocate Dyno C++ context".to_string(),
            ));
        }
        Ok(Self { ctx })
    }

    fn last_error(&self, fallback: &str) -> DynoError {
        let ptr = unsafe { neo_dyno_last_error(self.ctx) };
        if ptr.is_null() {
            DynoError::InvalidIr(fallback.to_string())
        } else {
            let msg = unsafe { CStr::from_ptr(ptr) }
                .to_string_lossy()
                .into_owned();
            DynoError::InvalidIr(msg)
        }
    }

    fn check_handle(&self, raw: u32, ctx_msg: &str) -> Result<u32, DynoError> {
        if raw == INVALID_HANDLE {
            Err(self.last_error(ctx_msg))
        } else {
            Ok(raw)
        }
    }

    fn check_status(&self, status: c_int, ctx_msg: &str) -> Result<(), DynoError> {
        if status == 0 {
            Ok(())
        } else {
            Err(self.last_error(ctx_msg))
        }
    }

    pub(crate) fn build_module(
        &mut self,
        name: &str,
        loc: Option<(&str, u32, u32)>,
    ) -> Result<ModHandle, DynoError> {
        let (file_ptr, file_len, line, col) = match loc {
            Some((f, l, c)) => (f.as_ptr().cast::<c_char>(), f.len(), l, c),
            None => (ptr::null(), 0, 0, 0),
        };
        let raw = unsafe {
            neo_dyno_build_module(
                self.ctx,
                name.as_ptr().cast::<c_char>(),
                name.len(),
                file_ptr,
                file_len,
                line,
                col,
            )
        };
        self.check_handle(raw, "buildModule failed").map(ModHandle)
    }

    pub(crate) fn set_insert_module_end(&mut self, mod_h: ModHandle) -> Result<(), DynoError> {
        let rc = unsafe { neo_dyno_set_insert_module_end(self.ctx, mod_h.0) };
        self.check_status(rc, "setInsertModuleEnd failed")
    }

    pub(crate) fn set_src_loc(&mut self, loc: Option<(&str, u32, u32)>) {
        match loc {
            Some((f, l, c)) => unsafe {
                neo_dyno_set_src_loc(self.ctx, f.as_ptr().cast::<c_char>(), f.len(), l, c);
            },
            None => unsafe {
                neo_dyno_clear_src_loc(self.ctx);
            },
        }
    }

    pub(crate) fn clear_src_loc(&mut self) {
        unsafe { neo_dyno_clear_src_loc(self.ctx) };
    }

    pub(crate) fn build_port(
        &mut self,
        mod_h: ModHandle,
        is_output: bool,
        width: u32,
        name: &str,
    ) -> Result<RegHandle, DynoError> {
        let raw = unsafe {
            neo_dyno_build_port(
                self.ctx,
                mod_h.0,
                c_int::from(is_output),
                width,
                name.as_ptr().cast::<c_char>(),
                name.len(),
            )
        };
        self.check_handle(raw, "buildPort failed").map(RegHandle)
    }

    pub(crate) fn build_register(
        &mut self,
        width: u32,
        name: Option<&str>,
    ) -> Result<RegHandle, DynoError> {
        let (ptr, len) = match name {
            Some(n) => (n.as_ptr().cast::<c_char>(), n.len()),
            None => (ptr::null(), 0),
        };
        let raw = unsafe { neo_dyno_build_register(self.ctx, width, ptr, len) };
        self.check_handle(raw, "buildRegister failed")
            .map(RegHandle)
    }

    pub(crate) fn build_trigger(
        &mut self,
        entries: &[(RegHandle, FfiSensMode)],
    ) -> Result<TrigHandle, DynoError> {
        let regs: Vec<u32> = entries.iter().map(|(r, _)| r.0).collect();
        let modes: Vec<u8> = entries.iter().map(|(_, m)| *m as u8).collect();
        let raw = unsafe {
            neo_dyno_build_trigger(self.ctx, regs.as_ptr(), modes.as_ptr(), entries.len())
        };
        self.check_handle(raw, "buildTrigger failed")
            .map(TrigHandle)
    }

    pub(crate) fn build_instance(
        &mut self,
        child_mod: ModHandle,
        port_regs: &[RegHandle],
        name: &str,
    ) -> Result<(), DynoError> {
        let raw_regs: Vec<u32> = port_regs.iter().map(|r| r.0).collect();
        let rc = unsafe {
            neo_dyno_build_instance(
                self.ctx,
                child_mod.0,
                raw_regs.as_ptr(),
                raw_regs.len(),
                name.as_ptr().cast::<c_char>(),
                name.len(),
            )
        };
        self.check_status(rc, "buildInstance failed")
    }

    pub(crate) fn begin_comb_process(&mut self) -> Result<(), DynoError> {
        let rc = unsafe { neo_dyno_begin_comb_process(self.ctx) };
        self.check_status(rc, "beginCombProcess failed")
    }

    pub(crate) fn begin_seq_process(&mut self, trig: TrigHandle) -> Result<(), DynoError> {
        let rc = unsafe { neo_dyno_begin_seq_process(self.ctx, trig.0) };
        self.check_status(rc, "beginSeqProcess failed")
    }

    pub(crate) fn const_from_bits(&mut self, bits: &str) -> Result<ValHandle, DynoError> {
        let raw = unsafe {
            neo_dyno_const_from_bits(self.ctx, bits.as_ptr().cast::<c_char>(), bits.len())
        };
        self.check_handle(raw, "constFromBits failed")
            .map(ValHandle)
    }

    pub(crate) fn const_u64(&mut self, val: u64, width: u32) -> Result<ValHandle, DynoError> {
        let raw = unsafe { neo_dyno_const_u64(self.ctx, val, width) };
        self.check_handle(raw, "constU64 failed").map(ValHandle)
    }

    pub(crate) fn build_load(
        &mut self,
        reg: RegHandle,
        width: u32,
        lo: u32,
    ) -> Result<ValHandle, DynoError> {
        let raw = unsafe { neo_dyno_build_load(self.ctx, reg.0, width, lo) };
        self.check_handle(raw, "buildLoad failed").map(ValHandle)
    }

    pub(crate) fn build_store(
        &mut self,
        reg: RegHandle,
        val: ValHandle,
        is_defer: bool,
        lo: u32,
    ) -> Result<(), DynoError> {
        let rc = unsafe {
            neo_dyno_build_store(self.ctx, reg.0, val.0, c_int::from(is_defer), lo)
        };
        self.check_status(rc, "buildStore failed")
    }

    pub(crate) fn build_unary(
        &mut self,
        op: FfiUnaryOp,
        operand: ValHandle,
    ) -> Result<ValHandle, DynoError> {
        let raw = unsafe { neo_dyno_build_unary(self.ctx, op as u32, operand.0) };
        self.check_handle(raw, "buildUnary failed").map(ValHandle)
    }

    pub(crate) fn build_binary(
        &mut self,
        op: FfiBinaryOp,
        lhs: ValHandle,
        rhs: ValHandle,
    ) -> Result<ValHandle, DynoError> {
        let raw = unsafe { neo_dyno_build_binary(self.ctx, op as u32, lhs.0, rhs.0) };
        self.check_handle(raw, "buildBinary failed").map(ValHandle)
    }

    pub(crate) fn build_splice(
        &mut self,
        operand: ValHandle,
        len: u32,
        lo: u32,
    ) -> Result<ValHandle, DynoError> {
        let raw = unsafe { neo_dyno_build_splice(self.ctx, operand.0, len, lo) };
        self.check_handle(raw, "buildSplice failed").map(ValHandle)
    }

    pub(crate) fn build_concat(&mut self, vals: &[ValHandle]) -> Result<ValHandle, DynoError> {
        let raw_vals: Vec<u32> = vals.iter().map(|v| v.0).collect();
        let raw = unsafe { neo_dyno_build_concat(self.ctx, raw_vals.as_ptr(), raw_vals.len()) };
        self.check_handle(raw, "buildConcat failed").map(ValHandle)
    }

    pub(crate) fn build_repeat(
        &mut self,
        operand: ValHandle,
        count: u32,
    ) -> Result<ValHandle, DynoError> {
        let raw = unsafe { neo_dyno_build_repeat(self.ctx, operand.0, count) };
        self.check_handle(raw, "buildRepeat failed").map(ValHandle)
    }

    pub(crate) fn build_zext(
        &mut self,
        operand: ValHandle,
        width: u32,
    ) -> Result<ValHandle, DynoError> {
        let raw = unsafe { neo_dyno_build_zext(self.ctx, operand.0, width) };
        self.check_handle(raw, "buildZExt failed").map(ValHandle)
    }

    pub(crate) fn build_sext(
        &mut self,
        operand: ValHandle,
        width: u32,
    ) -> Result<ValHandle, DynoError> {
        let raw = unsafe { neo_dyno_build_sext(self.ctx, operand.0, width) };
        self.check_handle(raw, "buildSExt failed").map(ValHandle)
    }

    pub(crate) fn build_mux(
        &mut self,
        cond: ValHandle,
        then_v: ValHandle,
        else_v: ValHandle,
    ) -> Result<ValHandle, DynoError> {
        let raw = unsafe { neo_dyno_build_mux(self.ctx, cond.0, then_v.0, else_v.0) };
        self.check_handle(raw, "buildMux failed").map(ValHandle)
    }

    pub(crate) fn begin_if(
        &mut self,
        cond: ValHandle,
        has_else: bool,
    ) -> Result<IfHandle, DynoError> {
        let raw = unsafe { neo_dyno_begin_if(self.ctx, cond.0, c_int::from(has_else)) };
        self.check_handle(raw, "beginIf failed").map(IfHandle)
    }

    pub(crate) fn if_else(&mut self, if_h: IfHandle) -> Result<(), DynoError> {
        let rc = unsafe { neo_dyno_if_else(self.ctx, if_h.0) };
        self.check_status(rc, "ifElse failed")
    }

    pub(crate) fn end_if(&mut self) -> Result<(), DynoError> {
        let rc = unsafe { neo_dyno_end_if(self.ctx) };
        self.check_status(rc, "endIf failed")
    }

    pub(crate) fn begin_switch(&mut self, cond: ValHandle) -> Result<SwitchHandle, DynoError> {
        let raw = unsafe { neo_dyno_begin_switch(self.ctx, cond.0) };
        self.check_handle(raw, "beginSwitch failed")
            .map(SwitchHandle)
    }

    pub(crate) fn begin_case(
        &mut self,
        sw: SwitchHandle,
        labels: &[ValHandle],
    ) -> Result<(), DynoError> {
        let raw_labels: Vec<u32> = labels.iter().map(|v| v.0).collect();
        let rc = unsafe {
            neo_dyno_begin_case(self.ctx, sw.0, raw_labels.as_ptr(), raw_labels.len())
        };
        self.check_status(rc, "beginCase failed")
    }

    pub(crate) fn end_case(&mut self) -> Result<(), DynoError> {
        let rc = unsafe { neo_dyno_end_case(self.ctx) };
        self.check_status(rc, "endCase failed")
    }

    pub(crate) fn begin_case_default(&mut self, sw: SwitchHandle) -> Result<(), DynoError> {
        let rc = unsafe { neo_dyno_begin_case_default(self.ctx, sw.0) };
        self.check_status(rc, "beginCaseDefault failed")
    }

    pub(crate) fn end_switch(&mut self) -> Result<(), DynoError> {
        let rc = unsafe { neo_dyno_end_switch(self.ctx) };
        self.check_status(rc, "endSwitch failed")
    }

    pub(crate) fn check(&mut self) -> Result<(), DynoError> {
        let rc = unsafe { neo_dyno_check(self.ctx) };
        self.check_status(rc, "Dyno CheckPass failed")
    }

    pub(crate) fn print(&mut self) -> Result<String, DynoError> {
        let mut len: usize = 0;
        let ptr = unsafe { neo_dyno_print(self.ctx, &mut len) };
        if ptr.is_null() {
            return Err(self.last_error("HWCtxPrinter failed"));
        }
        let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) };
        let res = std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|e| DynoError::InvalidIr(format!("non-UTF-8 Dyno printer output: {e}")));
        unsafe { neo_dyno_free_string(ptr) };
        res
    }
}

/// Parses textual Dyno-IR with Dyno's real `HWParser`, rebuilds module caches, and runs `CheckPass`.
#[cfg(test)]
pub(crate) fn verify_parse_dyno(text: &str) -> Result<(), String> {
    let mut err_ptr: *mut c_char = ptr::null_mut();
    let rc = unsafe {
        neo_dyno_verify_parse_text(text.as_ptr().cast::<c_char>(), text.len(), &mut err_ptr)
    };
    if rc == 0 {
        if !err_ptr.is_null() {
            unsafe { neo_dyno_free_string(err_ptr) };
        }
        Ok(())
    } else if !err_ptr.is_null() {
        let msg = unsafe { CStr::from_ptr(err_ptr) }
            .to_string_lossy()
            .into_owned();
        unsafe { neo_dyno_free_string(err_ptr) };
        Err(msg)
    } else {
        Err("Dyno HWParser/CheckPass verification failed".to_string())
    }
}

#[cfg(test)]
mod ffi_tests {
    use super::*;

    #[test]
    fn c_abi_guards_invalid_pointers_empty_triggers_and_port_insert_order() {
        unsafe {
            let ctx = neo_dyno_ctx_new();
            assert!(!ctx.is_null());

            // (1) Null module name with non-zero length returns INVALID_HANDLE and error string.
            let bad_mod = neo_dyno_build_module(ctx, ptr::null(), 4, ptr::null(), 0, 0, 0);
            assert_eq!(bad_mod, INVALID_HANDLE);
            assert!(!neo_dyno_last_error(ctx).is_null());

            // Null file pointer with non-zero length also rejected cleanly.
            let mname = b"TestMod";
            let bad_file = neo_dyno_build_module(
                ctx,
                mname.as_ptr().cast::<c_char>(),
                mname.len(),
                ptr::null(),
                3,
                1,
                1,
            );
            assert_eq!(bad_file, INVALID_HANDLE);

            // Build a valid module for subsequent checks.
            let mod_h = neo_dyno_build_module(
                ctx,
                mname.as_ptr().cast::<c_char>(),
                mname.len(),
                ptr::null(),
                0,
                0,
                0,
            );
            assert_ne!(mod_h, INVALID_HANDLE);

            // (2) Empty trigger and null trigger pointer both fail cleanly.
            assert_eq!(
                neo_dyno_build_trigger(ctx, ptr::null(), ptr::null(), 0),
                INVALID_HANDLE
            );
            assert_eq!(
                neo_dyno_build_trigger(ctx, ptr::null(), ptr::null(), 1),
                INVALID_HANDLE
            );

            // (3) Null pointers with non-zero counts/widths return error codes cleanly.
            assert_eq!(neo_dyno_const_from_bits(ctx, ptr::null(), 4), INVALID_HANDLE);
            assert_eq!(neo_dyno_build_concat(ctx, ptr::null(), 2), INVALID_HANDLE);
            assert_ne!(
                neo_dyno_build_instance(ctx, mod_h, ptr::null(), 1, ptr::null(), 0),
                0
            );
            assert_eq!(
                neo_dyno_build_port(ctx, mod_h, 0, 1, ptr::null(), 2),
                INVALID_HANDLE
            );
            assert_eq!(neo_dyno_build_register(ctx, 8, ptr::null(), 2), INVALID_HANDLE);

            let cond_h = neo_dyno_const_u64(ctx, 0, 2);
            assert_ne!(cond_h, INVALID_HANDLE);
            let sw_h = neo_dyno_begin_switch(ctx, cond_h);
            assert_ne!(sw_h, INVALID_HANDLE);
            assert_ne!(neo_dyno_begin_case(ctx, sw_h, ptr::null(), 1), 0);
            assert_eq!(neo_dyno_end_switch(ctx), 0);
            assert_eq!(neo_dyno_set_insert_module_end(ctx, mod_h), 0);

            let mut err_ptr: *mut c_char = ptr::null_mut();
            assert_ne!(neo_dyno_verify_parse_text(ptr::null(), 4, &mut err_ptr), 0);
            assert!(!err_ptr.is_null());
            neo_dyno_free_string(err_ptr);

            // (nullptr, 0) parses cleanly as empty Dyno text.
            let mut empty_err: *mut c_char = ptr::null_mut();
            assert_eq!(neo_dyno_verify_parse_text(ptr::null(), 0, &mut empty_err), 0);
            assert!(empty_err.is_null());

            // (4) Calling neo_dyno_build_port AFTER neo_dyno_build_register places port before
            // internal registers and preserves insert point so neo_dyno_check passes.
            let mname2 = b"PortOrderMod";
            let mod_h2 = neo_dyno_build_module(
                ctx,
                mname2.as_ptr().cast::<c_char>(),
                mname2.len(),
                ptr::null(),
                0,
                0,
                0,
            );
            assert_ne!(mod_h2, INVALID_HANDLE);

            let clk_name = b"clk";
            let clk_h = neo_dyno_build_port(
                ctx,
                mod_h2,
                0,
                1,
                clk_name.as_ptr().cast::<c_char>(),
                clk_name.len(),
            );
            assert_ne!(clk_h, INVALID_HANDLE);

            let reg_name = b"r_internal";
            let reg_h = neo_dyno_build_register(
                ctx,
                8,
                reg_name.as_ptr().cast::<c_char>(),
                reg_name.len(),
            );
            assert_ne!(reg_h, INVALID_HANDLE);

            let out_name = b"late_out";
            let out_h = neo_dyno_build_port(
                ctx,
                mod_h2,
                1,
                8,
                out_name.as_ptr().cast::<c_char>(),
                out_name.len(),
            );
            assert_ne!(out_h, INVALID_HANDLE);

            assert_eq!(neo_dyno_check(ctx), 0);
            let mut printed_len: usize = 0;
            let printed_ptr = neo_dyno_print(ctx, &mut printed_len);
            assert!(!printed_ptr.is_null());
            let printed = std::str::from_utf8(std::slice::from_raw_parts(
                printed_ptr.cast::<u8>(),
                printed_len,
            ))
            .unwrap()
            .to_owned();
            neo_dyno_free_string(printed_ptr);

            let mod2_start = printed.find("MODULE_DEF %PortOrderMod").unwrap();
            let mod2_str = &printed[mod2_start..];
            let out_pos = mod2_str.find("OUTPUT_REGISTER_DEF").unwrap();
            let reg_pos = mod2_str.find("\n  REGISTER_DEF ").unwrap();
            assert!(
                out_pos < reg_pos,
                "expected port before internal register:\n{mod2_str}"
            );

            // Invalid Dyno text triggers report_fatal_error; verify subsequent valid parse still succeeds.
            let bad_text = b"NOT_VALID_DYNO_IR";
            let mut parse_err: *mut c_char = ptr::null_mut();
            assert_ne!(
                neo_dyno_verify_parse_text(
                    bad_text.as_ptr().cast::<c_char>(),
                    bad_text.len(),
                    &mut parse_err
                ),
                0
            );
            assert!(!parse_err.is_null());
            neo_dyno_free_string(parse_err);
            assert_eq!(verify_parse_dyno(&printed), Ok(()));

            neo_dyno_ctx_free(ctx);
        }
    }
}
