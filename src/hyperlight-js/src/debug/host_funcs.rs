/*
Copyright 2025  The Hyperlight Authors.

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

//! DAP host functions for guest-to-host debug communication.
//!
//! This module provides the host function that guests call to report debug events
//! (like hitting breakpoints) and receive debugger commands (like continue/step).

// Re-export the shared types from hyperlight-js-common so that the rest of
// the host crate (and downstream users) can keep importing from here.
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};

pub use hyperlight_js_common::dap::{
    DebugAction, DebugActionType, DebugBreakEvent, DebugBreakReason, DebugBreakpoint,
    DebugLocation, DebugStackFrame, DebugVariable,
};
pub use hyperlight_js_common::debug_wire::DEBUG_EXCHANGE_FUNC_NAME;
use hyperlight_js_common::debug_wire::{
    DebugInspection, DebugInspectionResult, DebugValue, DebugVariableTarget, HostDebugMessage,
};

use super::comm::DapCommChannel;
use super::messages::{DapRequest, DapResponse, SourceLocation, StackFrame, StopReason, Variable};

pub(super) const LOCALS_REFERENCE_OFFSET: u32 = 1000;
pub(super) const LIVE_REFERENCE_START: u32 = 1 << 30;

#[derive(Debug)]
pub(super) struct Pause {
    pub event: DebugBreakEvent,
    pub pending: Option<InspectionKind>,
    references: HashMap<u32, DebugVariableTarget>,
    targets: HashMap<DebugVariableTarget, u32>,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum InspectionKind {
    Variables,
    Evaluate,
}

impl Pause {
    pub fn new(event: DebugBreakEvent) -> Self {
        Self {
            event,
            pending: None,
            references: HashMap::new(),
            targets: HashMap::new(),
        }
    }

    fn frame_level(&self, id: u32) -> Option<u32> {
        self.event
            .stack_frames
            .iter()
            .position(|f| f.id == id)
            .map(|level| level as u32)
    }

    fn target(&self, reference: u32) -> Option<DebugVariableTarget> {
        if reference >= LIVE_REFERENCE_START {
            self.references.get(&reference).copied()
        } else {
            let frame = reference.checked_sub(LOCALS_REFERENCE_OFFSET)?;
            self.frame_level(frame).map(DebugVariableTarget::Locals)
        }
    }

    fn reference(&mut self, target: DebugVariableTarget, next: &AtomicU32) -> Result<u32, String> {
        if let Some(reference) = self.targets.get(&target) {
            return Ok(*reference);
        }
        let reference = next
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| {
                (id <= i32::MAX as u32).then_some(id + 1)
            })
            .map_err(|_| "Debugger variable references exhausted.".to_string())?;
        self.references.insert(reference, target);
        self.targets.insert(target, reference);
        Ok(reference)
    }

    pub fn finish(
        &mut self,
        result: DebugInspectionResult,
        next: &AtomicU32,
    ) -> Option<DapResponse> {
        let kind = self.pending.take()?;
        let mut convert = |value: DebugValue| {
            let variables_reference = match value.object {
                Some(object) => self.reference(DebugVariableTarget::Object(object), next)?,
                None => 0,
            };
            Ok::<_, String>(Variable {
                name: value.name,
                value: value.value,
                type_name: value.type_name,
                variables_reference,
            })
        };
        let response = match (kind, result) {
            (InspectionKind::Variables, DebugInspectionResult::Variables(values)) => values
                .into_iter()
                .map(&mut convert)
                .collect::<Result<Vec<_>, _>>()
                .map(|variables| DapResponse::Variables { variables }),
            (InspectionKind::Evaluate, DebugInspectionResult::Evaluated(value)) => convert(value)
                .map(|value| DapResponse::Evaluate {
                    result: value.value,
                    type_name: value.type_name,
                    variables_reference: value.variables_reference,
                }),
            (_, DebugInspectionResult::Error(message)) => Err(message),
            _ => Err("Unexpected guest inspection result.".into()),
        };
        Some(response.unwrap_or_else(|message| DapResponse::Error { message }))
    }
}

#[derive(Debug, Default)]
pub(super) struct BreakpointState {
    by_file: std::collections::HashMap<String, Vec<DebugBreakpoint>>,
    next_id: u32,
}

impl BreakpointState {
    pub(super) fn snapshot(&self) -> Vec<DebugBreakpoint> {
        self.by_file.values().flatten().cloned().collect()
    }
}

// ---------------------------------------------------------------------------
// Conversions from shared types → internal DAP-server types
// ---------------------------------------------------------------------------

impl From<DebugBreakReason> for StopReason {
    fn from(reason: DebugBreakReason) -> Self {
        match reason {
            DebugBreakReason::Entry => StopReason::Entry,
            DebugBreakReason::Breakpoint => StopReason::Breakpoint,
            DebugBreakReason::Step => StopReason::Step,
            DebugBreakReason::Pause => StopReason::Pause,
            DebugBreakReason::Exception => StopReason::Exception,
        }
    }
}

impl From<DebugLocation> for SourceLocation {
    fn from(loc: DebugLocation) -> Self {
        SourceLocation {
            filename: loc.filename,
            function_name: loc.function_name,
            line: loc.line,
            column: loc.column,
        }
    }
}

impl From<DebugStackFrame> for StackFrame {
    fn from(frame: DebugStackFrame) -> Self {
        StackFrame {
            id: frame.id,
            name: frame.name,
            location: frame.location.into(),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum CommandMode<'a> {
    Paused(&'a AtomicU32),
    Configure,
    Poll,
}

pub(super) fn handle_debug_commands(
    channel: &DapCommChannel<DapResponse, DapRequest>,
    mut pause: Option<&mut Pause>,
    breakpoints: &mut BreakpointState,
    notify_stop: bool,
    mode: CommandMode<'_>,
) -> HostDebugMessage {
    // Convert and send the stopped event to DAP server
    if notify_stop
        && let Some(event) = pause.as_ref().map(|pause| &pause.event)
        && let Err(e) = channel.send(DapResponse::Stopped {
            reason: event.reason.into(),
            location: event.location.clone().into(),
            hit_breakpoint_ids: None,
            exception_text: event.exception_message.clone(),
        })
    {
        log::error!("Failed to send stopped event to DAP server: {:?}", e);
        *breakpoints = BreakpointState::default();
        return HostDebugMessage::Resume(DebugActionType::Disconnect);
    }

    // Wait for debugger commands
    loop {
        let event = pause.as_ref().map(|pause| &pause.event);
        let request = if matches!(mode, CommandMode::Poll) {
            match channel.try_recv() {
                Ok(request) => Ok(request),
                Err(crossbeam_channel::TryRecvError::Empty) => return HostDebugMessage::Run,
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    Err(super::DapError::ChannelRecvError)
                }
            }
        } else {
            channel.recv()
        };
        match request {
            Ok(request)
                if event.is_none()
                    && matches!(
                        request,
                        DapRequest::StackTrace { .. }
                            | DapRequest::Scopes { .. }
                            | DapRequest::Variables { .. }
                            | DapRequest::VariablePage { .. }
                            | DapRequest::Evaluate { .. }
                    ) =>
            {
                let _ = channel.send(DapResponse::Error {
                    message: "The guest has not stopped.".to_string(),
                });
            }
            Ok(request) => match request {
                DapRequest::Initialize => {
                    *breakpoints = BreakpointState::default();
                }
                DapRequest::ConfigurationDone if matches!(mode, CommandMode::Configure) => {
                    let _ = channel.send(DapResponse::Continued);
                    return HostDebugMessage::Resume(DebugActionType::Continue);
                }
                DapRequest::Continue
                | DapRequest::Next
                | DapRequest::StepIn
                | DapRequest::StepOut
                    if event.is_none() => {}
                request @ (DapRequest::Continue
                | DapRequest::Next
                | DapRequest::StepIn
                | DapRequest::StepOut) => {
                    let action = match request {
                        DapRequest::Next => DebugActionType::StepOver,
                        DapRequest::StepIn => DebugActionType::StepInto,
                        DapRequest::StepOut => DebugActionType::StepOut,
                        _ => DebugActionType::Continue,
                    };
                    let _ = channel.send(DapResponse::Continued);
                    return HostDebugMessage::Resume(action);
                }
                DapRequest::Pause if matches!(mode, CommandMode::Poll) => {
                    return HostDebugMessage::Pause
                }
                DapRequest::Disconnect { .. } => {
                    let _ = channel.send(DapResponse::Disconnected);
                    *breakpoints = BreakpointState::default();
                    return HostDebugMessage::Resume(DebugActionType::Disconnect);
                }
                DapRequest::SetBreakpoints { source_path, lines } => {
                    // Replace all breakpoints for this source file
                    // (DAP spec: setBreakpoints replaces, not accumulates).
                    let file_bps: Vec<DebugBreakpoint> = lines
                        .iter()
                        .map(|&line| {
                            breakpoints.next_id += 1;
                            DebugBreakpoint {
                                id: breakpoints.next_id,
                                filename: source_path.clone(),
                                line,
                                enabled: true,
                            }
                        })
                        .collect();
                    breakpoints.by_file.insert(source_path, file_bps);
                    // NOTE: The DAP server synthesizes the `setBreakpoints`
                    // response to the client itself and does not read a reply
                    // here. Sending one would leave an unconsumed message in
                    // the channel that desyncs subsequent request/response
                    // exchanges (e.g. stackTrace would receive it by mistake).
                    return HostDebugMessage::SetBreakpoints(breakpoints.snapshot());
                }
                DapRequest::SetBreakpointsWithIds {
                    source_path,
                    breakpoints: configured,
                } => {
                    for breakpoint in &configured {
                        breakpoints.next_id = breakpoints.next_id.max(breakpoint.id);
                    }
                    breakpoints.by_file.insert(source_path, configured);
                    return HostDebugMessage::SetBreakpoints(breakpoints.snapshot());
                }
                DapRequest::StackTrace {
                    start_frame,
                    levels,
                } => {
                    let event = event.unwrap();
                    let total_frames = event.stack_frames.len() as u32;
                    let frames = event
                        .stack_frames
                        .iter()
                        .skip(start_frame.unwrap_or(0) as usize)
                        .take(levels.filter(|levels| *levels != 0).unwrap_or(total_frames) as usize)
                        .cloned()
                        .map(Into::into)
                        .collect();
                    let _ = channel.send(DapResponse::StackTrace {
                        frames,
                        total_frames,
                    });
                }
                DapRequest::Scopes { frame_id } => {
                    let Some(variables_reference) = event
                        .unwrap()
                        .stack_frames
                        .iter()
                        .find(|frame| frame.id == frame_id)
                        .and_then(|frame| frame.id.checked_add(LOCALS_REFERENCE_OFFSET))
                    else {
                        let _ = channel.send(DapResponse::Error {
                            message: format!("Invalid frame ID: {frame_id}"),
                        });
                        continue;
                    };
                    let mut scopes = vec![super::messages::Scope {
                        name: "Locals".to_string(),
                        variables_reference,
                        expensive: false,
                    }];
                    if let CommandMode::Paused(next) = mode {
                        let pause = pause.as_mut().unwrap();
                        let target =
                            DebugVariableTarget::Closure(pause.frame_level(frame_id).unwrap());
                        match pause.reference(target, next) {
                            Ok(variables_reference) => scopes.push(super::messages::Scope {
                                name: "Closure".into(),
                                variables_reference,
                                expensive: false,
                            }),
                            Err(message) => {
                                let _ = channel.send(DapResponse::Error { message });
                                continue;
                            }
                        }
                    }
                    let _ = channel.send(DapResponse::Scopes { scopes });
                }
                request @ (DapRequest::Variables { .. } | DapRequest::VariablePage { .. }) => {
                    let (variables_reference, start, count) = match request {
                        DapRequest::VariablePage {
                            variables_reference,
                            start,
                            count,
                        } => (variables_reference, start, count),
                        DapRequest::Variables {
                            variables_reference,
                        } => (variables_reference, 0, None),
                        _ => unreachable!(),
                    };
                    let pause = pause.as_mut().unwrap();
                    let Some(target) = pause.target(variables_reference) else {
                        let _ = channel.send(DapResponse::Error {
                            message: format!("Invalid variables reference: {variables_reference}"),
                        });
                        continue;
                    };
                    pause.pending = Some(InspectionKind::Variables);
                    return HostDebugMessage::Inspect(DebugInspection::Variables {
                        target,
                        start,
                        count,
                    });
                }
                DapRequest::Evaluate {
                    frame_id,
                    expression,
                    ..
                } => {
                    let pause = pause.as_mut().unwrap();
                    let frame = match frame_id {
                        Some(id) => pause.frame_level(id),
                        None => (!pause.event.stack_frames.is_empty()).then_some(0),
                    };
                    let Some(frame) = frame else {
                        let _ = channel.send(DapResponse::Error {
                            message: format!("Invalid frame ID: {frame_id:?}"),
                        });
                        continue;
                    };
                    pause.pending = Some(InspectionKind::Evaluate);
                    return HostDebugMessage::Inspect(DebugInspection::Evaluate {
                        frame,
                        expression,
                    });
                }
                _ => {
                    // Ignore other requests while stopped
                    log::debug!("Ignoring DAP request while stopped: {:?}", request);
                }
            },
            Err(e) => {
                log::error!("Error receiving from DAP channel: {:?}", e);
                *breakpoints = BreakpointState::default();
                return HostDebugMessage::Resume(DebugActionType::Disconnect);
            }
        }
    }
}
