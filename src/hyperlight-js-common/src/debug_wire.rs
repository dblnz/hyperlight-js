/*
Copyright 2026  The Hyperlight Authors.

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

//! Binary debugger messages exchanged over Hyperlight's existing virtqueues.

use alloc::fmt;
use alloc::string::String;
use alloc::vec::Vec;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::dap::{DebugAction, DebugActionType, DebugBreakEvent, DebugBreakpoint};

/// Current debugger wire protocol version.
pub const DEBUG_PROTOCOL_VERSION: u16 = 6;

/// Maximum encoded debugger message accepted by either endpoint.
pub const MAX_DEBUG_MESSAGE_SIZE: usize = 1024 * 1024;

/// Name of the binary debugger host function.
pub const DEBUG_EXCHANGE_FUNC_NAME: &str = "hl_dap_debug_exchange";

/// The guest sequence lets the host detect retries and resynchronize after restore.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DebugEnvelope<T> {
    /// Wire protocol version.
    pub protocol_version: u16,
    /// Debug session identifier.
    pub session_id: u32,
    /// Monotonically increasing guest request sequence.
    pub sequence: u32,
    /// Direction-specific message payload.
    pub message: T,
}

impl<T> DebugEnvelope<T> {
    /// Wraps a message with the current protocol version.
    pub fn new(session_id: u32, sequence: u32, message: T) -> Self {
        Self {
            protocol_version: DEBUG_PROTOCOL_VERSION,
            session_id,
            sequence,
            message,
        }
    }

    /// Rejects envelopes from incompatible protocol versions.
    pub fn validate_version(&self) -> Result<(), DebugWireError> {
        validate_version(self.protocol_version)
    }
}

/// Messages sent from the guest debugger to the host.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum GuestDebugMessage {
    /// The guest stopped and is waiting for a debugger action.
    Stopped(DebugBreakEvent),
    /// Exact-line breakpoint predicates installed by the guest.
    BreakpointsInstalled(Vec<DebugBreakpoint>),
    /// Wait for initial configuration without reporting a JavaScript stop.
    Configure,
    /// Ask for pending control messages without blocking JavaScript.
    Poll,
    /// Return the result of the current pause's inspection request.
    Inspected(DebugInspectionResult),
}

/// Messages returned from the host debugger to the guest.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum HostDebugMessage {
    /// Action selected by the DAP client.
    Action(DebugAction),
    /// Replace the guest breakpoint predicates without resuming JavaScript.
    SetBreakpoints(Vec<DebugBreakpoint>),
    /// The host received the guest's installation notification.
    Acknowledged,
    /// The host rejected a semantically invalid request.
    ProtocolError {
        /// Human-readable error suitable for guest logging.
        message: String,
        /// Host sequence to retry after a mismatch within the same session.
        expected_sequence: Option<u32>,
    },
    /// Resume with the indicated stepping mode, without changing breakpoints.
    Resume(DebugActionType),
    /// No running control message is pending.
    Run,
    /// Stop at the guest's current execution checkpoint.
    Pause,
    /// Read or evaluate state while the guest is paused.
    Inspect(DebugInspection),
}

/// One operation against the currently paused JavaScript execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DebugInspection {
    /// Read a page of bindings or own properties.
    Variables {
        /// Frame scope or object to inspect.
        target: DebugVariableTarget,
        /// First entry to return.
        start: u32,
        /// Requested length, subject to the guest's page limit.
        count: Option<u32>,
    },
    /// Execute JavaScript in the selected frame.
    Evaluate {
        /// Zero-based guest stack level.
        frame: u32,
        /// Source to execute.
        expression: String,
    },
}

/// A guest-owned reference scoped to the current pause.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DebugVariableTarget {
    /// Local bindings for a guest stack level.
    Locals(u32),
    /// Captured bindings for a guest stack level.
    Closure(u32),
    /// Previously returned JavaScript object token.
    Object(u32),
}

/// Result of one paused inspection operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DebugInspectionResult {
    /// Requested page of values.
    Variables(Vec<DebugValue>),
    /// Result of executing the expression.
    Evaluated(DebugValue),
    /// Operation failed without resuming execution.
    Error(String),
}

/// Displayable value with an optional pause-scoped expansion token.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DebugValue {
    /// Binding or property name; empty for an evaluation result.
    pub name: String,
    /// Side-effect-free display preview.
    pub value: String,
    /// JavaScript type or display hint.
    pub type_name: Option<String>,
    /// Token for inspecting a non-proxy object.
    pub object: Option<u32>,
}

/// A no-std-compatible debugger wire codec or validation error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DebugWireError(String);

impl DebugWireError {
    /// Creates a debugger wire error.
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for DebugWireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Encodes an envelope as a bounded postcard message.
pub fn encode_envelope<T: Serialize>(
    envelope: &DebugEnvelope<T>,
) -> Result<Vec<u8>, DebugWireError> {
    let bytes = postcard::to_allocvec(envelope).map_err(|error| {
        DebugWireError::new(alloc::format!("encoding debugger message: {error}"))
    })?;
    if bytes.len() > MAX_DEBUG_MESSAGE_SIZE {
        return Err(DebugWireError::new(alloc::format!(
            "encoded debugger message is {} bytes; limit is {}",
            bytes.len(),
            MAX_DEBUG_MESSAGE_SIZE
        )));
    }
    Ok(bytes)
}

/// Decodes one complete bounded postcard envelope.
pub fn decode_envelope<T: DeserializeOwned>(
    bytes: &[u8],
) -> Result<DebugEnvelope<T>, DebugWireError> {
    if bytes.len() > MAX_DEBUG_MESSAGE_SIZE {
        return Err(DebugWireError::new(alloc::format!(
            "debugger message is {} bytes; limit is {}",
            bytes.len(),
            MAX_DEBUG_MESSAGE_SIZE
        )));
    }

    let (version, _) = postcard::take_from_bytes::<u16>(bytes).map_err(|error| {
        DebugWireError::new(alloc::format!(
            "decoding debugger protocol version: {error}"
        ))
    })?;
    validate_version(version)?;

    let (envelope, remainder) =
        postcard::take_from_bytes::<DebugEnvelope<T>>(bytes).map_err(|error| {
            DebugWireError::new(alloc::format!("decoding debugger message: {error}"))
        })?;
    if !remainder.is_empty() {
        return Err(DebugWireError::new(alloc::format!(
            "debugger message has {} trailing bytes",
            remainder.len()
        )));
    }
    Ok(envelope)
}

fn validate_version(version: u16) -> Result<(), DebugWireError> {
    if version != DEBUG_PROTOCOL_VERSION {
        return Err(DebugWireError::new(alloc::format!(
            "unsupported debugger protocol version {version}; expected {DEBUG_PROTOCOL_VERSION}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dap::{DebugBreakEvent, DebugBreakReason, DebugLocation};

    fn stopped_message() -> DebugEnvelope<GuestDebugMessage> {
        DebugEnvelope::new(
            7,
            11,
            GuestDebugMessage::Stopped(DebugBreakEvent {
                reason: DebugBreakReason::Entry,
                location: DebugLocation {
                    filename: "index.js".into(),
                    function_name: Some("main".into()),
                    line: 1,
                    column: Some(1),
                },
                stack_frames: Vec::new(),
                exception_message: None,
            }),
        )
    }

    #[test]
    fn round_trips_guest_message() {
        let encoded = encode_envelope(&stopped_message()).unwrap();
        let decoded: DebugEnvelope<GuestDebugMessage> = decode_envelope(&encoded).unwrap();

        assert_eq!(decoded.session_id, 7);
        assert_eq!(decoded.sequence, 11);
        assert!(matches!(decoded.message, GuestDebugMessage::Stopped(_)));
    }

    #[test]
    fn round_trips_protocol_error_recovery_sequence() {
        for expected_sequence in [None, Some(0), Some(u32::MAX)] {
            let envelope = DebugEnvelope::new(
                7,
                11,
                HostDebugMessage::ProtocolError {
                    message: "rejected".into(),
                    expected_sequence,
                },
            );
            let decoded: DebugEnvelope<HostDebugMessage> =
                decode_envelope(&encode_envelope(&envelope).unwrap()).unwrap();
            assert!(matches!(decoded.message, HostDebugMessage::ProtocolError {
                message,
                expected_sequence: recovered,
            } if message == "rejected" && recovered == expected_sequence));
        }
    }

    #[test]
    fn rejects_wrong_version_before_trying_to_decode_the_payload() {
        let encoded = postcard::to_allocvec(&(DEBUG_PROTOCOL_VERSION + 1)).unwrap();

        let error = decode_envelope::<GuestDebugMessage>(&encoded).unwrap_err();
        assert!(error.0.contains("unsupported debugger protocol version"));
    }

    #[test]
    fn rejects_trailing_bytes() {
        let mut encoded = encode_envelope(&stopped_message()).unwrap();
        encoded.push(0);

        assert!(decode_envelope::<GuestDebugMessage>(&encoded).is_err());
    }
}
