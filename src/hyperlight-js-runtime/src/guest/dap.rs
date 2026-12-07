//! Debugger state machine for the hyperlight-js guest runtime.
//!
//! This module provides the breakpoint/stepping/call-stack state machine that
//! the QuickJS runtime drives by calling [`on_trace_event`] from its trace hook.
//!
//! The state machine manages breakpoints, stepping modes, and call-stack tracking.
//! It communicates with the host DAP server using versioned binary messages
//! over Hyperlight's existing host-function virtqueue.

use alloc::borrow::ToOwned;
use alloc::string::{String, ToString};
#[cfg(hyperlight)]
use alloc::vec;
use alloc::vec::Vec;

#[cfg(hyperlight)]
use hyperlight_common::flatbuffer_wrappers::function_types::{ParameterValue, ReturnType};
#[cfg(hyperlight)]
use hyperlight_guest_bin::host_comm::call_host_function;
use hyperlight_js_common::dap::{
    DebugAction, DebugActionType, DebugBreakReason, DebugBreakpoint, DebugLocation,
};
#[cfg(any(hyperlight, test))]
use hyperlight_js_common::dap::{DebugBreakEvent, DebugStackFrame};
#[cfg(hyperlight)]
use hyperlight_js_common::debug_wire::DEBUG_EXCHANGE_FUNC_NAME;
#[cfg(any(hyperlight, test))]
use hyperlight_js_common::debug_wire::{
    decode_envelope, encode_envelope, DebugEnvelope, DebugInspection, DebugInspectionResult,
    GuestDebugMessage, HostDebugMessage,
};
#[cfg(hyperlight)]
use rquickjs::Ctx;

#[cfg(any(hyperlight, test))]
use crate::inspection::stack_depth;
#[cfg(hyperlight)]
use crate::inspection::PausedInspection;

const DEBUG_SESSION_ID: u32 = 1;
const POLL_INTERVAL: u32 = 128;
const MAX_STOP_FRAMES: usize = 32;
const MAX_STOP_TEXT_BYTES: usize = 512;

/// Enable the debugger.
///
/// If `stop_on_entry` is true the debugger will break at the very first
/// trace event (program entry).
#[cfg(hyperlight)]
pub fn enable(stop_on_entry: bool) {
    let mut state = DEBUGGER_STATE.lock();
    state.enabled = true;
    state.stop_on_entry = stop_on_entry;
    state.first_op = true;
    state.configuration_pending = !stop_on_entry;
}

/// Reset per-invocation state.
///
/// Call this at the start of each new handler invocation so stale call-stack
/// and stepping state from a previous invocation is cleared. Configuration
/// (`enabled`, `stop_on_entry`, breakpoints) is preserved.
#[cfg(hyperlight)]
pub fn reset() {
    let mut state = DEBUGGER_STATE.lock();
    state.call_stack.clear();
    state.step_depth = 0;
    state.first_op = true;
    state.mode = DebugMode::Running;
    state.traces_until_poll = 0;
}

/// Main entry point called by the runtime trace hook.
#[cfg(hyperlight)]
pub(super) fn on_trace_event(
    context: Ctx<'_>,
    filename: &str,
    funcname: &str,
    line: i32,
    col: i32,
    flags: i32,
) {
    let mut state = DEBUGGER_STATE.lock();

    if !state.enabled {
        return;
    }

    if state.configuration_pending {
        exchange_debug_commands(
            &mut state,
            GuestDebugMessage::Configure,
            None,
            exchange_debug_message,
        );
        state.configuration_pending = false;
        if !state.enabled {
            return;
        }
    }

    let depth = stack_depth(&context).max(0) as usize;
    state.update_call_stack(filename, funcname, line, col, depth);

    let reason = state
        .trace_stop_reason(filename, line, flags as u32)
        .or_else(|| {
            state
                .poll_due()
                .then(|| poll_debug_commands(&mut state, exchange_debug_message))
                .flatten()
        });
    let Some(reason) = reason else { return };

    // Clear first-op flag after checking.
    state.first_op = false;

    let event = state.stop_event(reason, filename, funcname, line, col);

    // This instance owns all object roots. Dropping it before returning to the
    // interpreter invalidates every token, even on transport errors/disconnect.
    let mut inspection = PausedInspection::new(context);
    exchange_debug_commands(
        &mut state,
        GuestDebugMessage::Stopped(event),
        Some(&mut |request| inspection.handle(request)),
        exchange_debug_message,
    );
}

#[cfg(any(hyperlight, test))]
fn exchange_debug_commands(
    state: &mut DebuggerState,
    mut message: GuestDebugMessage,
    mut inspect: Option<&mut dyn FnMut(DebugInspection) -> DebugInspectionResult>,
    mut exchange: impl FnMut(&mut DebuggerState, GuestDebugMessage) -> Option<HostDebugMessage>,
) {
    let configuring = matches!(&message, GuestDebugMessage::Configure);
    loop {
        match exchange(state, message) {
            Some(HostDebugMessage::SetBreakpoints(breakpoints)) => {
                state.breakpoints = breakpoints;
                message = GuestDebugMessage::BreakpointsInstalled(state.breakpoints.clone());
            }
            Some(HostDebugMessage::Inspect(request)) => {
                let result = match inspect.as_mut() {
                    Some(inspect) => inspect(request),
                    None => DebugInspectionResult::Error("JavaScript is not paused".into()),
                };
                message = GuestDebugMessage::Inspected(result);
            }
            Some(HostDebugMessage::Resume(action)) => {
                state.resume(action);
                return;
            }
            Some(HostDebugMessage::Action(action)) => {
                let disconnect = action.action == DebugActionType::Disconnect;
                state.handle_action(action);
                if !disconnect
                    && !matches!(
                        exchange(
                            state,
                            GuestDebugMessage::BreakpointsInstalled(state.breakpoints.clone())
                        ),
                        Some(HostDebugMessage::Acknowledged)
                    )
                {
                    log::error!("Host did not acknowledge installed breakpoints");
                    state.detach();
                }
                return;
            }
            Some(HostDebugMessage::Run) if configuring => return,
            _ => {
                log::error!("Unexpected response in debugger command loop; detaching");
                state.detach();
                return;
            }
        }
    }
}

#[cfg(any(hyperlight, test))]
fn poll_debug_commands(
    state: &mut DebuggerState,
    mut exchange: impl FnMut(&mut DebuggerState, GuestDebugMessage) -> Option<HostDebugMessage>,
) -> Option<DebugBreakReason> {
    match exchange(state, GuestDebugMessage::Poll) {
        Some(HostDebugMessage::Run) => {}
        Some(HostDebugMessage::Pause) => return Some(DebugBreakReason::Pause),
        Some(HostDebugMessage::Resume(DebugActionType::Disconnect)) => state.detach(),
        Some(HostDebugMessage::SetBreakpoints(breakpoints)) => {
            state.breakpoints = breakpoints;
            if !matches!(
                exchange(
                    state,
                    GuestDebugMessage::BreakpointsInstalled(state.breakpoints.clone())
                ),
                Some(HostDebugMessage::Acknowledged)
            ) {
                log::error!("Host did not acknowledge breakpoints installed during poll");
                state.detach();
            }
        }
        Some(HostDebugMessage::Inspect(_)) => {
            if !matches!(
                exchange(
                    state,
                    GuestDebugMessage::Inspected(DebugInspectionResult::Error(
                        "JavaScript is not paused".into(),
                    ))
                ),
                Some(HostDebugMessage::Acknowledged)
            ) {
                state.detach();
            }
        }
        _ => {
            log::error!("Unexpected debugger poll response; detaching");
            state.detach();
        }
    }
    None
}

#[cfg(hyperlight)]
fn exchange_debug_message(
    state: &mut DebuggerState,
    message: GuestDebugMessage,
) -> Option<HostDebugMessage> {
    exchange_debug_message_with(state, message, |bytes| {
        call_host_function(
            DEBUG_EXCHANGE_FUNC_NAME,
            Some(vec![ParameterValue::VecBytes(bytes)]),
            ReturnType::VecBytes,
        )
        .map_err(|error| log::error!("Failed to exchange debugger message: {error:?}"))
        .ok()
    })
}

#[cfg(any(hyperlight, test))]
fn exchange_debug_message_with(
    state: &mut DebuggerState,
    message: GuestDebugMessage,
    mut exchange: impl FnMut(Vec<u8>) -> Option<Vec<u8>>,
) -> Option<HostDebugMessage> {
    for attempt in 0..2 {
        let request = DebugEnvelope::new(DEBUG_SESSION_ID, state.next_sequence, &message);
        let bytes = encode_envelope(&request)
            .map_err(|error| log::error!("Failed to encode debugger message: {error}"))
            .ok()?;
        let response = exchange(bytes)?;
        let response: DebugEnvelope<HostDebugMessage> = decode_envelope(&response)
            .map_err(|error| log::error!("Failed to decode debugger response: {error}"))
            .ok()?;
        if response.session_id != DEBUG_SESSION_ID || response.sequence != state.next_sequence {
            log::error!("Mismatched debugger response session or sequence");
            return None;
        }
        if let HostDebugMessage::ProtocolError {
            message,
            expected_sequence,
        } = response.message
        {
            if attempt == 0
                && let Some(sequence) = expected_sequence
                && sequence != state.next_sequence
            {
                state.next_sequence = sequence;
                continue;
            }
            log::error!("Host rejected debug exchange: {message}");
            return None;
        }
        state.next_sequence = state.next_sequence.wrapping_add(1);
        return Some(response.message);
    }
    None
}

/// Execution mode of the debugger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DebugMode {
    /// Normal execution — only stop at breakpoints.
    Running,
    /// Stop at the very next trace event (step into).
    Step,
    /// Stop at the next event in the same or a parent frame (step over).
    StepOver,
    /// Stop when returning to the parent frame (step out).
    StepOut,
}

/// Internal stack frame with mutable location tracking.
#[derive(Debug, Clone)]
struct InternalFrame {
    name: String,
    location: DebugLocation,
}

/// Mutable debugger state stored in a process-global singleton.
struct DebuggerState {
    enabled: bool,
    mode: DebugMode,
    breakpoints: Vec<DebugBreakpoint>,
    call_stack: Vec<InternalFrame>,
    step_depth: usize,
    first_op: bool,
    stop_on_entry: bool,
    configuration_pending: bool,
    next_sequence: u32,
    traces_until_poll: u32,
}

impl Default for DebuggerState {
    fn default() -> Self {
        Self::new()
    }
}

impl DebuggerState {
    const fn new() -> Self {
        Self {
            enabled: false,
            mode: DebugMode::Running,
            breakpoints: Vec::new(),
            call_stack: Vec::new(),
            step_depth: 0,
            first_op: true,
            stop_on_entry: false,
            configuration_pending: false,
            next_sequence: 0,
            traces_until_poll: 0,
        }
    }

    fn poll_due(&mut self) -> bool {
        if self.traces_until_poll == 0 {
            self.traces_until_poll = POLL_INTERVAL - 1;
            true
        } else {
            self.traces_until_poll -= 1;
            false
        }
    }

    fn detach(&mut self) {
        let next_sequence = self.next_sequence;
        *self = Self::new();
        self.next_sequence = next_sequence;
    }
}

#[cfg(hyperlight)]
static DEBUGGER_STATE: spin::Mutex<DebuggerState> = spin::Mutex::new(DebuggerState::new());

fn path_components(path: &str) -> impl DoubleEndedIterator<Item = &str> {
    path.split(['/', '\\'])
        .filter(|component| !component.is_empty() && *component != ".")
}

fn is_rooted_path(path: &str) -> bool {
    path.starts_with(['/', '\\']) || path.as_bytes().get(1) == Some(&b':')
}

/// Matches complete rooted paths or component-bounded relative suffixes.
fn paths_match(a: &str, b: &str) -> bool {
    let mut left = path_components(a).rev();
    let mut right = path_components(b).rev();
    let mut matched = false;
    loop {
        match (left.next(), right.next()) {
            (Some(left), Some(right)) if left == right => matched = true,
            (None, None) => return matched,
            (None, Some(_)) => return matched && !is_rooted_path(a),
            (Some(_), None) => return matched && !is_rooted_path(b),
            _ => return false,
        }
    }
}

impl DebuggerState {
    fn trace_stop_reason(&self, filename: &str, line: i32, flags: u32) -> Option<DebugBreakReason> {
        if flags & rquickjs::qjs::JS_DEBUG_TRACE_AFTER_CALL != 0 {
            self.should_break_after_call()
        } else if flags & rquickjs::qjs::JS_DEBUG_TRACE_DEBUGGER_STMT != 0
            && !(self.first_op && self.stop_on_entry)
        {
            Some(DebugBreakReason::Breakpoint)
        } else {
            self.should_break(filename, line)
        }
    }

    fn should_break_after_call(&self) -> Option<DebugBreakReason> {
        if matches!(self.mode, DebugMode::StepOver | DebugMode::StepOut)
            && self.call_stack.len() < self.step_depth
        {
            Some(DebugBreakReason::Step)
        } else {
            None
        }
    }

    /// Decide whether to break at the current location.
    fn should_break(&self, filename: &str, line: i32) -> Option<DebugBreakReason> {
        if self.first_op && self.stop_on_entry {
            return Some(DebugBreakReason::Entry);
        }

        match self.mode {
            DebugMode::Running => {
                if self.has_breakpoint(filename, line) {
                    Some(DebugBreakReason::Breakpoint)
                } else {
                    None
                }
            }
            DebugMode::Step => Some(DebugBreakReason::Step),
            DebugMode::StepOver => {
                if self.call_stack.len() <= self.step_depth {
                    Some(DebugBreakReason::Step)
                } else if self.has_breakpoint(filename, line) {
                    Some(DebugBreakReason::Breakpoint)
                } else {
                    None
                }
            }
            DebugMode::StepOut => {
                if self.call_stack.len() < self.step_depth {
                    Some(DebugBreakReason::Step)
                } else if self.has_breakpoint(filename, line) {
                    Some(DebugBreakReason::Breakpoint)
                } else {
                    None
                }
            }
        }
    }

    /// Check whether any breakpoint matches the given location.
    fn has_breakpoint(&self, filename: &str, line: i32) -> bool {
        self.breakpoints
            .iter()
            .any(|bp| bp.enabled && bp.line as i32 == line && paths_match(&bp.filename, filename))
    }

    fn update_call_stack(
        &mut self,
        filename: &str,
        funcname: &str,
        line: i32,
        col: i32,
        depth: usize,
    ) {
        self.call_stack.truncate(depth);
        while self.call_stack.len() < depth {
            self.call_stack.push(InternalFrame {
                name: "Frame metadata unavailable".to_string(),
                location: DebugLocation::default(),
            });
        }
        if let Some(frame) = self.call_stack.last_mut() {
            filename.clone_into(&mut frame.location.filename);
            funcname.clone_into(&mut frame.name);
            funcname.clone_into(frame.location.function_name.get_or_insert_with(String::new));
            frame.location.line = line as u32;
            frame.location.column = Some(col as u32);
        }
    }

    fn stop_event(
        &self,
        reason: DebugBreakReason,
        filename: &str,
        function: &str,
        line: i32,
        col: i32,
    ) -> DebugBreakEvent {
        fn frame_name(name: &str) -> String {
            let mut end = name.len().min(MAX_STOP_TEXT_BYTES);
            while !name.is_char_boundary(end) {
                end -= 1;
            }
            name[..end].into()
        }

        fn location(
            filename: &str,
            function: Option<&str>,
            line: u32,
            column: Option<u32>,
        ) -> DebugLocation {
            DebugLocation {
                // An incomplete path cannot identify a source file.
                filename: if filename.len() <= MAX_STOP_TEXT_BYTES {
                    filename.into()
                } else {
                    String::new()
                },
                function_name: function.map(frame_name),
                line,
                column,
            }
        }

        let current = location(filename, Some(function), line as u32, Some(col as u32));
        let mut stack_frames: Vec<_> = self
            .call_stack
            .iter()
            .rev()
            .take(MAX_STOP_FRAMES)
            .enumerate()
            .map(|(id, frame)| DebugStackFrame {
                id: id as u32,
                name: frame_name(&frame.name),
                location: location(
                    &frame.location.filename,
                    frame.location.function_name.as_deref(),
                    frame.location.line,
                    frame.location.column,
                ),
                variables: Vec::new(),
            })
            .collect();
        if stack_frames.is_empty() {
            stack_frames.push(DebugStackFrame {
                id: 0,
                name: current.function_name.clone().unwrap_or_default(),
                location: current.clone(),
                variables: Vec::new(),
            });
        }
        DebugBreakEvent {
            reason,
            location: current,
            stack_frames,
            exception_message: None,
        }
    }

    /// Apply a [`DebugAction`] received from the host.
    fn handle_action(&mut self, action: DebugAction) {
        // The host always sends the full breakpoint set with every action, so
        // replace unconditionally. Guarding on `!is_empty()` would make it
        // impossible to remove the last breakpoint (an empty list would be
        // silently ignored).
        self.breakpoints = action.breakpoints;
        self.resume(action.action);
    }

    fn resume(&mut self, action: DebugActionType) {
        match action {
            DebugActionType::Continue => {
                self.mode = DebugMode::Running;
            }
            DebugActionType::StepInto => {
                self.mode = DebugMode::Step;
            }
            DebugActionType::StepOver => {
                self.mode = DebugMode::StepOver;
                self.step_depth = self.call_stack.len();
            }
            DebugActionType::StepOut => {
                self.mode = DebugMode::StepOut;
                self.step_depth = self.call_stack.len();
            }
            DebugActionType::Disconnect => self.detach(),
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use alloc::boxed::Box;
    use alloc::rc::Rc;
    use alloc::vec;
    use core::cell::RefCell;
    use core::ffi::{c_int, c_void};
    use core::ptr::{self, NonNull};

    use rquickjs::{qjs, Context, Ctx};

    use super::*;
    use crate::inspection::{set_trace_hook, test_argument, trace_atom_text, TraceGate};

    #[test]
    fn stop_payload_bounds_frames_and_metadata_without_changing_step_depth() {
        let mut state = DebuggerState::default();
        let function = "界".repeat(200);
        let filename = "x".repeat(600) + ".js";
        for depth in 1..=40 {
            state.update_call_stack(&filename, &function, depth as i32, 1, depth);
        }

        let stop = state.stop_event(DebugBreakReason::Step, &filename, &function, 40, 1);
        assert_eq!(stop.stack_frames.len(), 32);
        assert_eq!(stop.stack_frames[0].location.line, 40);
        assert_eq!(stop.stack_frames[31].location.line, 9);
        assert_eq!(stop.stack_frames[0].name, "界".repeat(170));
        assert!(stop.stack_frames[0].location.filename.is_empty());
        assert_eq!(state.call_stack.len(), 40);
    }

    struct TestTrace<F> {
        context: Context,
        _probe: Box<(TraceGate, F)>,
    }

    impl<F> Drop for TestTrace<F> {
        fn drop(&mut self) {
            self.context.with(|ctx| unsafe {
                set_trace_hook(&ctx, None, ptr::null_mut(), false);
            });
        }
    }

    fn install_trace<F>(context: &Context, after_call: bool, callback: F) -> TestTrace<F>
    where
        F: for<'js> Fn(Ctx<'js>, &str, &str, i32, i32, u32) -> i32,
    {
        unsafe extern "C" fn trace<F>(
            ctx: *mut qjs::JSContext,
            filename: qjs::JSAtom,
            funcname: qjs::JSAtom,
            line: c_int,
            col: c_int,
            flags: c_int,
            opaque: *mut c_void,
        ) -> c_int
        where
            F: for<'js> Fn(Ctx<'js>, &str, &str, i32, i32, u32) -> i32,
        {
            let (gate, callback) = unsafe { &*opaque.cast::<(TraceGate, F)>() };
            let Some(_trace) = gate.enter() else { return 0 };
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let ctx = unsafe { Ctx::from_raw(NonNull::new_unchecked(ctx)) };
                let filename = trace_atom_text(&ctx, filename).unwrap();
                let funcname = trace_atom_text(&ctx, funcname).unwrap();
                callback(ctx, &filename, &funcname, line, col, flags as u32)
            }))
            .unwrap_or(-1)
        }

        let probe = Box::new((TraceGate::new(), callback));
        context.with(|ctx| unsafe {
            set_trace_hook(
                &ctx,
                Some(trace::<F>),
                ptr::from_ref(&*probe).cast_mut().cast(),
                after_call,
            );
        });
        TestTrace {
            context: context.clone(),
            _probe: probe,
        }
    }

    fn action(action: DebugActionType) -> DebugAction {
        DebugAction {
            action,
            breakpoints: vec![],
        }
    }

    fn breakpoint() -> DebugBreakpoint {
        DebugBreakpoint {
            id: 1,
            filename: "handler.js".into(),
            line: 42,
            enabled: true,
        }
    }

    #[test]
    fn paused_exchange_correlates_inspection_errors_and_results_then_resumes_without_echo() {
        let mut state = DebuggerState {
            enabled: true,
            ..DebuggerState::default()
        };
        state.update_call_stack("handler.js", "handler", 42, 1, 1);
        let stopped = GuestDebugMessage::Stopped(DebugBreakEvent {
            reason: DebugBreakReason::Pause,
            location: DebugLocation::default(),
            stack_frames: vec![],
            exception_message: None,
        });
        let mut messages = 0;
        exchange_debug_commands(
            &mut state,
            stopped,
            Some(&mut |request| match request {
                DebugInspection::Evaluate { frame: 0, .. } => {
                    DebugInspectionResult::Variables(vec![])
                }
                _ => DebugInspectionResult::Error("invalid test frame".into()),
            }),
            |state, message| {
                exchange_debug_message_with(state, message, |bytes| {
                    let request: DebugEnvelope<GuestDebugMessage> =
                        decode_envelope(&bytes).unwrap();
                    assert_eq!(request.sequence, messages);
                    let response = match (messages, request.message) {
                        (0, GuestDebugMessage::Stopped(_)) => {
                            HostDebugMessage::SetBreakpoints(vec![breakpoint()])
                        }
                        (1, GuestDebugMessage::BreakpointsInstalled(breakpoints)) => {
                            assert_eq!(breakpoints[0].line, 42);
                            HostDebugMessage::Inspect(DebugInspection::Evaluate {
                                frame: 1,
                                expression: "1".into(),
                            })
                        }
                        (
                            2,
                            GuestDebugMessage::Inspected(DebugInspectionResult::Error(message)),
                        ) => {
                            assert_eq!(message, "invalid test frame");
                            HostDebugMessage::Inspect(DebugInspection::Evaluate {
                                frame: 0,
                                expression: "1".into(),
                            })
                        }
                        (
                            3,
                            GuestDebugMessage::Inspected(DebugInspectionResult::Variables(values)),
                        ) => {
                            assert!(values.is_empty());
                            HostDebugMessage::Resume(DebugActionType::StepOver)
                        }
                        (sequence, message) => {
                            panic!("unexpected exchange {sequence}: {message:?}")
                        }
                    };
                    messages += 1;
                    Some(
                        encode_envelope(&DebugEnvelope::new(
                            request.session_id,
                            request.sequence,
                            response,
                        ))
                        .unwrap(),
                    )
                })
            },
        );
        assert_eq!(messages, 4);
        assert_eq!(state.next_sequence, 4);
        assert_eq!(state.mode, DebugMode::StepOver);
        assert_eq!(state.step_depth, 1);
        assert!(state.has_breakpoint("handler.js", 42));
    }

    #[test]
    fn polls_wait_for_breakpoint_ack_and_pause_on_the_next_checkpoint() {
        let mut state = DebuggerState {
            enabled: true,
            ..DebuggerState::default()
        };
        assert!(state.poll_due());
        for _ in 1..POLL_INTERVAL {
            assert!(!state.poll_due());
        }
        assert!(state.poll_due());

        assert_eq!(
            poll_debug_commands(&mut state, |_, message| {
                match message {
                    GuestDebugMessage::Poll => {
                        Some(HostDebugMessage::SetBreakpoints(vec![breakpoint()]))
                    }
                    GuestDebugMessage::BreakpointsInstalled(installed) => {
                        assert_eq!(installed[0].id, 1);
                        Some(HostDebugMessage::Acknowledged)
                    }
                    other => panic!("unexpected poll message: {other:?}"),
                }
            }),
            None
        );
        assert!(state.enabled);
        assert!(state.has_breakpoint("handler.js", 42));

        assert_eq!(
            poll_debug_commands(&mut state, |_, message| {
                assert!(matches!(message, GuestDebugMessage::Poll));
                Some(HostDebugMessage::Pause)
            }),
            Some(DebugBreakReason::Pause)
        );

        assert_eq!(
            state.trace_stop_reason("handler.js", 2, rquickjs::qjs::JS_DEBUG_TRACE_DEBUGGER_STMT),
            Some(DebugBreakReason::Breakpoint)
        );

        state.next_sequence = 17;
        poll_debug_commands(&mut state, |_, message| match message {
            GuestDebugMessage::Poll => Some(HostDebugMessage::SetBreakpoints(vec![breakpoint()])),
            GuestDebugMessage::BreakpointsInstalled(_) => None,
            other => panic!("unexpected poll message: {other:?}"),
        });
        assert!(!state.enabled);
        assert!(state.breakpoints.is_empty());
        assert_eq!(state.next_sequence, 17);
    }

    #[test]
    fn breakpoint_paths_match_only_compatible_components() {
        for (left, right, expected) in [
            ("/app/a/handler.js", "/app/a/handler.js", true),
            ("handler.js", "/app/a/handler.js", true),
            ("./handler.js", "/app/a/handler.js", true),
            ("a/handler.js", "/app/a/handler.js", true),
            ("./a/./handler.js", "/app/a/handler.js", true),
            ("/app/a/./handler.js", "/app/a/handler.js", true),
            ("/app//a/handler.js/", "/app/a/handler.js", true),
            (r"C:\app\a\handler.js", "C:/app/a/handler.js", true),
            (r"C:/app\a/handler.js", r"C:\app/a\handler.js", true),
            (r"a\handler.js", "/app/a/handler.js", true),
            ("/app/a/handler.js", "/app/b/handler.js", false),
            ("a/handler.js", "/app/b/handler.js", false),
            ("a/handler.js", "/app/ba/handler.js", false),
            ("/app/a/handler.js", "/other/app/a/handler.js", false),
            ("/handler.js", "/app/a/handler.js", false),
            (r"C:\app\a\handler.js", r"C:\app\b\handler.js", false),
            (r"C:\app\a\handler.js", r"D:\app\a\handler.js", false),
            (r"\\server\app\handler.js", r"\\other\app\handler.js", false),
            ("handler.js", "Handler.js", false),
            ("handler.js", "handler.json", false),
            ("", "handler.js", false),
            ("", "", false),
            ("/", "/", false),
            (".", "./", false),
        ] {
            assert_eq!(paths_match(left, right), expected, "{left:?}, {right:?}");
            assert_eq!(paths_match(right, left), expected, "{right:?}, {left:?}");
        }
    }

    #[test]
    fn engine_breakpoints_do_not_match_another_source_with_the_same_basename() {
        let runtime = rquickjs::Runtime::new().unwrap();
        let context = rquickjs::Context::full(&runtime).unwrap();
        let target = "/app/second/handler.js";
        let state = DebuggerState {
            breakpoints: vec![DebugBreakpoint {
                id: 1,
                filename: target.into(),
                line: 1,
                enabled: true,
            }],
            ..DebuggerState::default()
        };
        let stops = Rc::new(RefCell::new(Vec::new()));
        let trace_stops = stops.clone();
        let _trace = install_trace(&context, false, move |_, filename, _, line, _, _| {
            if state.should_break(filename, line) == Some(DebugBreakReason::Breakpoint) {
                trace_stops.borrow_mut().push(filename.to_string());
            }
            0
        });
        context.with(|context| {
            for filename in ["/app/first/handler.js", target] {
                let module = rquickjs::Module::declare(
                    context.clone(),
                    filename,
                    "const marker = 1;\nglobalThis.answer = marker;",
                )
                .unwrap();
                let (_, promise) = module.eval().unwrap();
                promise.finish::<()>().unwrap();
            }
        });
        let stops = stops.borrow();
        assert!(!stops.is_empty(), "the configured source never stopped");
        assert!(
            stops.iter().all(|filename| filename == target),
            "stopped in an unrelated source: {stops:?}"
        );
    }

    #[test]
    fn sequence_recovery_retries_with_the_host_sequence() {
        let mut state = DebuggerState::default();
        let mut sequences = Vec::new();
        let response = exchange_debug_message_with(
            &mut state,
            GuestDebugMessage::BreakpointsInstalled(vec![]),
            |bytes| {
                let request: DebugEnvelope<GuestDebugMessage> = decode_envelope(&bytes).unwrap();
                sequences.push(request.sequence);
                let message = if request.sequence == 0 {
                    HostDebugMessage::ProtocolError {
                        message: "sequence restored from snapshot".into(),
                        expected_sequence: Some(7),
                    }
                } else {
                    HostDebugMessage::Acknowledged
                };
                Some(
                    encode_envelope(&DebugEnvelope::new(
                        request.session_id,
                        request.sequence,
                        message,
                    ))
                    .unwrap(),
                )
            },
        );
        assert!(matches!(response, Some(HostDebugMessage::Acknowledged)));
        assert_eq!(sequences, vec![0, 7]);
        assert_eq!(state.next_sequence, 8);
    }

    #[test]
    fn sequence_recovery_is_bounded_and_requires_correlated_responses() {
        for (session_offset, sequence_offset, expected_sequence, expected_calls, final_sequence) in [
            (0, 0, Some(7), 2, 7),
            (1, 0, Some(7), 1, 0),
            (0, 1, Some(7), 1, 0),
            (0, 0, None, 1, 0),
            (0, 0, Some(0), 1, 0),
        ] {
            let mut state = DebuggerState::default();
            let mut calls = 0;
            let response = exchange_debug_message_with(
                &mut state,
                GuestDebugMessage::BreakpointsInstalled(vec![]),
                |bytes| {
                    calls += 1;
                    let request: DebugEnvelope<GuestDebugMessage> =
                        decode_envelope(&bytes).unwrap();
                    Some(
                        encode_envelope(&DebugEnvelope::new(
                            request.session_id + session_offset,
                            request.sequence + sequence_offset,
                            HostDebugMessage::ProtocolError {
                                message: "rejected".into(),
                                expected_sequence,
                            },
                        ))
                        .unwrap(),
                    )
                },
            );
            assert!(response.is_none());
            assert_eq!(calls, expected_calls);
            assert_eq!(state.next_sequence, final_sequence);
        }
    }

    #[test]
    fn recursive_calls_keep_distinct_frames() {
        let mut state = DebuggerState::default();
        state.update_call_stack("handler.js", "fibonacci", 4, 1, 1);
        state.update_call_stack("handler.js", "fibonacci", 2, 1, 2);
        assert_eq!(state.call_stack.len(), 2);
        assert_eq!(state.call_stack[0].name, "fibonacci");
        assert_eq!(state.call_stack[0].location.line, 4);
        assert_eq!(state.call_stack[1].name, "fibonacci");
        assert_eq!(state.call_stack[1].location.line, 2);
    }

    #[test]
    fn step_in_stops_on_same_line_recursive_entry() {
        let mut state = DebuggerState::default();
        state.update_call_stack("handler.js", "recurse", 2, 1, 1);
        state.handle_action(action(DebugActionType::StepInto));
        state.update_call_stack("handler.js", "recurse", 2, 1, 2);
        assert_eq!(
            state.should_break("handler.js", 2),
            Some(DebugBreakReason::Step)
        );
    }

    #[test]
    fn step_over_skips_deeper_recursion_and_stops_on_same_line_return() {
        let mut state = DebuggerState::default();
        state.update_call_stack("handler.js", "recurse", 4, 1, 2);
        state.handle_action(action(DebugActionType::StepOver));
        state.update_call_stack("handler.js", "recurse", 2, 1, 3);
        assert_eq!(state.should_break("handler.js", 2), None);
        state.update_call_stack("handler.js", "recurse", 4, 12, 2);
        assert_eq!(
            state.should_break("handler.js", 4),
            Some(DebugBreakReason::Step)
        );
        assert_eq!(state.call_stack.len(), 2);
    }

    #[test]
    fn step_out_stops_in_the_immediate_recursive_parent() {
        let mut state = DebuggerState::default();
        state.update_call_stack("handler.js", "recurse", 4, 1, 2);
        state.update_call_stack("handler.js", "recurse", 2, 1, 3);
        state.handle_action(action(DebugActionType::StepOut));
        assert_eq!(state.should_break("handler.js", 2), None);
        state.update_call_stack("handler.js", "recurse", 4, 12, 2);
        assert_eq!(
            state.should_break("handler.js", 4),
            Some(DebugBreakReason::Step)
        );
        assert_eq!(state.call_stack.len(), 2);
    }

    #[test]
    fn step_out_handles_multiple_unwound_frames() {
        let mut state = DebuggerState::default();
        state.update_call_stack("handler.js", "recurse", 4, 1, 4);
        state.handle_action(action(DebugActionType::StepOut));
        state.update_call_stack("handler.js", "handler", 12, 1, 1);
        assert_eq!(
            state.should_break("handler.js", 12),
            Some(DebugBreakReason::Step)
        );
        assert_eq!(state.call_stack.len(), 1);
        assert_eq!(state.call_stack[0].name, "handler");
    }

    #[test]
    fn unobserved_frames_are_not_given_invented_metadata() {
        let mut state = DebuggerState::default();
        state.update_call_stack("handler.js", "callback", 4, 1, 3);
        assert_eq!(state.call_stack.len(), 3);
        for frame in &state.call_stack[..2] {
            assert_eq!(frame.name, "Frame metadata unavailable");
            assert!(frame.location.filename.is_empty());
            assert_eq!(frame.location.line, 0);
        }
        state.update_call_stack("other.js", "sibling", 8, 1, 3);
        assert_eq!(state.call_stack.len(), 3);
        assert_eq!(state.call_stack[2].name, "sibling");
        assert_eq!(state.call_stack[2].location.filename, "other.js");
    }

    #[test]
    fn deeper_breakpoints_still_interrupt_step_over_and_step_out() {
        for command in [DebugActionType::StepOver, DebugActionType::StepOut] {
            let mut state = DebuggerState::default();
            state.update_call_stack("handler.js", "recurse", 4, 1, 1);
            state.handle_action(DebugAction {
                action: command,
                breakpoints: vec![DebugBreakpoint {
                    id: 1,
                    filename: "handler.js".to_string(),
                    line: 2,
                    enabled: true,
                }],
            });
            state.update_call_stack("handler.js", "recurse", 2, 1, 2);
            assert_eq!(
                state.should_break("handler.js", 2),
                Some(DebugBreakReason::Breakpoint)
            );
        }
    }

    #[test]
    fn post_call_events_do_not_repeat_source_breakpoints() {
        let mut state = DebuggerState::default();
        state.update_call_stack("handler.js", "caller", 4, 1, 2);
        state.handle_action(DebugAction {
            action: DebugActionType::Continue,
            breakpoints: vec![DebugBreakpoint {
                id: 1,
                filename: "handler.js".to_string(),
                line: 4,
                enabled: true,
            }],
        });
        assert_eq!(state.should_break_after_call(), None);
        assert_eq!(
            state.should_break("handler.js", 4),
            Some(DebugBreakReason::Breakpoint)
        );
        state.handle_action(action(DebugActionType::StepOut));
        assert_eq!(state.should_break_after_call(), None);
        state.update_call_stack("handler.js", "parent", 8, 1, 1);
        assert_eq!(
            state.should_break_after_call(),
            Some(DebugBreakReason::Step)
        );
    }

    #[test]
    fn step_over_ignores_post_call_events_in_the_same_or_deeper_frame() {
        let mut state = DebuggerState::default();
        state.update_call_stack("handler.js", "caller", 4, 1, 2);
        state.handle_action(action(DebugActionType::StepOver));
        state.update_call_stack("handler.js", "leaf", 2, 1, 3);
        assert_eq!(state.should_break_after_call(), None);
        assert_eq!(state.should_break("handler.js", 2), None);
        state.update_call_stack("handler.js", "caller", 4, 1, 2);
        assert_eq!(state.should_break_after_call(), None);
        assert_eq!(
            state.should_break("handler.js", 5),
            Some(DebugBreakReason::Step)
        );
        state.update_call_stack("handler.js", "parent", 8, 1, 1);
        assert_eq!(
            state.should_break_after_call(),
            Some(DebugBreakReason::Step)
        );
    }

    #[test]
    fn engine_post_call_events_cover_call_variants_and_skip_throws() {
        let runtime = rquickjs::Runtime::new().unwrap();
        let context = rquickjs::Context::full(&runtime).unwrap();
        let observed = Rc::new(RefCell::new(Vec::new()));
        let trace_observed = observed.clone();
        let _trace = install_trace(&context, true, move |_, _, function, line, _, flags| {
            if flags & qjs::JS_DEBUG_TRACE_AFTER_CALL != 0 {
                trace_observed
                    .borrow_mut()
                    .push((function.to_string(), line));
            }
            0
        });
        context.with(|context| {
            assert_eq!(context.eval::<i32, _>(
                "function leaf() { return 7; }\nfunction tail() { return leaf(); }\nconst object = { method: function method() { return leaf(); }, tailMethod: function tailMethod() { return this.method(); } };\nfunction Construct() { this.value = leaf(); }\nfunction run() {\nleaf();\nleaf(1, 2, 3, 4);\nobject.method();\nobject.tailMethod();\nnew Construct();\nleaf(...[1, 2]);\nMath.abs(-7);\ntry { (() => { throw 1; })(); } catch (_) {}\nreturn 7;\n}\nrun();\ntail();"
            ).unwrap(), 7);
        });
        let observed = observed.borrow();
        let run_lines: Vec<_> = observed
            .iter()
            .filter(|(function, _)| function == "run")
            .map(|(_, line)| *line)
            .collect();
        assert_eq!(run_lines, vec![6, 7, 8, 9, 10, 11, 12]);
        for expected in [
            ("tail", 2),
            ("method", 3),
            ("tailMethod", 3),
            ("Construct", 4),
        ] {
            assert!(
                observed.contains(&(expected.0.to_string(), expected.1)),
                "missing {expected:?}; observed {observed:?}"
            );
        }
    }

    #[test]
    fn engine_post_call_abort_raises_an_exception() {
        let runtime = rquickjs::Runtime::new().unwrap();
        let context = rquickjs::Context::full(&runtime).unwrap();
        let _trace = install_trace(&context, true, |_, _, _, _, _, flags| {
            if flags & qjs::JS_DEBUG_TRACE_AFTER_CALL != 0 {
                -1
            } else {
                0
            }
        });
        context.with(|context| {
            assert!(context
                .eval::<(), _>("function leaf() { return {}; }\nleaf();")
                .is_err());
            let exception = context.catch();
            let message: String = exception.as_object().unwrap().get("message").unwrap();
            assert_eq!(message, "aborted by debugger");
        });
    }

    #[test]
    fn engine_trace_can_return_to_statement_only_after_post_call_opt_in() {
        let runtime = rquickjs::Runtime::new().unwrap();
        let context = rquickjs::Context::full(&runtime).unwrap();
        let observed = Rc::new(RefCell::new(Vec::new()));
        let script = "function leaf() { return 1; }\nleaf();";
        let mut counts = Vec::new();
        for with_flags in [false, true, false] {
            observed.borrow_mut().clear();
            let trace_observed = observed.clone();
            let _trace = install_trace(&context, with_flags, move |_, _, _, _, _, flags| {
                trace_observed.borrow_mut().push(flags);
                0
            });
            context.with(|context| context.eval::<(), _>(script).unwrap());
            counts.push(observed.borrow().len());
            if with_flags {
                assert!(observed
                    .borrow()
                    .iter()
                    .any(|flags| flags & qjs::JS_DEBUG_TRACE_AFTER_CALL != 0));
            }
        }
        assert_eq!(counts[0], counts[2]);
        assert_eq!(counts[1], counts[0] + 1);
    }

    #[test]
    fn engine_step_over_returns_to_caller_before_a_sibling_call() {
        let runtime = rquickjs::Runtime::new().unwrap();
        let context = rquickjs::Context::full(&runtime).unwrap();
        let state = Rc::new(RefCell::new(DebuggerState::default()));
        state.borrow_mut().first_op = false;
        let started = Rc::new(core::cell::Cell::new(false));
        let stop = Rc::new(RefCell::new(None));
        let trace_state = state.clone();
        let trace_started = started.clone();
        let trace_stop = stop.clone();
        let _trace = install_trace(
            &context,
            true,
            move |context, filename, funcname, line, col, flags| {
                if trace_stop.borrow().is_some() {
                    return 0;
                }
                let mut state = trace_state.borrow_mut();
                state.update_call_stack(
                    filename,
                    funcname,
                    line,
                    col,
                    stack_depth(&context) as usize,
                );
                let after_call = flags & qjs::JS_DEBUG_TRACE_AFTER_CALL != 0;
                if !trace_started.get() && funcname == "first" && line == 2 && !after_call {
                    state.handle_action(action(DebugActionType::StepOver));
                    trace_started.set(true);
                } else if trace_started.get() {
                    let reason = if after_call {
                        state.should_break_after_call()
                    } else {
                        state.should_break(filename, line)
                    };
                    if let Some(reason) = reason {
                        *trace_stop.borrow_mut() = Some((
                            funcname.to_string(),
                            line,
                            state.call_stack.len(),
                            after_call,
                            reason,
                        ));
                    }
                }
                0
            },
        );
        context.with(|context| {
            assert_eq!(context.eval::<i32, _>(
                "function first() {\nreturn 1;\n}\nfunction second() {\nreturn 2;\n}\nfunction caller() {\nconst result = first() + second();\nreturn result;\n}\ncaller();"
            ).unwrap(), 3);
        });
        assert!(started.get());
        assert_eq!(
            *stop.borrow(),
            Some(("caller".to_string(), 8, 2, true, DebugBreakReason::Step))
        );
    }

    #[test]
    fn engine_step_out_returns_to_immediate_factorial_parent() {
        assert_eq!(
            engine_step_out_stop(
                "function factorial(n) {\nif (n <= 1) return 1;\nreturn n * factorial(n - 1);\n}\nconst result = factorial(3);\nglobalThis.answer = result;",
                "factorial",
            ),
            ("factorial".to_string(), Some(2)),
        );
    }

    #[test]
    fn engine_step_out_returns_to_immediate_fibonacci_parent() {
        assert_eq!(
            engine_step_out_stop(
                "function fibonacci(n) {\nif (n <= 1) return n;\nreturn fibonacci(n - 1) + fibonacci(n - 2);\n}\nconst result = fibonacci(3);\nglobalThis.answer = result;",
                "fibonacci",
            ),
            ("fibonacci".to_string(), Some(2)),
        );
    }

    #[test]
    fn engine_step_out_returns_to_factorial_parent_with_following_statement() {
        assert_eq!(
            engine_step_out_stop(
                "function factorial(n) {\nif (n <= 1) return 1;\nconst child = factorial(n - 1);\nreturn n * child;\n}\nconst result = factorial(3);\nglobalThis.answer = result;",
                "factorial",
            ),
            ("factorial".to_string(), Some(2)),
        );
    }

    #[test]
    fn engine_step_out_returns_to_fibonacci_parent_with_following_statement() {
        assert_eq!(
            engine_step_out_stop(
                "function fibonacci(n) {\nif (n <= 1) return n;\nconst left = fibonacci(n - 1);\nconst right = fibonacci(n - 2);\nreturn left + right;\n}\nconst result = fibonacci(3);\nglobalThis.answer = result;",
                "fibonacci",
            ),
            ("fibonacci".to_string(), Some(2)),
        );
    }

    fn engine_step_out_stop(script: &str, function_name: &'static str) -> (String, Option<i32>) {
        let runtime = rquickjs::Runtime::new().unwrap();
        let context = rquickjs::Context::full(&runtime).unwrap();
        let state = Rc::new(RefCell::new(DebuggerState::default()));
        state.borrow_mut().first_op = false;
        let started = Rc::new(core::cell::Cell::new(false));
        let stop = Rc::new(RefCell::new(None));
        let trace_state = state.clone();
        let trace_started = started.clone();
        let trace_stop = stop.clone();
        let _trace = install_trace(
            &context,
            true,
            move |context, filename, funcname, line, col, flags| {
                if trace_stop.borrow().is_some() {
                    return 0;
                }
                let argument = test_argument(&context, 0, "n");
                let mut state = trace_state.borrow_mut();
                state.update_call_stack(
                    filename,
                    funcname,
                    line,
                    col,
                    stack_depth(&context) as usize,
                );
                if !trace_started.get() && funcname == function_name && argument == Some(1) {
                    state.handle_action(action(DebugActionType::StepOut));
                    trace_started.set(true);
                } else if trace_started.get()
                    && if flags & qjs::JS_DEBUG_TRACE_AFTER_CALL != 0 {
                        state.should_break_after_call().is_some()
                    } else {
                        state.should_break(filename, line).is_some()
                    }
                {
                    *trace_stop.borrow_mut() = Some((funcname.to_string(), argument));
                }
                0
            },
        );
        context.with(|context| context.eval::<(), _>(script).unwrap());
        assert!(started.get(), "recursive child was not reached");
        let observed = stop.borrow().clone();
        observed.expect("step-out did not stop at any subsequent engine trace")
    }

    #[test]
    fn engine_depth_matches_recursive_variable_levels() {
        let runtime = rquickjs::Runtime::new().unwrap();
        let context = rquickjs::Context::full(&runtime).unwrap();
        let state = Rc::new(RefCell::new(DebuggerState::default()));
        let observed = Rc::new(RefCell::new(Vec::new()));
        let trace_state = state.clone();
        let trace_observed = observed.clone();
        let _trace = install_trace(
            &context,
            false,
            move |context, filename, funcname, line, col, _| {
                let depth = stack_depth(&context) as usize;
                let mut state = trace_state.borrow_mut();
                state.update_call_stack(filename, funcname, line, col, depth);
                if funcname == "recurse" {
                    let mut arguments = Vec::new();
                    for (level, frame) in state.call_stack.iter().rev().enumerate() {
                        if frame.name == "recurse" {
                            arguments.push(test_argument(&context, level as i32, "n").unwrap());
                        }
                    }
                    trace_observed.borrow_mut().push(arguments);
                }
                0
            },
        );
        context.with(|context| {
            context.eval::<(), _>(
                "function recurse(n) {\nif (n === 0) return 0;\nconst child = recurse(n - 1);\nreturn child + 1;\n}\nrecurse(3);",
            ).unwrap();
        });
        assert!(observed
            .borrow()
            .iter()
            .any(|arguments| arguments == &[0, 1, 2, 3]));
    }
}
