/*
Copyright 2026 The Hyperlight Authors.

Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at

    http://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
*/

//! Pause-scoped QuickJS inspection. Only explicit evaluation may run user code.

use alloc::ffi::CString;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::Cell;
use core::ffi::{c_char, c_int, c_void, CStr};
use core::mem::MaybeUninit;
use core::ptr;
use core::sync::atomic::{AtomicBool, Ordering};

use hyperlight_js_common::debug_wire::{
    DebugInspection, DebugInspectionResult, DebugValue, DebugVariableTarget,
};
use rquickjs::{qjs, Ctx, Type, Value};

const MAX_PAGE: u32 = 64;
const MAX_ROOTS: usize = 512;
const MAX_TEXT: usize = 512;
const MAX_EXPRESSION_BYTES: usize = 16 * 1024;
const EVAL_INTERRUPT_POLLS: u32 = 100;

/// Enter before touching debugger state (or constructing other Rust callback
/// state) in the raw trace callback. Eval can trigger the callback recursively.
pub(super) struct TraceGate(AtomicBool);

impl TraceGate {
    pub(super) const fn new() -> Self {
        Self(AtomicBool::new(false))
    }

    pub(super) fn enter(&self) -> Option<TraceGuard<'_>> {
        if self.0.swap(true, Ordering::Acquire) {
            None
        } else {
            Some(TraceGuard(self))
        }
    }
}

pub(super) struct TraceGuard<'a>(&'a TraceGate);

impl Drop for TraceGuard<'_> {
    fn drop(&mut self) {
        self.0 .0.store(false, Ordering::Release);
    }
}

pub(super) struct PausedInspection<'js> {
    ctx: Ctx<'js>,
    objects: Vec<Value<'js>>,
    browsable_classes: Option<[qjs::JSClassID; 2]>,
}

impl<'js> PausedInspection<'js> {
    pub(super) fn new(ctx: Ctx<'js>) -> Self {
        Self {
            ctx,
            objects: Vec::new(),
            browsable_classes: None,
        }
    }

    pub(super) fn handle(&mut self, request: DebugInspection) -> DebugInspectionResult {
        // The engine aborts a trace if it returns with a pending exception. Do
        // not run an inspection over an exception owned by the application.
        if unsafe { qjs::JS_HasException(self.ctx.as_raw().as_ptr()) } {
            return DebugInspectionResult::Error("QuickJS already has a pending exception".into());
        }
        let result = match request {
            DebugInspection::Variables {
                target,
                start,
                count,
            } => {
                let count = count.unwrap_or(MAX_PAGE).min(MAX_PAGE) as usize;
                let start = start as usize;
                match target {
                    DebugVariableTarget::Locals(frame) => {
                        self.frame_variables(frame, false, start, count)
                    }
                    DebugVariableTarget::Closure(frame) => {
                        self.frame_variables(frame, true, start, count)
                    }
                    DebugVariableTarget::Object(token) => self.properties(token, start, count),
                }
                .map(DebugInspectionResult::Variables)
            }
            DebugInspection::Evaluate { frame, expression } => self
                .evaluate(frame, expression)
                .map(DebugInspectionResult::Evaluated),
        };
        result.unwrap_or_else(DebugInspectionResult::Error)
    }

    fn frame_level(&self, frame: u32) -> Result<c_int, String> {
        match c_int::try_from(frame) {
            Ok(level) if level < stack_depth(&self.ctx) => Ok(level),
            _ => Err(format!("Invalid paused stack frame {frame}")),
        }
    }

    fn frame_variables(
        &mut self,
        frame: u32,
        closure: bool,
        start: usize,
        count: usize,
    ) -> Result<Vec<DebugValue>, String> {
        let level = self.frame_level(frame)?;
        if count == 0 {
            return Ok(Vec::new());
        }
        let vars = LocalVariables::read(self.ctx.clone(), level)?;
        let mut result = Vec::new();
        for var in vars
            .entries()
            .iter()
            .filter(|var| var.is_closure == closure)
            .skip(start)
            .take(count)
        {
            // SAFETY: the name and value are owned by `vars`. Duplicate the
            // value before wrapping it, so it may be rooted beyond this list.
            let value = self.dup_value(var.value);
            let name = if var.name.is_null() {
                String::new()
            } else {
                bounded_text(unsafe { CStr::from_ptr(var.name) }.to_bytes())
            };
            result.push(self.describe(name, value)?);
        }
        Ok(result)
    }

    fn properties(
        &mut self,
        token: u32,
        start: usize,
        count: usize,
    ) -> Result<Vec<DebugValue>, String> {
        let object = token
            .checked_sub(1)
            .and_then(|index| self.objects.get(index as usize))
            .cloned()
            .ok_or_else(|| format!("Unknown object token {token} in this pause"))?;
        if count == 0 {
            return Ok(Vec::new());
        }

        // QuickJS has no paged key-enumeration API, but only fetch descriptors
        // and create roots for the requested page. Only vetted classes can
        // enter the root table, so neither enumeration nor descriptor lookup
        // can dispatch to a Proxy trap or native exotic callback.
        let names = PropertyNames::read(self.ctx.clone(), &object)?;
        let mut result = Vec::new();
        for entry in names.entries().iter().skip(start).take(count) {
            let name = atom_text(&self.ctx, entry.atom)?;
            let Some(descriptor) = own_property(&self.ctx, &object, entry.atom)? else {
                continue;
            };
            result.push(if let Some(accessor) = descriptor.accessor() {
                DebugValue {
                    name,
                    value: accessor.into(),
                    type_name: Some("accessor".into()),
                    object: None,
                }
            } else {
                self.describe(name, descriptor.value)?
            });
        }
        Ok(result)
    }

    fn evaluate(&mut self, frame: u32, expression: String) -> Result<DebugValue, String> {
        let level = self.frame_level(frame)?;
        if expression.len() > MAX_EXPRESSION_BYTES {
            return Err(format!(
                "Evaluation source exceeds {MAX_EXPRESSION_BYTES} bytes"
            ));
        }
        let expression = CString::new(expression)
            .map_err(|_| "Evaluation source contains a NUL byte".to_string())?;
        let ctx = self.ctx.as_raw().as_ptr();
        let remaining = Cell::new(EVAL_INTERRUPT_POLLS);
        // Explicit evaluation can run user code and mutate state. QuickJS's
        // interrupt polls bound interpreter work, not time spent in native or
        // host callbacks. The guest owns this runtime and installs no other
        // interrupt handler. The trace entry gate suppresses nested stops.
        let budget = EvalBudget::install(&self.ctx, &remaining);
        let raw = unsafe {
            qjs::JS_EvalInStackFrame(
                ctx,
                level,
                expression.as_ptr(),
                expression.as_bytes().len() as _,
                c"<debugger-eval>".as_ptr(),
            )
        };
        drop(budget);
        if unsafe { qjs::JS_IsException(raw) } {
            let thrown = self.ctx.catch();
            if remaining.get() == 0 {
                return Err("Evaluation exceeded the QuickJS interrupt budget".into());
            }
            return Err(format!(
                "Evaluation threw: {}",
                exception_preview(&self.ctx, &thrown)
            ));
        }
        // SAFETY: the eval API returns an owned value on success.
        self.describe("result".into(), unsafe {
            Value::from_raw(self.ctx.clone(), raw)
        })
    }

    fn dup_value(&self, raw: qjs::JSValue) -> Value<'js> {
        // SAFETY: the borrowed input is from this context; the duplicated
        // reference belongs to the resulting wrapper.
        unsafe {
            Value::from_raw(
                self.ctx.clone(),
                qjs::JS_DupValue(self.ctx.as_raw().as_ptr(), raw),
            )
        }
    }

    fn describe(&mut self, name: String, value: Value<'js>) -> Result<DebugValue, String> {
        let (display, type_name) = preview(&self.ctx, &value)?;
        let object = if value.is_object() && type_name != "proxy" && self.can_browse(&value)? {
            // Compare object identity only, without invoking JS equality/coercion.
            if let Some(index) = self.objects.iter().position(|root| unsafe {
                qjs::JS_VALUE_GET_PTR(root.as_raw()) == qjs::JS_VALUE_GET_PTR(value.as_raw())
            }) {
                Some(index as u32 + 1)
            } else if self.objects.len() < MAX_ROOTS {
                self.objects.push(value);
                Some(self.objects.len() as u32)
            } else {
                None
            }
        } else {
            None
        };
        Ok(DebugValue {
            name,
            value: display,
            type_name: Some(type_name.into()),
            object,
        })
    }

    fn can_browse(&mut self, value: &Value<'js>) -> Result<bool, String> {
        if self.browsable_classes.is_none() {
            let raw = self.ctx.as_raw().as_ptr();
            // These constructors bypass globals, prototypes' setters, and user
            // constructors. Plain objects have no exotic methods; QuickJS's
            // array own-descriptor path only reads its own slots/elements.
            // Do not infer this from user-visible type names or prototypes.
            let class_of = |sample| unsafe {
                if qjs::JS_IsException(sample) {
                    drop(self.ctx.catch());
                    return Err("QuickJS could not determine browsable object classes".to_string());
                }
                let id = qjs::JS_GetClassID(sample);
                qjs::JS_FreeValue(raw, sample);
                Ok(id)
            };
            self.browsable_classes = Some([
                class_of(unsafe { qjs::JS_NewObject(raw) })?,
                class_of(unsafe { qjs::JS_NewArray(raw) })?,
            ]);
        }
        let class = unsafe { qjs::JS_GetClassID(value.as_raw()) };
        Ok(self
            .browsable_classes
            .is_some_and(|ids| ids.contains(&class)))
    }
}

pub(super) fn stack_depth(ctx: &Ctx<'_>) -> c_int {
    unsafe { qjs::JS_GetStackDepth(ctx.as_raw().as_ptr()) }
}

/// # Safety
/// The callback and any data it references must outlive the registration.
/// The context must be runtime-locked, and the callback must not unwind.
pub(super) unsafe fn set_trace_hook(
    ctx: &Ctx<'_>,
    callback: qjs::JSDebugTraceFunc,
    opaque: *mut c_void,
    after_call: bool,
) {
    unsafe {
        qjs::JS_SetDebugTraceHandler(ctx.as_raw().as_ptr(), callback, opaque);
        qjs::JS_SetDebugTraceAfterCall(ctx.as_raw().as_ptr(), callback.is_some() && after_call);
    }
}

struct EvalBudget<'a> {
    runtime: *mut qjs::JSRuntime,
    _remaining: &'a Cell<u32>,
}

impl<'a> EvalBudget<'a> {
    fn install(ctx: &Ctx<'_>, remaining: &'a Cell<u32>) -> Self {
        unsafe extern "C" fn interrupt(_: *mut qjs::JSRuntime, opaque: *mut c_void) -> c_int {
            // SAFETY: `EvalBudget` roots this cell for the callback lifetime;
            // QuickJS invokes the handler on the same thread.
            let remaining = unsafe { &*opaque.cast::<Cell<u32>>() };
            remaining.set(remaining.get().saturating_sub(1));
            c_int::from(remaining.get() == 0)
        }

        let runtime = unsafe { qjs::JS_GetRuntime(ctx.as_raw().as_ptr()) };
        unsafe {
            qjs::JS_SetInterruptHandler(
                runtime,
                Some(interrupt),
                ptr::from_ref(remaining).cast_mut().cast(),
            )
        };
        Self {
            runtime,
            _remaining: remaining,
        }
    }
}

impl Drop for EvalBudget<'_> {
    fn drop(&mut self) {
        unsafe { qjs::JS_SetInterruptHandler(self.runtime, None, ptr::null_mut()) };
    }
}

struct LocalVariables<'js> {
    ctx: Ctx<'js>,
    vars: *mut qjs::JSDebugLocalVar,
    len: c_int,
}

impl<'js> LocalVariables<'js> {
    fn read(ctx: Ctx<'js>, level: c_int) -> Result<Self, String> {
        let (mut vars, mut len) = (ptr::null_mut(), 0);
        if unsafe {
            qjs::JS_GetLocalVariablesAtLevel(ctx.as_raw().as_ptr(), level, &mut vars, &mut len)
        } < 0
        {
            drop(ctx.catch());
            return Err(format!("QuickJS could not read variables in frame {level}"));
        }
        Ok(Self { ctx, vars, len })
    }

    fn entries(&self) -> &[qjs::JSDebugLocalVar] {
        if self.len == 0 {
            &[]
        } else {
            unsafe { core::slice::from_raw_parts(self.vars, self.len as usize) }
        }
    }
}

impl Drop for LocalVariables<'_> {
    fn drop(&mut self) {
        unsafe { qjs::JS_FreeLocalVariables(self.ctx.as_raw().as_ptr(), self.vars, self.len) };
    }
}

#[cfg(test)]
pub(super) fn test_argument(ctx: &Ctx<'_>, level: c_int, name: &str) -> Option<i32> {
    let vars = LocalVariables::read(ctx.clone(), level).ok()?;
    let var = vars.entries().iter().find(|var| {
        var.is_arg
            && !var.name.is_null()
            && unsafe { CStr::from_ptr(var.name) }.to_bytes() == name.as_bytes()
    })?;
    let raw = unsafe { qjs::JS_DupValue(ctx.as_raw().as_ptr(), var.value) };
    unsafe { Value::from_raw(ctx.clone(), raw) }.as_int()
}

struct PropertyNames<'js> {
    ctx: Ctx<'js>,
    names: *mut qjs::JSPropertyEnum,
    len: u32,
}

impl<'js> PropertyNames<'js> {
    fn read(ctx: Ctx<'js>, object: &Value<'js>) -> Result<Self, String> {
        let (mut names, mut len) = (ptr::null_mut(), 0);
        let flags = (qjs::JS_GPN_STRING_MASK | qjs::JS_GPN_SYMBOL_MASK) as c_int;
        if unsafe {
            qjs::JS_GetOwnPropertyNames(
                ctx.as_raw().as_ptr(),
                &mut names,
                &mut len,
                object.as_raw(),
                flags,
            )
        } < 0
        {
            drop(ctx.catch());
            return Err("QuickJS could not enumerate own properties".into());
        }
        Ok(Self { ctx, names, len })
    }

    fn entries(&self) -> &[qjs::JSPropertyEnum] {
        if self.len == 0 {
            &[]
        } else {
            unsafe { core::slice::from_raw_parts(self.names, self.len as usize) }
        }
    }
}

impl Drop for PropertyNames<'_> {
    fn drop(&mut self) {
        unsafe { qjs::JS_FreePropertyEnum(self.ctx.as_raw().as_ptr(), self.names, self.len) };
    }
}

struct OwnProperty<'js> {
    flags: c_int,
    value: Value<'js>,
    getter: Value<'js>,
    setter: Value<'js>,
}

impl OwnProperty<'_> {
    fn accessor(&self) -> Option<&'static str> {
        if self.flags & qjs::JS_PROP_GETSET as c_int == 0 {
            return None;
        }
        Some(
            match (self.getter.is_undefined(), self.setter.is_undefined()) {
                (false, false) => "[Getter/Setter]",
                (false, true) => "[Getter]",
                (true, false) => "[Setter]",
                (true, true) => "[Accessor]",
            },
        )
    }
}

fn own_property<'js>(
    ctx: &Ctx<'js>,
    object: &Value<'js>,
    atom: qjs::JSAtom,
) -> Result<Option<OwnProperty<'js>>, String> {
    // Callers must restrict this to known classes, not merely non-Proxies.
    debug_assert!(!unsafe { qjs::JS_IsProxy(object.as_raw()) });
    let mut desc = MaybeUninit::uninit();
    match unsafe {
        qjs::JS_GetOwnProperty(
            ctx.as_raw().as_ptr(),
            desc.as_mut_ptr(),
            object.as_raw(),
            atom,
        )
    } {
        0 => Ok(None),
        status if status < 0 => {
            drop(ctx.catch());
            Err("QuickJS could not read an own property descriptor".into())
        }
        _ => {
            // SAFETY: positive status initializes the descriptor, which owns
            // separate references for the value, getter and setter.
            let desc = unsafe { desc.assume_init() };
            Ok(Some(unsafe {
                OwnProperty {
                    flags: desc.flags,
                    value: Value::from_raw(ctx.clone(), desc.value),
                    getter: Value::from_raw(ctx.clone(), desc.getter),
                    setter: Value::from_raw(ctx.clone(), desc.setter),
                }
            }))
        }
    }
}

/// A QuickJS-owned text buffer; use the explicit byte length to preserve NULs.
struct JsText<'a, 'js> {
    ctx: &'a Ctx<'js>,
    text: *const c_char,
    len: usize,
}

impl JsText<'_, '_> {
    fn bounded(&self) -> String {
        // SAFETY: QuickJS allocates this buffer with `len` initialized bytes.
        bounded_text(unsafe { core::slice::from_raw_parts(self.text.cast(), self.len) })
    }
}

impl Drop for JsText<'_, '_> {
    fn drop(&mut self) {
        unsafe { qjs::JS_FreeCString(self.ctx.as_raw().as_ptr(), self.text) };
    }
}

fn atom_text(ctx: &Ctx<'_>, atom: qjs::JSAtom) -> Result<String, String> {
    Ok(read_atom_text(ctx, atom)?.map_or_else(String::new, |text| text.bounded()))
}

pub(super) fn trace_atom_text(ctx: &Ctx<'_>, atom: qjs::JSAtom) -> Result<String, String> {
    Ok(read_atom_text(ctx, atom)?.map_or_else(String::new, |text| {
        String::from_utf8_lossy(unsafe { core::slice::from_raw_parts(text.text.cast(), text.len) })
            .into_owned()
    }))
}

fn read_atom_text<'a, 'js>(
    ctx: &'a Ctx<'js>,
    atom: qjs::JSAtom,
) -> Result<Option<JsText<'a, 'js>>, String> {
    if atom == 0 {
        return Ok(None);
    }
    let mut len = 0;
    let text = unsafe { qjs::JS_AtomToCStringLen(ctx.as_raw().as_ptr(), &mut len, atom) };
    if text.is_null() {
        drop(ctx.catch());
        return Err("QuickJS could not read an atom name".into());
    }
    Ok(Some(JsText {
        ctx,
        text,
        len: len as usize,
    }))
}

fn bounded_text(bytes: &[u8]) -> String {
    // Include enough lookahead to avoid splitting a multibyte character before
    // validating. Lossy conversion also handles lone surrogates from QuickJS.
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_TEXT + 4)]);
    if text.len() <= MAX_TEXT {
        text.into_owned()
    } else {
        let mut end = MAX_TEXT - '…'.len_utf8();
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &text[..end])
    }
}

fn preview<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<(String, &'static str), String> {
    // Test the proxy class before any other classification, including
    // callable proxies and revoked proxies.
    if unsafe { qjs::JS_IsProxy(value.as_raw()) } {
        return Ok(("[proxy]".into(), "proxy"));
    }
    let ty = value.type_of();
    let display = match ty {
        Type::Undefined | Type::Null => ty.as_str().into(),
        Type::Bool => value.as_bool().unwrap().to_string(),
        Type::Int | Type::Float => value.as_number().unwrap().to_string(),
        Type::String => {
            let mut len = 0;
            // No object/primitive coercion: checked string only.
            let text = unsafe {
                qjs::JS_ToCStringLen2(ctx.as_raw().as_ptr(), &mut len, value.as_raw(), false)
            };
            if text.is_null() {
                drop(ctx.catch());
                return Err("QuickJS could not read a string preview".into());
            }
            let preview = JsText {
                ctx,
                text,
                len: len as usize,
            }
            .bounded();
            bounded_text(format!("{preview:?}").as_bytes())
        }
        _ => format!("[{}]", ty.as_str()),
    };
    let type_name = match ty {
        Type::Int | Type::Float => "number",
        Type::Bool => "boolean",
        _ => ty.as_str(),
    };
    Ok((display, type_name))
}

fn exception_preview<'js>(ctx: &Ctx<'js>, thrown: &Value<'js>) -> String {
    // JS_IsError is an exact class-ID check. That built-in class has no exotic
    // methods. Never invoke an accessor or coerce a thrown object to a string.
    if unsafe { qjs::JS_IsError(thrown.as_raw()) } {
        let raw_ctx = ctx.as_raw().as_ptr();
        let atom = unsafe { qjs::JS_NewAtom(raw_ctx, c"message".as_ptr()) };
        if atom == 0 {
            drop(ctx.catch());
        } else {
            let property = own_property(ctx, thrown, atom);
            unsafe { qjs::JS_FreeAtom(raw_ctx, atom) };
            if let Ok(Some(property)) = property
                && property.accessor().is_none()
                && property.value.is_string()
                && let Ok((display, _)) = preview(ctx, &property.value)
            {
                return display;
            }
        }
    }
    preview(ctx, thrown).map_or_else(|_| "[unavailable exception]".into(), |(text, _)| text)
}

#[cfg(all(test, not(hyperlight)))]
mod tests {
    use alloc::vec;
    use core::cell::RefCell;
    use core::ptr::NonNull;

    use rquickjs::{Context, Runtime};

    use super::*;

    fn variables(target: DebugVariableTarget, start: u32, count: Option<u32>) -> DebugInspection {
        DebugInspection::Variables {
            target,
            start,
            count,
        }
    }

    fn evaluate(frame: u32, expression: &str) -> DebugInspection {
        DebugInspection::Evaluate {
            frame,
            expression: expression.into(),
        }
    }

    fn bindings(result: &DebugInspectionResult) -> &[DebugValue] {
        match result {
            DebugInspectionResult::Variables(values) => values,
            other => panic!("expected variables, got {other:?}"),
        }
    }

    fn evaluated(result: &DebugInspectionResult) -> &DebugValue {
        match result {
            DebugInspectionResult::Evaluated(value) => value,
            other => panic!("expected evaluation, got {other:?}"),
        }
    }

    fn error(result: &DebugInspectionResult) -> &str {
        match result {
            DebugInspectionResult::Error(error) => error,
            other => panic!("expected error, got {other:?}"),
        }
    }

    struct Probe {
        trace: TraceGate,
        nested: Cell<u32>,
        pauses: RefCell<Vec<Vec<DebugInspectionResult>>>,
    }

    unsafe extern "C" fn inspect_frames(
        ctx: *mut qjs::JSContext,
        _: qjs::JSAtom,
        _: qjs::JSAtom,
        _: c_int,
        _: c_int,
        flags: c_int,
        opaque: *mut c_void,
    ) -> c_int {
        let probe = unsafe { &*opaque.cast::<Probe>() };
        let Some(_trace) = probe.trace.enter() else {
            probe.nested.set(probe.nested.get() + 1);
            return 0;
        };
        if flags as u32 & qjs::JS_DEBUG_TRACE_DEBUGGER_STMT == 0 {
            return 0;
        }
        let ctx = unsafe { Ctx::from_raw(NonNull::new_unchecked(ctx)) };
        let mut pause = PausedInspection::new(ctx);
        let requests = if probe.pauses.borrow().is_empty() {
            vec![
                variables(DebugVariableTarget::Locals(0), 0, None),
                variables(DebugVariableTarget::Closure(0), 0, None),
                variables(DebugVariableTarget::Locals(1), 0, None),
                evaluate(0, "innerArg + captured"),
                evaluate(1, "callerArg + 2"),
                evaluate(0, "(() => { debugger; return { own: 42 }; })()"),
                variables(DebugVariableTarget::Object(1), 0, None),
                evaluate(u32::MAX, "1"),
                evaluate(0, "let ="),
                evaluate(0, "throw new Error('test failure')"),
                evaluate(0, "while (true) {}"),
                evaluate(0, "innerArg + 1"),
            ]
        } else {
            vec![variables(DebugVariableTarget::Object(1), 0, None)]
        };
        let results = requests
            .into_iter()
            .map(|request| pause.handle(request))
            .collect();
        probe.pauses.borrow_mut().push(results);
        0
    }

    #[test]
    fn paused_engine_reads_captures_and_caller_and_recovers_after_failed_eval() {
        let runtime = Runtime::new().unwrap();
        let context = Context::full(&runtime).unwrap();
        let probe = Probe {
            trace: TraceGate::new(),
            nested: Cell::new(0),
            pauses: RefCell::new(Vec::new()),
        };
        let return_value = context.with(|ctx| {
            unsafe {
                set_trace_hook(
                    &ctx,
                    Some(inspect_frames),
                    ptr::from_ref(&probe).cast_mut().cast(),
                    false,
                );
            }
            let result = ctx.eval::<i32, _>(
                r#"
                function caller(callerArg) {
                    let captured = 10;
                    function inner(innerArg) { debugger; return innerArg + captured; }
                    return inner(3);
                }
                const result = caller(20);
                debugger;
                result;
                "#,
            );
            unsafe { set_trace_hook(&ctx, None, ptr::null_mut(), false) };
            result.unwrap()
        });
        assert_eq!(return_value, 13);
        let pauses = probe.pauses.borrow();
        assert_eq!(pauses.len(), 2);
        assert!(
            probe.nested.get() > 0,
            "eval did not exercise the nested callback gate"
        );
        let results = &pauses[0];
        let inner = bindings(&results[0]);
        assert!(inner.iter().any(|v| v.name == "innerArg"
            && v.value == "3"
            && v.type_name.as_deref() == Some("number")));
        assert!(!inner.iter().any(|v| v.name == "captured"));
        let closure = bindings(&results[1]);
        assert!(closure
            .iter()
            .any(|v| v.name == "captured" && v.value == "10"));
        assert!(!closure.iter().any(|v| v.name == "innerArg"));
        assert!(bindings(&results[2])
            .iter()
            .any(|v| v.name == "callerArg" && v.value == "20"));
        assert_eq!(evaluated(&results[3]).value, "13");
        assert_eq!(evaluated(&results[4]).value, "22");
        assert_eq!(evaluated(&results[5]).object, Some(1));
        let own = bindings(&results[6]);
        assert_eq!(own.len(), 1);
        assert_eq!((own[0].name.as_str(), own[0].value.as_str()), ("own", "42"));
        assert!(error(&results[7]).contains("Invalid paused stack frame"));
        assert!(error(&results[8]).contains("Evaluation threw:"));
        assert!(error(&results[9]).contains("test failure"));
        assert!(error(&results[10]).contains("interrupt budget"));
        assert_eq!(evaluated(&results[11]).value, "4");
        assert!(error(&pauses[1][0]).contains("Unknown object token"));
    }

    #[test]
    fn own_property_paging_never_calls_getters_or_proxy_traps() {
        let runtime = Runtime::new().unwrap();
        let context = Context::full(&runtime).unwrap();
        context.with(|ctx| {
            let value: Value = ctx
                .eval(
                    r#"
                globalThis.inspectionCalls = 0;
                function unexpected() { inspectionCalls++; throw 0; }
                const object = Object.create({ inherited: 1 });
                Object.defineProperty(object, "x", {get: unexpected, set: unexpected});
                object.proxy = new Proxy(function(){}, {
                    ownKeys: unexpected, get: unexpected, getOwnPropertyDescriptor: unexpected
                });
                const revoked = Proxy.revocable({}, {});
                revoked.revoke();
                object.revoked = revoked.proxy;
                object.self = object;
                object["nul\0name"] = "é".repeat(3000);
                for (let i = 0; i < 80; i++) object[`k${i}`] = i;
                object;
                "#,
                )
                .unwrap();
            let mut pause = PausedInspection::new(ctx.clone());
            let root = pause
                .describe("root".into(), value)
                .unwrap()
                .object
                .unwrap();
            let target = DebugVariableTarget::Object(root);
            let first = pause.handle(variables(target, 0, Some(u32::MAX)));
            let page = bindings(&first);
            assert_eq!(page.len(), MAX_PAGE as usize);
            assert_eq!(page[0].value, "[Getter/Setter]");
            assert_eq!(page[1].type_name.as_deref(), Some("proxy"));
            assert!(page[1].object.is_none());
            assert!(page[2].object.is_none());
            assert_eq!(page[3].object, Some(root));
            assert_eq!(page[4].name, "nul\0name");
            assert!(page[4].value.len() <= MAX_TEXT);
            assert!(!page.iter().any(|value| value.name == "inherited"));
            let result = pause.handle(variables(target, 64, Some(2)));
            let page = bindings(&result);
            assert_eq!(
                (page[0].name.as_str(), page[1].name.as_str()),
                ("k59", "k60")
            );
            assert!(bindings(&pause.handle(variables(target, u32::MAX, None))).is_empty());
            assert!(bindings(&pause.handle(variables(target, 0, Some(0)))).is_empty());
            assert_eq!(ctx.eval::<i32, _>("inspectionCalls").unwrap(), 0);
        });
    }

    #[test]
    fn previews_keep_primitives_and_never_coerce_thrown_objects() {
        let runtime = Runtime::new().unwrap();
        let context = Context::full(&runtime).unwrap();
        context.with(|ctx| {
            for (expression, expected, kind) in [
                ("undefined", "undefined", "undefined"),
                ("null", "null", "null"),
                ("true", "true", "boolean"),
                ("42", "42", "number"),
                ("-1.5", "-1.5", "number"),
                (r#""hello\nworld""#, r#""hello\nworld""#, "string"),
                ("Symbol('secret')", "[symbol]", "symbol"),
                ("123n", "[big_int]", "big_int"),
            ] {
                let value: Value = ctx.eval(expression).unwrap();
                let (display, ty) = preview(&ctx, &value).unwrap();
                assert_eq!((display.as_str(), ty), (expected, kind), "{expression}");
            }
            let errors: rquickjs::Array = ctx
                .eval(
                    r#"
                globalThis.inspectionCalls = 0;
                function unexpected() { inspectionCalls++; throw 0; }
                const getter = new Error();
                Object.defineProperties(getter, {
                    message: {get: unexpected},
                    stack: {get: unexpected}
                });
                const coercion = new Error();
                coercion.message = { [Symbol.toPrimitive]: unexpected, toString: unexpected };
                const plain = { [Symbol.toPrimitive]: unexpected, toString: unexpected };
                [getter, coercion, plain];
                "#,
                )
                .unwrap();
            for value in errors.iter::<Value>() {
                let value = value.unwrap();
                assert!(exception_preview(&ctx, &value).starts_with('['));
                assert!(!unsafe { qjs::JS_HasException(ctx.as_raw().as_ptr()) });
            }
            assert_eq!(ctx.eval::<i32, _>("inspectionCalls").unwrap(), 0);
        });
    }

    #[test]
    fn native_exotic_classes_are_opaque_but_plain_arrays_expand() {
        use core::sync::atomic::AtomicU32;
        static CALLS: AtomicU32 = AtomicU32::new(0);

        unsafe extern "C" fn names(
            _: *mut qjs::JSContext,
            tab: *mut *mut qjs::JSPropertyEnum,
            len: *mut u32,
            _: qjs::JSValue,
        ) -> c_int {
            CALLS.fetch_add(1, Ordering::Relaxed);
            unsafe {
                tab.write(ptr::null_mut());
                len.write(0);
            }
            0
        }

        unsafe extern "C" fn descriptor(
            _: *mut qjs::JSContext,
            _: *mut qjs::JSPropertyDescriptor,
            _: qjs::JSValue,
            _: qjs::JSAtom,
        ) -> c_int {
            CALLS.fetch_add(1, Ordering::Relaxed);
            0
        }

        // The class retains the methods pointer until runtime teardown.
        // Declare the methods before the runtime so they outlive it.
        let mut methods: qjs::JSClassExoticMethods = unsafe { core::mem::zeroed() };
        methods.get_own_property_names = Some(names);
        methods.get_own_property = Some(descriptor);
        let runtime = Runtime::new().unwrap();
        let context = Context::full(&runtime).unwrap();
        context.with(|ctx| {
            let raw = ctx.as_raw().as_ptr();
            let (value, class_id) = unsafe {
                let runtime = qjs::JS_GetRuntime(raw);
                let mut class_id = 0;
                qjs::JS_NewClassID(runtime, &mut class_id);
                let class = qjs::JSClassDef {
                    class_name: c"InspectionExotic".as_ptr(),
                    finalizer: None,
                    gc_mark: None,
                    call: None,
                    exotic: &mut methods,
                };
                assert_eq!(qjs::JS_NewClass(runtime, class_id, &class), 0);
                (qjs::JS_NewObjectClass(raw, class_id), class_id)
            };
            assert!(!unsafe { qjs::JS_IsException(value) });
            let exotic = unsafe { Value::from_raw(ctx.clone(), value) };
            assert!(!unsafe { qjs::JS_IsProxy(exotic.as_raw()) });
            assert_eq!(unsafe { qjs::JS_GetClassID(exotic.as_raw()) }, class_id);
            let before = CALLS.load(Ordering::Relaxed);
            // Positive control: this value dispatches both native callbacks
            // when passed to QuickJS's general own-property APIs.
            drop(PropertyNames::read(ctx.clone(), &exotic).unwrap());
            let key = unsafe { qjs::JS_NewAtom(raw, c"probe".as_ptr()) };
            let found = own_property(&ctx, &exotic, key).unwrap().is_some();
            unsafe { qjs::JS_FreeAtom(raw, key) };
            assert!(!found);
            assert_eq!(CALLS.load(Ordering::Relaxed), before + 2);
            let before = CALLS.load(Ordering::Relaxed);
            let mut pause = PausedInspection::new(ctx.clone());
            assert!(pause
                .describe("native".into(), exotic)
                .unwrap()
                .object
                .is_none());
            assert_eq!(CALLS.load(Ordering::Relaxed), before);

            let array: Value = ctx.eval("[10, 20]").unwrap();
            let token = pause
                .describe("array".into(), array)
                .unwrap()
                .object
                .unwrap();
            let result = pause.handle(variables(DebugVariableTarget::Object(token), 0, None));
            let values = bindings(&result);
            assert_eq!(
                values
                    .iter()
                    .map(|value| (value.name.as_str(), value.value.as_str()))
                    .collect::<Vec<_>>(),
                vec![("0", "10"), ("1", "20"), ("length", "2")]
            );
        });
    }
}
