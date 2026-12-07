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

//! DAP debug context for sharing between host function and sandbox.

use std::sync::atomic::AtomicU32;
use std::sync::{Arc, Mutex};

use hyperlight_js_common::debug_wire::{
    decode_envelope, encode_envelope, DebugEnvelope, DebugWireError, GuestDebugMessage,
    HostDebugMessage,
};

use super::comm::DapCommChannel;
use super::host_funcs::{
    handle_debug_commands, BreakpointState, CommandMode, DebugActionType, DebugBreakEvent, Pause,
    LIVE_REFERENCE_START, LOCALS_REFERENCE_OFFSET,
};
use super::messages::{DapRequest, DapResponse};

#[derive(Debug, Default)]
struct ProtocolState {
    session_id: Option<u32>,
    next_sequence: u32,
    pause: Option<Pause>,
    configuring: bool,
    reinstall_breakpoints: bool,
}

/// Shared context for DAP debugging.
///
/// This structure is shared between the registered host function and the sandbox.
/// It holds the DAP communication channel which is populated during sandbox evolution.
#[derive(Debug)]
pub struct DapContext {
    /// The DAP communication channel (set during sandbox evolution)
    channel: Mutex<Option<DapCommChannel<DapResponse, DapRequest>>>,
    protocol: Mutex<ProtocolState>,
    breakpoints: Mutex<BreakpointState>,
    next_frame_id: Mutex<u32>,
    next_variable_reference: AtomicU32,
}

impl Default for DapContext {
    fn default() -> Self {
        Self::new()
    }
}

impl DapContext {
    /// Creates a new empty DAP context.
    pub fn new() -> Self {
        Self {
            channel: Mutex::new(None),
            protocol: Mutex::new(ProtocolState::default()),
            breakpoints: Mutex::new(BreakpointState::default()),
            next_frame_id: Mutex::new(0),
            next_variable_reference: AtomicU32::new(LIVE_REFERENCE_START),
        }
    }

    fn assign_frame_ids(
        &self,
        mut event: DebugBreakEvent,
    ) -> Result<DebugBreakEvent, DebugWireError> {
        let exhausted = || DebugWireError::new("Debugger inspection handles exhausted.");
        let count = u32::try_from(event.stack_frames.len()).map_err(|_| exhausted())?;
        let mut next = self.next_frame_id.lock().unwrap();
        let end = next
            .checked_add(count)
            .filter(|end| *end <= LIVE_REFERENCE_START - LOCALS_REFERENCE_OFFSET)
            .ok_or_else(exhausted)?;
        for (index, frame) in event.stack_frames.iter_mut().enumerate() {
            frame.id = *next + index as u32;
        }
        *next = end;
        Ok(event)
    }

    /// Sets the DAP channel. Called during sandbox evolution.
    pub fn set_channel(&self, channel: DapCommChannel<DapResponse, DapRequest>) {
        let mut guard = self.channel.lock().unwrap();
        *self.breakpoints.lock().unwrap() = BreakpointState::default();
        let mut protocol = self.protocol.lock().unwrap();
        protocol.pause = None;
        protocol.configuring = false;
        protocol.reinstall_breakpoints = false;
        *guard = Some(channel);
    }

    /// Checks if the DAP channel is connected.
    pub fn is_connected(&self) -> bool {
        self.channel.lock().unwrap().is_some()
    }

    fn handle_paused_commands(&self, mut pause: Pause, notify_stop: bool) -> HostDebugMessage {
        let channel = self.channel.lock().unwrap();
        let message = if let Some(channel) = channel.as_ref() {
            handle_debug_commands(
                channel,
                Some(&mut pause),
                &mut self.breakpoints.lock().unwrap(),
                notify_stop,
                CommandMode::Paused(&self.next_variable_reference),
            )
        } else {
            HostDebugMessage::Resume(DebugActionType::Disconnect)
        };
        if matches!(
            message,
            HostDebugMessage::SetBreakpoints(_) | HostDebugMessage::Inspect(_)
        ) {
            self.protocol.lock().unwrap().pause = Some(pause);
        }
        message
    }

    fn take_breakpoint_reinstall(&self) -> Option<HostDebugMessage> {
        let reinstall = std::mem::take(&mut self.protocol.lock().unwrap().reinstall_breakpoints);
        reinstall
            .then(|| HostDebugMessage::SetBreakpoints(self.breakpoints.lock().unwrap().snapshot()))
    }

    fn handle_running_commands(&self, mode: CommandMode<'_>) -> HostDebugMessage {
        let channel = self.channel.lock().unwrap();
        let message = if let Some(channel) = channel.as_ref() {
            handle_debug_commands(
                channel,
                None,
                &mut self.breakpoints.lock().unwrap(),
                false,
                mode,
            )
        } else {
            HostDebugMessage::Resume(DebugActionType::Disconnect)
        };
        if matches!(mode, CommandMode::Configure) {
            self.protocol.lock().unwrap().configuring =
                matches!(message, HostDebugMessage::SetBreakpoints(_));
        }
        message
    }

    /// Decodes one guest message and returns the correlated binary response.
    pub fn exchange(&self, request: &[u8]) -> Result<Vec<u8>, DebugWireError> {
        let request: DebugEnvelope<GuestDebugMessage> = decode_envelope(request)?;

        {
            let mut protocol = self.protocol.lock().unwrap();
            if let Some(session_id) = protocol.session_id
                && session_id != request.session_id
            {
                return encode_envelope(&DebugEnvelope::new(
                    request.session_id,
                    request.sequence,
                    HostDebugMessage::ProtocolError {
                        message: format!(
                            "debug session changed from {session_id} to {}",
                            request.session_id
                        ),
                        expected_sequence: None,
                    },
                ));
            }
            if request.sequence != protocol.next_sequence {
                protocol.reinstall_breakpoints = true;
                return encode_envelope(&DebugEnvelope::new(
                    request.session_id,
                    request.sequence,
                    HostDebugMessage::ProtocolError {
                        message: format!(
                            "unexpected debug sequence {}; expected {}",
                            request.sequence, protocol.next_sequence
                        ),
                        expected_sequence: Some(protocol.next_sequence),
                    },
                ));
            }
        }

        let message = match request.message {
            GuestDebugMessage::Configure => self.handle_running_commands(CommandMode::Configure),
            GuestDebugMessage::Poll => self
                .take_breakpoint_reinstall()
                .unwrap_or_else(|| self.handle_running_commands(CommandMode::Poll)),
            GuestDebugMessage::Stopped(event) => {
                self.handle_paused_commands(Pause::new(self.assign_frame_ids(event)?), true)
            }
            GuestDebugMessage::Inspected(result) => {
                let pause = self.protocol.lock().unwrap().pause.take();
                if let Some(mut pause) = pause
                    && let Some(response) = pause.finish(result, &self.next_variable_reference)
                {
                    let sent = self
                        .channel
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|channel| channel.send(response).is_ok());
                    if sent {
                        self.handle_paused_commands(pause, false)
                    } else {
                        HostDebugMessage::Resume(DebugActionType::Disconnect)
                    }
                } else {
                    HostDebugMessage::ProtocolError {
                        message: "Guest returned an inspection result with no pending request."
                            .into(),
                        expected_sequence: None,
                    }
                }
            }
            GuestDebugMessage::BreakpointsInstalled(breakpoints) => {
                let delivered = self
                    .channel
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|channel| {
                        channel
                            .send(DapResponse::BreakpointsInstalled { breakpoints })
                            .is_ok()
                    });
                if delivered {
                    let paused = self.protocol.lock().unwrap().pause.take();
                    if let Some(event) = paused {
                        self.handle_paused_commands(event, false)
                    } else if self.protocol.lock().unwrap().configuring {
                        self.handle_running_commands(CommandMode::Configure)
                    } else {
                        HostDebugMessage::Acknowledged
                    }
                } else {
                    HostDebugMessage::ProtocolError {
                        message: "Debugger channel unavailable for breakpoint confirmation.".into(),
                        expected_sequence: None,
                    }
                }
            }
        };
        let accepted = !matches!(message, HostDebugMessage::ProtocolError { .. });
        let response = encode_envelope(&DebugEnvelope::new(
            request.session_id,
            request.sequence,
            message,
        ))?;

        if accepted {
            let mut protocol = self.protocol.lock().unwrap();
            protocol.session_id = Some(request.session_id);
            protocol.next_sequence = protocol.next_sequence.wrapping_add(1);
        }
        Ok(response)
    }
}

/// Shared reference to DAP context.
pub type SharedDapContext = Arc<DapContext>;

/// Creates a new shared DAP context.
pub fn create_shared_dap_context() -> SharedDapContext {
    Arc::new(DapContext::new())
}

#[cfg(test)]
mod tests {
    use hyperlight_js_common::dap::DebugAction;
    use hyperlight_js_common::debug_wire::{DebugInspection, DebugInspectionResult, DebugValue};

    use super::*;
    use crate::debug::host_funcs::{
        DebugBreakReason, DebugLocation, DebugStackFrame, DebugVariable,
    };

    fn exchange(
        context: &DapContext,
        sequence: u32,
        message: GuestDebugMessage,
    ) -> HostDebugMessage {
        let bytes = encode_envelope(&DebugEnvelope::new(7, sequence, message)).unwrap();
        decode_envelope(&context.exchange(&bytes).unwrap())
            .unwrap()
            .message
    }

    fn marker() -> DebugValue {
        DebugValue {
            name: "marker".into(),
            value: "7".into(),
            type_name: Some("number".into()),
            object: None,
        }
    }

    fn resume(
        context: &DapContext,
        server: &DapCommChannel<DapRequest, DapResponse>,
        request: DapRequest,
    ) -> DebugAction {
        server.send(request).unwrap();
        let next_sequence = || context.protocol.lock().unwrap().next_sequence;
        let mut response = exchange(
            context,
            next_sequence(),
            GuestDebugMessage::Stopped(DebugBreakEvent {
                reason: DebugBreakReason::Step,
                location: DebugLocation::default(),
                stack_frames: vec![],
                exception_message: None,
            }),
        );
        assert!(matches!(
            server.recv().unwrap(),
            DapResponse::Stopped { .. }
        ));
        while matches!(response, HostDebugMessage::SetBreakpoints(_)) {
            response = exchange(
                context,
                next_sequence(),
                GuestDebugMessage::BreakpointsInstalled(vec![]),
            );
            assert!(matches!(
                server.recv().unwrap(),
                DapResponse::BreakpointsInstalled { .. }
            ));
        }
        let HostDebugMessage::Resume(action) = response else {
            panic!("expected resume, got {response:?}");
        };
        if action == DebugActionType::Disconnect {
            assert!(matches!(server.recv().unwrap(), DapResponse::Disconnected));
        } else {
            assert!(matches!(server.recv().unwrap(), DapResponse::Continued));
        }
        DebugAction {
            action,
            breakpoints: context.breakpoints.lock().unwrap().snapshot(),
        }
    }

    #[test]
    fn rejected_exchange_does_not_consume_the_guest_sequence() {
        let context = DapContext::new();
        let request = DebugEnvelope::new(7, 0, GuestDebugMessage::BreakpointsInstalled(vec![]));
        let bytes = encode_envelope(&request).unwrap();
        let response = context.exchange(&bytes).unwrap();
        let response: DebugEnvelope<HostDebugMessage> = decode_envelope(&response).unwrap();
        assert!(matches!(
            response.message,
            HostDebugMessage::ProtocolError { .. }
        ));
        assert_eq!(context.protocol.lock().unwrap().next_sequence, 0);

        let (server, guest) = DapCommChannel::unbounded();
        context.set_channel(guest);
        let response = context.exchange(&bytes).unwrap();
        let response: DebugEnvelope<HostDebugMessage> = decode_envelope(&response).unwrap();
        assert!(matches!(response.message, HostDebugMessage::Acknowledged));
        assert_eq!(context.protocol.lock().unwrap().next_sequence, 1);
        assert!(matches!(
            server.recv().unwrap(),
            DapResponse::BreakpointsInstalled { .. }
        ));
    }

    #[test]
    fn running_polls_deliver_control_and_detach_without_waiting() {
        let context = DapContext::new();
        let (server, guest) = DapCommChannel::unbounded();
        context.set_channel(guest);
        assert!(matches!(
            exchange(&context, 0, GuestDebugMessage::Poll),
            HostDebugMessage::Run
        ));
        server.send(DapRequest::Pause).unwrap();
        assert!(matches!(
            exchange(&context, 1, GuestDebugMessage::Poll),
            HostDebugMessage::Pause
        ));
        drop(server);
        assert!(matches!(
            exchange(&context, 2, GuestDebugMessage::Poll),
            HostDebugMessage::Resume(DebugActionType::Disconnect)
        ));
    }

    #[test]
    fn sequence_recovery_reinstalls_breakpoints_on_the_next_running_poll() {
        let context = DapContext::new();
        let (server, guest) = DapCommChannel::unbounded();
        context.set_channel(guest);
        server
            .send(DapRequest::SetBreakpoints {
                source_path: "handler.js".into(),
                lines: vec![4],
            })
            .unwrap();
        let HostDebugMessage::SetBreakpoints(installed) =
            exchange(&context, 0, GuestDebugMessage::Poll)
        else {
            panic!("expected configured breakpoint");
        };
        assert!(matches!(
            exchange(
                &context,
                1,
                GuestDebugMessage::BreakpointsInstalled(installed)
            ),
            HostDebugMessage::Acknowledged
        ));
        assert!(matches!(
            exchange(&context, 0, GuestDebugMessage::Poll),
            HostDebugMessage::ProtocolError {
                expected_sequence: Some(2),
                ..
            }
        ));
        assert!(matches!(
            exchange(&context, 2, GuestDebugMessage::Poll),
            HostDebugMessage::SetBreakpoints(breakpoints)
                if breakpoints.len() == 1 && breakpoints[0].line == 4
        ));
    }

    #[test]
    fn inspection_handle_allocation_survives_channel_reset_and_never_wraps() {
        let context = DapContext::new();
        let frame = DebugStackFrame {
            id: u32::MAX,
            name: "handler".into(),
            location: DebugLocation::default(),
            variables: vec![],
        };
        let mut event = DebugBreakEvent {
            reason: DebugBreakReason::Step,
            location: DebugLocation::default(),
            stack_frames: vec![frame.clone(), frame],
            exception_message: None,
        };
        let first = context.assign_frame_ids(event.clone()).unwrap();
        assert_eq!(first.stack_frames[0].id, 0);
        assert_eq!(first.stack_frames[1].id, 1);
        let (_server, guest) = DapCommChannel::unbounded();
        context.set_channel(guest);
        let second = context.assign_frame_ids(event.clone()).unwrap();
        assert_eq!(second.stack_frames[0].id, 2);
        assert_eq!(second.stack_frames[1].id, 3);

        let last_frame_id = LIVE_REFERENCE_START - LOCALS_REFERENCE_OFFSET - 1;
        *context.next_frame_id.lock().unwrap() = last_frame_id;
        assert!(context.assign_frame_ids(event.clone()).is_err());
        assert_eq!(*context.next_frame_id.lock().unwrap(), last_frame_id);
        event.stack_frames.truncate(1);
        let last = context.assign_frame_ids(event.clone()).unwrap();
        assert_eq!(last.stack_frames[0].id, last_frame_id);
        assert_eq!(
            last.stack_frames[0].id + super::super::host_funcs::LOCALS_REFERENCE_OFFSET,
            LIVE_REFERENCE_START - 1
        );
        assert!(context.assign_frame_ids(event).is_err());
        assert_eq!(*context.next_frame_id.lock().unwrap(), last_frame_id + 1);
    }

    #[test]
    fn inspection_handles_from_a_previous_stop_are_rejected() {
        let context = DapContext::new();
        let (server, guest) = DapCommChannel::unbounded();
        context.set_channel(guest);
        for sequence in [0, 3] {
            server
                .send(DapRequest::StackTrace {
                    start_frame: None,
                    levels: None,
                })
                .unwrap();
            server.send(DapRequest::Scopes { frame_id: 0 }).unwrap();
            server
                .send(DapRequest::Evaluate {
                    expression: "marker".into(),
                    frame_id: Some(0),
                    context: None,
                })
                .unwrap();
            server
                .send(DapRequest::Variables {
                    variables_reference: 1000,
                })
                .unwrap();
            server.send(DapRequest::Continue).unwrap();
            let stopped = DebugEnvelope::new(
                7,
                sequence,
                GuestDebugMessage::Stopped(DebugBreakEvent {
                    reason: DebugBreakReason::Step,
                    location: DebugLocation::default(),
                    stack_frames: vec![DebugStackFrame {
                        id: 0,
                        name: "handler".into(),
                        location: DebugLocation::default(),
                        variables: vec![DebugVariable {
                            name: "marker".into(),
                            value: sequence.to_string(),
                            type_name: None,
                        }],
                    }],
                    exception_message: None,
                }),
            );
            let response = context
                .exchange(&encode_envelope(&stopped).unwrap())
                .unwrap();
            let response: DebugEnvelope<HostDebugMessage> = decode_envelope(&response).unwrap();
            assert!(matches!(
                server.recv().unwrap(),
                DapResponse::Stopped { .. }
            ));
            let DapResponse::StackTrace { frames, .. } = server.recv().unwrap() else {
                panic!("expected a stack trace");
            };
            if sequence == 0 {
                assert_eq!(frames[0].id, 0);
                assert!(matches!(server.recv().unwrap(), DapResponse::Scopes { .. }));
                assert!(matches!(
                    response.message,
                    HostDebugMessage::Inspect(DebugInspection::Evaluate { frame: 0, .. })
                ));
                assert!(matches!(
                    exchange(
                        &context,
                        1,
                        GuestDebugMessage::Inspected(DebugInspectionResult::Evaluated(marker()))
                    ),
                    HostDebugMessage::Inspect(DebugInspection::Variables { .. })
                ));
                assert!(matches!(
                    server.recv().unwrap(),
                    DapResponse::Evaluate { .. }
                ));
                assert!(matches!(
                    exchange(
                        &context,
                        2,
                        GuestDebugMessage::Inspected(DebugInspectionResult::Variables(vec![
                            marker()
                        ]))
                    ),
                    HostDebugMessage::Resume(DebugActionType::Continue)
                ));
                assert!(matches!(
                    server.recv().unwrap(),
                    DapResponse::Variables { .. }
                ));
            } else {
                assert!(matches!(
                    response.message,
                    HostDebugMessage::Resume(DebugActionType::Continue)
                ));
                for request in ["scopes", "evaluate", "variables"] {
                    assert!(
                        matches!(server.recv().unwrap(), DapResponse::Error { message } if message.contains("Invalid")),
                        "{request} accepted a handle from a previous stop"
                    );
                }
                assert_ne!(frames[0].id, 0);
            }
            assert!(matches!(server.recv().unwrap(), DapResponse::Continued));
            assert!(server.is_empty());
        }
    }

    #[test]
    fn invalid_inspection_handles_return_errors_without_losing_the_stop() {
        let context = DapContext::new();
        let (server, guest) = DapCommChannel::unbounded();
        context.set_channel(guest);
        for frame_id in [u32::MAX, 1] {
            server.send(DapRequest::Scopes { frame_id }).unwrap();
            server
                .send(DapRequest::Evaluate {
                    expression: "marker".into(),
                    frame_id: Some(frame_id),
                    context: None,
                })
                .unwrap();
        }
        for variables_reference in [0, 1, 999, 1001, u32::MAX] {
            server
                .send(DapRequest::Variables {
                    variables_reference,
                })
                .unwrap();
        }
        server.send(DapRequest::Scopes { frame_id: 0 }).unwrap();
        server
            .send(DapRequest::Variables {
                variables_reference: 1000,
            })
            .unwrap();
        server.send(DapRequest::Continue).unwrap();
        let stopped = DebugEnvelope::new(
            7,
            0,
            GuestDebugMessage::Stopped(DebugBreakEvent {
                reason: DebugBreakReason::Entry,
                location: DebugLocation::default(),
                stack_frames: vec![DebugStackFrame {
                    id: 0,
                    name: "handler".into(),
                    location: DebugLocation::default(),
                    variables: vec![DebugVariable {
                        name: "marker".into(),
                        value: "7".into(),
                        type_name: Some("number".into()),
                    }],
                }],
                exception_message: None,
            }),
        );

        let response = context
            .exchange(&encode_envelope(&stopped).unwrap())
            .unwrap();
        let response: DebugEnvelope<HostDebugMessage> = decode_envelope(&response).unwrap();
        assert!(matches!(
            response.message,
            HostDebugMessage::Inspect(DebugInspection::Variables { .. })
        ));
        assert!(matches!(
            server.recv().unwrap(),
            DapResponse::Stopped { .. }
        ));
        for _ in 0..9 {
            assert!(
                matches!(server.recv().unwrap(), DapResponse::Error { message } if !message.is_empty())
            );
        }
        assert!(
            matches!(server.recv().unwrap(), DapResponse::Scopes { scopes } if scopes.len() == 2 && scopes[0].variables_reference == 1000)
        );
        assert!(matches!(
            exchange(
                &context,
                1,
                GuestDebugMessage::Inspected(DebugInspectionResult::Variables(vec![marker()]))
            ),
            HostDebugMessage::Resume(DebugActionType::Continue)
        ));
        assert!(
            matches!(server.recv().unwrap(), DapResponse::Variables { variables } if variables.len() == 1 && variables[0].name == "marker" && variables[0].value == "7")
        );
        assert!(matches!(server.recv().unwrap(), DapResponse::Continued));
        assert!(server.is_empty());
    }

    #[test]
    fn guest_installation_notification_is_correlated_and_preserves_ids() {
        let context = DapContext::new();
        let (server, guest) = DapCommChannel::unbounded();
        context.set_channel(guest);
        server
            .send(DapRequest::SetBreakpointsWithIds {
                source_path: "handler.js".into(),
                breakpoints: vec![super::super::host_funcs::DebugBreakpoint {
                    id: 42,
                    filename: "handler.js".into(),
                    line: 4,
                    enabled: true,
                }],
            })
            .unwrap();
        server.send(DapRequest::Continue).unwrap();
        let stopped = DebugEnvelope::new(
            7,
            0,
            GuestDebugMessage::Stopped(DebugBreakEvent {
                reason: DebugBreakReason::Entry,
                location: DebugLocation::default(),
                stack_frames: vec![],
                exception_message: None,
            }),
        );
        let response = context
            .exchange(&encode_envelope(&stopped).unwrap())
            .unwrap();
        let response: DebugEnvelope<HostDebugMessage> = decode_envelope(&response).unwrap();
        let HostDebugMessage::SetBreakpoints(breakpoints) = response.message else {
            panic!("expected a configuration-only command");
        };
        assert_eq!(breakpoints[0].id, 42);
        assert!(matches!(
            server.recv().unwrap(),
            DapResponse::Stopped { .. }
        ));
        assert!(server.is_empty());

        let installed =
            DebugEnvelope::new(7, 1, GuestDebugMessage::BreakpointsInstalled(breakpoints));
        let bytes = encode_envelope(&installed).unwrap();
        let response = context.exchange(&bytes).unwrap();
        let response: DebugEnvelope<HostDebugMessage> = decode_envelope(&response).unwrap();
        assert_eq!(response.session_id, 7);
        assert_eq!(response.sequence, 1);
        assert!(matches!(
            response.message,
            HostDebugMessage::Resume(DebugActionType::Continue)
        ));
        assert!(matches!(
            server.recv().unwrap(),
            DapResponse::BreakpointsInstalled { breakpoints }
                if breakpoints.len() == 1 && breakpoints[0].id == 42
                    && breakpoints[0].filename == "handler.js" && breakpoints[0].line == 4
        ));
        assert!(matches!(server.recv().unwrap(), DapResponse::Continued));

        let replay = context.exchange(&bytes).unwrap();
        let replay: DebugEnvelope<HostDebugMessage> = decode_envelope(&replay).unwrap();
        assert!(matches!(
            replay.message,
            HostDebugMessage::ProtocolError {
                expected_sequence: Some(2),
                ..
            }
        ));
        assert!(server.is_empty());
        let wrong_session =
            DebugEnvelope::new(8, 2, GuestDebugMessage::BreakpointsInstalled(vec![]));
        let response = context
            .exchange(&encode_envelope(&wrong_session).unwrap())
            .unwrap();
        let response: DebugEnvelope<HostDebugMessage> = decode_envelope(&response).unwrap();
        assert!(matches!(
            response.message,
            HostDebugMessage::ProtocolError {
                expected_sequence: None,
                ..
            }
        ));
        assert!(server.is_empty());
    }

    #[test]
    fn breakpoints_persist_across_stops() {
        let context = DapContext::new();
        let (server, guest) = DapCommChannel::unbounded();
        context.set_channel(guest);
        server
            .send(DapRequest::SetBreakpoints {
                source_path: "handler.js".to_string(),
                lines: vec![2, 4],
            })
            .unwrap();
        let initial = resume(&context, &server, DapRequest::Continue);
        assert_eq!(initial.breakpoints.len(), 2);

        for (request, expected) in [
            (DapRequest::Continue, DebugActionType::Continue),
            (DapRequest::Next, DebugActionType::StepOver),
            (DapRequest::StepIn, DebugActionType::StepInto),
            (DapRequest::StepOut, DebugActionType::StepOut),
        ] {
            let action = resume(&context, &server, request);
            assert_eq!(action.action, expected);
            assert_eq!(action.breakpoints.len(), initial.breakpoints.len());
            for (actual, original) in action.breakpoints.iter().zip(&initial.breakpoints) {
                assert_eq!(actual.id, original.id);
                assert_eq!(actual.filename, original.filename);
                assert_eq!(actual.line, original.line);
                assert_eq!(actual.enabled, original.enabled);
            }
        }
    }

    #[test]
    fn breakpoints_replace_per_file_and_clear() {
        let context = DapContext::new();
        let (server, guest) = DapCommChannel::unbounded();
        context.set_channel(guest);
        server
            .send(DapRequest::SetBreakpoints {
                source_path: "first.js".to_string(),
                lines: vec![2, 4],
            })
            .unwrap();
        let initial = resume(&context, &server, DapRequest::Continue);
        server
            .send(DapRequest::SetBreakpoints {
                source_path: "second.js".to_string(),
                lines: vec![8],
            })
            .unwrap();
        let added = resume(&context, &server, DapRequest::Next);
        assert_eq!(added.breakpoints.len(), 3);
        let second = added
            .breakpoints
            .iter()
            .find(|breakpoint| breakpoint.filename == "second.js")
            .unwrap();
        assert!(initial
            .breakpoints
            .iter()
            .all(|breakpoint| breakpoint.id != second.id));

        server
            .send(DapRequest::SetBreakpoints {
                source_path: "first.js".to_string(),
                lines: vec![9],
            })
            .unwrap();
        let replaced = resume(&context, &server, DapRequest::Continue);
        assert_eq!(replaced.breakpoints.len(), 2);
        assert!(replaced
            .breakpoints
            .iter()
            .any(|breakpoint| { breakpoint.filename == "first.js" && breakpoint.line == 9 }));
        assert!(replaced
            .breakpoints
            .iter()
            .any(|breakpoint| breakpoint.id == second.id));

        for (source_path, remaining) in [("first.js", 1), ("second.js", 0)] {
            server
                .send(DapRequest::SetBreakpoints {
                    source_path: source_path.to_string(),
                    lines: vec![],
                })
                .unwrap();
            let cleared = resume(&context, &server, DapRequest::Continue);
            assert_eq!(cleared.breakpoints.len(), remaining);
        }
        assert!(resume(&context, &server, DapRequest::Continue)
            .breakpoints
            .is_empty());
    }

    #[test]
    fn breakpoints_reset_at_session_boundaries() {
        let context = DapContext::new();
        let (server, guest) = DapCommChannel::unbounded();
        context.set_channel(guest);
        for reset_request in [
            DapRequest::Initialize,
            DapRequest::Disconnect { terminate: false },
        ] {
            server
                .send(DapRequest::SetBreakpoints {
                    source_path: "handler.js".to_string(),
                    lines: vec![2],
                })
                .unwrap();
            assert_eq!(
                resume(&context, &server, DapRequest::Continue)
                    .breakpoints
                    .len(),
                1
            );
            if matches!(reset_request, DapRequest::Initialize) {
                server.send(reset_request).unwrap();
                assert!(resume(&context, &server, DapRequest::Continue)
                    .breakpoints
                    .is_empty());
            } else {
                assert!(resume(&context, &server, reset_request)
                    .breakpoints
                    .is_empty());
                assert!(resume(&context, &server, DapRequest::Continue)
                    .breakpoints
                    .is_empty());
            }
        }
    }

    #[test]
    fn breakpoint_state_is_local_to_the_context_and_channel() {
        let context = DapContext::new();
        let (server, guest) = DapCommChannel::unbounded();
        context.set_channel(guest);
        server
            .send(DapRequest::SetBreakpoints {
                source_path: "handler.js".to_string(),
                lines: vec![2],
            })
            .unwrap();
        assert_eq!(
            resume(&context, &server, DapRequest::Continue)
                .breakpoints
                .len(),
            1
        );

        let other_context = DapContext::new();
        let (other_server, other_guest) = DapCommChannel::unbounded();
        other_context.set_channel(other_guest);
        assert!(resume(&other_context, &other_server, DapRequest::Continue)
            .breakpoints
            .is_empty());
        assert_eq!(
            resume(&context, &server, DapRequest::Continue)
                .breakpoints
                .len(),
            1
        );

        let (replacement_server, replacement_guest) = DapCommChannel::unbounded();
        context.set_channel(replacement_guest);
        assert!(resume(&context, &replacement_server, DapRequest::Continue)
            .breakpoints
            .is_empty());
    }
}
