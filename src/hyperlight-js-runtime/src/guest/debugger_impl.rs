//! QuickJS adapter over the guest debugger state machine.

use core::ffi::{c_int, c_void};
use core::ptr::{self, NonNull};

use rquickjs::{qjs, Context, Ctx};

use super::dap;
use crate::inspection::{set_trace_hook, trace_atom_text, TraceGate};

pub(super) fn install_trace(ctx: &Context) {
    ctx.with(|ctx| {
        // SAFETY: the hook refers only to static Rust state and is installed
        // while the context is locked, before application code is parsed.
        unsafe {
            set_trace_hook(&ctx, Some(trace), ptr::null_mut(), true);
        }
    });
}

static TRACE_GATE: TraceGate = TraceGate::new();

unsafe extern "C" fn trace(
    ctx: *mut qjs::JSContext,
    filename: qjs::JSAtom,
    funcname: qjs::JSAtom,
    line: c_int,
    col: c_int,
    flags: c_int,
    _: *mut c_void,
) -> c_int {
    // Do not use the safe rquickjs trace registration here: it invokes a stored
    // FnMut, which nested eval would reborrow before the closure could opt out.
    let Some(_trace) = TRACE_GATE.enter() else {
        return 0;
    };
    // SAFETY: QuickJS keeps the context alive and the runtime is already locked
    // for the duration of this call. No borrowed context escapes this callback.
    let ctx = unsafe { Ctx::from_raw(NonNull::new_unchecked(ctx)) };
    if unsafe { qjs::JS_HasException(ctx.as_raw().as_ptr()) } {
        return 0;
    }
    let Ok(filename) = trace_atom_text(&ctx, filename) else {
        return 0;
    };
    let Ok(funcname) = trace_atom_text(&ctx, funcname) else {
        return 0;
    };
    dap::on_trace_event(ctx, &filename, &funcname, line, col, flags);
    0
}

pub fn enable_debugger(stop_on_entry: bool) {
    dap::enable(stop_on_entry);
}

pub fn reset_debugger_state() {
    dap::reset();
}
