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

//! TCP endpoint for the JavaScript debug adapter.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::thread;
use std::time::Duration;

use hyperlight_js_common::dap::DebugBreakpoint;

use super::comm::DapCommChannel;
use super::errors::DapError;
use super::messages::{DapRequest, DapResponse};
use super::protocol::*;

/// The main thread ID used by the DAP server.
/// Since Hyperlight guests are single-threaded, we use a constant thread ID.
const MAIN_THREAD_ID: i64 = 1;

/// Creates and starts a DAP server thread.
///
/// This function binds to the specified port and spawns a thread that handles
/// DAP protocol messages. It returns a communication channel that can be used
/// to send requests to the VM and receive responses/events.
///
/// # Arguments
///
/// * `port` - The TCP port to listen on
///
/// # Returns
///
/// A `DapCommChannel` for communication between the DAP server and the VM.
///
/// # Example
///
/// ```ignore
/// let dap_channel = create_dap_thread(4711)?;
///
/// // Wait for a stopped event from the VM
/// let response = dap_channel.recv()?;
/// match response {
///     DapResponse::Stopped { reason, location, .. } => {
///         println!("Stopped at {}:{}", location.filename, location.line);
///     }
///     _ => {}
/// }
/// ```
pub fn create_dap_thread(port: u16) -> Result<DapCommChannel<DapResponse, DapRequest>, DapError> {
    let (dap_conn, vm_conn) = DapCommChannel::unbounded();
    let socket_addr = format!("127.0.0.1:{}", port);

    log::info!("DAP server: binding to {}", socket_addr);
    let listener =
        TcpListener::bind(&socket_addr).map_err(|e| DapError::BindError(e.to_string()))?;

    log::info!("DAP server: starting handler thread");
    thread::Builder::new()
        .name("DAP handler".to_string())
        .spawn(move || -> Result<(), DapError> {
            log::info!("DAP server: waiting for connection...");
            let (stream, addr) = listener.accept()?;
            log::info!("DAP server: connected from {}", addr);

            let mut server = DapServer::new(stream, vm_conn)?;
            server.run()
        })?;

    Ok(dap_conn)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExecutionState {
    AwaitingStop,
    Stopped,
    Running,
}

/// The DAP server state machine.
struct DapServer {
    /// Reader for incoming messages
    reader: BufReader<TcpStream>,
    /// Writer for outgoing messages
    writer: BufWriter<TcpStream>,
    /// Communication channel to the VM
    vm_channel: DapCommChannel<DapRequest, DapResponse>,
    /// Sequence number for outgoing messages
    seq: AtomicI64,
    /// Whether the session has been initialized
    initialized: AtomicBool,
    configuration_done: bool,
    pending_stop: Option<DapResponse>,
    execution_state: ExecutionState,
    /// Shutdown flag
    shutdown: AtomicBool,
    next_breakpoint_id: u32,
    breakpoints: HashMap<String, Vec<DebugBreakpoint>>,
    verified_breakpoints: HashSet<u32>,
}

impl DapServer {
    /// Creates a new DAP server instance.
    fn new(
        stream: TcpStream,
        vm_channel: DapCommChannel<DapRequest, DapResponse>,
    ) -> Result<Self, DapError> {
        // Set read timeout so we can poll for VM events
        stream.set_read_timeout(Some(Duration::from_millis(100)))?;

        let reader = BufReader::new(stream.try_clone()?);
        let writer = BufWriter::new(stream);

        Ok(Self {
            reader,
            writer,
            vm_channel,
            seq: AtomicI64::new(1),
            initialized: AtomicBool::new(false),
            configuration_done: false,
            pending_stop: None,
            execution_state: ExecutionState::AwaitingStop,
            shutdown: AtomicBool::new(false),
            next_breakpoint_id: 0,
            breakpoints: HashMap::new(),
            verified_breakpoints: HashSet::new(),
        })
    }

    /// Main event loop.
    fn run(&mut self) -> Result<(), DapError> {
        log::info!("DAP server: entering main loop");

        while !self.shutdown.load(Ordering::Relaxed) {
            // Try to read a request from the client
            match self.try_read_request() {
                Ok(Some(request)) => {
                    self.handle_request(request)?;
                }
                Ok(None) => {
                    // No request available, check for VM events
                }
                Err(DapError::ConnectionClosed) => {
                    log::info!("DAP server: connection closed");
                    break;
                }
                Err(e) => {
                    log::error!("DAP server: error reading request: {}", e);
                    break;
                }
            }

            if self.initialized.load(Ordering::Relaxed) && !self.shutdown.load(Ordering::Relaxed) {
                self.poll_vm_events()?;
            }
        }

        log::info!("DAP server: exiting main loop");
        Ok(())
    }

    /// Tries to read a request from the client (non-blocking).
    fn try_read_request(&mut self) -> Result<Option<Request>, DapError> {
        // DAP uses a simple framing protocol:
        // Content-Length: <length>\r\n
        // \r\n
        // <JSON payload>
        //
        // The socket has a short read timeout so the main loop can poll for VM
        // events. That means any individual read may time out part-way through
        // a message. We only treat a timeout as "nothing pending" when it
        // happens before any bytes of the header have arrived; once a message
        // has started we keep reading until it is fully consumed, otherwise a
        // message split across the timeout boundary would be corrupted or drop
        // the connection.

        let mut header_line = String::new();
        loop {
            match self.reader.read_line(&mut header_line) {
                Ok(0) => return Err(DapError::ConnectionClosed),
                Ok(_) => {
                    if header_line.ends_with('\n') {
                        break;
                    }
                    // Partial header line; keep reading until newline.
                }
                Err(ref e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    if header_line.is_empty() {
                        // Nothing pending yet — let the caller poll VM events.
                        return Ok(None);
                    }
                    // Mid-header: wait for the rest of the line.
                }
                Err(e) => return Err(DapError::AcceptError(e)),
            }
        }

        // Parse Content-Length header
        let content_length = Self::parse_content_length(&header_line)?;

        // Read the blank line separator (retry on timeout until complete).
        let mut blank = String::new();
        loop {
            match self.reader.read_line(&mut blank) {
                Ok(0) => return Err(DapError::ConnectionClosed),
                Ok(_) => {
                    if blank.ends_with('\n') {
                        break;
                    }
                }
                Err(ref e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut => {}
                Err(e) => return Err(DapError::AcceptError(e)),
            }
        }

        // Read the JSON payload, tracking progress so a timeout mid-payload
        // resumes instead of losing bytes (`read_exact` discards on error).
        let mut payload = vec![0u8; content_length];
        let mut filled = 0;
        while filled < content_length {
            match self.reader.read(&mut payload[filled..]) {
                Ok(0) => return Err(DapError::ConnectionClosed),
                Ok(n) => filled += n,
                Err(ref e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut => {}
                Err(e) => return Err(DapError::AcceptError(e)),
            }
        }

        let payload_str = String::from_utf8_lossy(&payload);
        log::debug!("DAP server: received: {}", payload_str);

        let request: Request = serde_json::from_slice(&payload)?;
        Ok(Some(request))
    }

    /// Parses the Content-Length header value.
    fn parse_content_length(header: &str) -> Result<usize, DapError> {
        let header = header.trim();
        if header.is_empty() {
            return Err(DapError::parse("Empty header"));
        }

        let parts: Vec<&str> = header.splitn(2, ':').collect();
        if parts.len() != 2 {
            return Err(DapError::parse(format!(
                "Invalid header format: {}",
                header
            )));
        }

        if parts[0].trim().to_lowercase() != "content-length" {
            return Err(DapError::parse(format!(
                "Expected Content-Length header, got: {}",
                parts[0]
            )));
        }

        parts[1]
            .trim()
            .parse()
            .map_err(|_| DapError::parse(format!("Invalid Content-Length value: {}", parts[1])))
    }

    /// Handles a request from the client.
    fn handle_request(&mut self, request: Request) -> Result<(), DapError> {
        log::debug!("DAP server: handling command: {}", request.command);

        if self.execution_state != ExecutionState::Stopped
            && matches!(
                request.command.as_str(),
                "continue"
                    | "next"
                    | "stepIn"
                    | "stepOut"
                    | "stackTrace"
                    | "scopes"
                    | "variables"
                    | "evaluate"
            )
        {
            return self.send_response(Response::error(
                request.seq,
                &request.command,
                match self.execution_state {
                    ExecutionState::Running => "The guest is running. Wait for a stopped event before issuing this request.",
                    _ => "The guest has not stopped. Wait for a stopped event before issuing this request.",
                },
            ));
        }

        let response = match request.command.as_str() {
            "initialize" => self.handle_initialize(&request),
            "launch" => self.handle_launch(&request),
            "attach" => self.handle_attach(&request),
            "configurationDone" => self.handle_configuration_done(&request),
            "setBreakpoints" => self.handle_set_breakpoints(&request),
            "setFunctionBreakpoints" => self.handle_set_function_breakpoints(&request),
            "threads" => self.handle_threads(&request),
            "stackTrace" => self.handle_stack_trace(&request),
            "scopes" => self.handle_scopes(&request),
            "variables" => self.handle_variables(&request),
            "continue" => self.handle_continue(&request),
            "next" => self.handle_next(&request),
            "stepIn" => self.handle_step_in(&request),
            "stepOut" => self.handle_step_out(&request),
            "pause" => self.handle_pause(&request),
            "evaluate" => self.handle_evaluate(&request),
            "disconnect" => self.handle_disconnect(&request),
            _ => {
                log::warn!("DAP server: unknown command: {}", request.command);
                Response::error(request.seq, &request.command, "Unknown command")
            }
        };

        self.send_response(response)
    }

    /// Handles the 'initialize' request.
    fn handle_initialize(&mut self, request: &Request) -> Response {
        if self.initialized.load(Ordering::Relaxed) {
            return Response::error(request.seq, "initialize", "Already initialized");
        }

        // Parse arguments (optional)
        let _args: InitializeRequestArguments = request.arguments_as().unwrap_or_default();

        // Send initialize request to VM
        if let Err(e) = self.vm_channel.send(DapRequest::Initialize) {
            return Response::error(request.seq, "initialize", &e.to_string());
        }
        self.breakpoints.clear();
        self.verified_breakpoints.clear();

        // Build capabilities response
        let capabilities = Capabilities {
            supports_configuration_done_request: true,
            supports_function_breakpoints: false,
            supports_conditional_breakpoints: false,
            supports_evaluate_for_hovers: false,
            supports_set_variable: false,
            supports_step_back: false,
            support_terminate_debuggee: false,
            supports_delayed_stack_trace_loading: true,
            supports_log_points: false,
            ..Default::default()
        };

        self.initialized.store(true, Ordering::Relaxed);

        let body = serde_json::to_value(capabilities).unwrap();
        Response::success(request.seq, "initialize", Some(body))
    }

    /// Handles the 'launch' request.
    fn handle_launch(&mut self, request: &Request) -> Response {
        // For Hyperlight, launch is essentially a no-op since the guest
        // is already loaded. We just acknowledge and send initialized event.

        // Send 'initialized' event to client
        if let Err(e) = self.send_event(Event::new("initialized", None)) {
            log::error!("Failed to send initialized event: {}", e);
        }

        Response::success(request.seq, "launch", None)
    }

    /// Handles the 'attach' request.
    fn handle_attach(&mut self, request: &Request) -> Response {
        // Similar to launch for Hyperlight
        if let Err(e) = self.send_event(Event::new("initialized", None)) {
            log::error!("Failed to send initialized event: {}", e);
        }

        Response::success(request.seq, "attach", None)
    }

    /// Handles the 'configurationDone' request.
    fn handle_configuration_done(&mut self, request: &Request) -> Response {
        if !self.initialized.load(Ordering::Relaxed) {
            return Response::error(request.seq, "configurationDone", "Not initialized");
        }
        if let Err(e) = self.vm_channel.send(DapRequest::ConfigurationDone) {
            return Response::error(request.seq, "configurationDone", &e.to_string());
        }

        self.configuration_done = true;
        Response::success(request.seq, "configurationDone", None)
    }

    /// Handles the 'setBreakpoints' request.
    fn handle_set_breakpoints(&mut self, request: &Request) -> Response {
        let args: SetBreakpointsArguments = match request.arguments_as() {
            Ok(args) => args,
            Err(e) => {
                return Response::error(request.seq, "setBreakpoints", &e.to_string());
            }
        };

        if args.breakpoints.iter().any(|breakpoint| {
            breakpoint.condition.is_some()
                || breakpoint.hit_condition.is_some()
                || breakpoint.log_message.is_some()
        }) {
            return Response::error(
                request.seq,
                "setBreakpoints",
                "Conditional breakpoints, hit conditions, and logpoints are not supported.",
            );
        }

        let lines: Vec<u32> = match args
            .breakpoints
            .iter()
            .map(|breakpoint| u32::try_from(breakpoint.line).ok().filter(|line| *line > 0))
            .collect::<Option<Vec<_>>>()
        {
            Some(lines) => lines,
            None => {
                return Response::error(
                    request.seq,
                    "setBreakpoints",
                    "Breakpoint lines must be between 1 and 4294967295.",
                );
            }
        };

        let source_path = args
            .source
            .path
            .clone()
            .unwrap_or_else(|| args.source.name.clone().unwrap_or_default());

        let mut ids = Vec::with_capacity(lines.len());
        for _ in &lines {
            let Some(id) = self.next_breakpoint_id.checked_add(1) else {
                return Response::error(request.seq, "setBreakpoints", "Breakpoint IDs exhausted.");
            };
            self.next_breakpoint_id = id;
            ids.push(id);
        }

        let configured: Vec<DebugBreakpoint> = lines
            .iter()
            .zip(&ids)
            .map(|(&line, &id)| DebugBreakpoint {
                id,
                filename: source_path.clone(),
                line,
                enabled: true,
            })
            .collect();

        // Send to VM
        if let Err(e) = self.vm_channel.send(DapRequest::SetBreakpointsWithIds {
            source_path: source_path.clone(),
            breakpoints: configured.clone(),
        }) {
            return Response::error(request.seq, "setBreakpoints", &e.to_string());
        }
        if let Some(previous) = self.breakpoints.insert(source_path.clone(), configured) {
            for breakpoint in previous {
                self.verified_breakpoints.remove(&breakpoint.id);
            }
        }

        let breakpoints: Vec<BreakpointInfo> = lines
            .iter()
            .zip(ids)
            .map(|(&line, id)| BreakpointInfo {
                id: Some(i64::from(id)),
                verified: false,
                message: Some("Pending installation in the guest.".to_string()),
                source: Some(Source {
                    path: Some(source_path.clone()),
                    ..Default::default()
                }),
                line: Some(line as i64),
                column: None,
            })
            .collect();

        let body = SetBreakpointsResponseBody { breakpoints };
        Response::success(
            request.seq,
            "setBreakpoints",
            Some(serde_json::to_value(body).unwrap()),
        )
    }

    /// Handles the 'setFunctionBreakpoints' request.
    fn handle_set_function_breakpoints(&mut self, request: &Request) -> Response {
        Response::error(
            request.seq,
            "setFunctionBreakpoints",
            "Function breakpoints are not supported by the current debugger interface.",
        )
    }

    /// Handles the 'threads' request.
    fn handle_threads(&mut self, request: &Request) -> Response {
        // Hyperlight guests are single-threaded
        let body = serde_json::json!({
            "threads": [
                {
                    "id": MAIN_THREAD_ID,
                    "name": "main"
                }
            ]
        });

        Response::success(request.seq, "threads", Some(body))
    }

    /// Handles the 'stackTrace' request.
    fn handle_stack_trace(&mut self, request: &Request) -> Response {
        let args: StackTraceArguments = match request.arguments_as() {
            Ok(args) => args,
            Err(error) => return Response::error(request.seq, "stackTrace", &error.to_string()),
        };
        let start_frame = match args.start_frame.map(u32::try_from).transpose() {
            Ok(start_frame) => start_frame,
            Err(_) => {
                return Response::error(
                    request.seq,
                    "stackTrace",
                    "startFrame must be between 0 and 4294967295.",
                )
            }
        };
        let levels = match args.levels.map(u32::try_from).transpose() {
            Ok(levels) => levels,
            Err(_) => {
                return Response::error(
                    request.seq,
                    "stackTrace",
                    "levels must be between 0 and 4294967295.",
                )
            }
        };

        // Send to VM
        if let Err(e) = self.vm_channel.send(DapRequest::StackTrace {
            start_frame,
            levels,
        }) {
            return Response::error(request.seq, "stackTrace", &e.to_string());
        }

        // Wait for response from VM
        match self.recv_vm_response() {
            Ok(DapResponse::StackTrace {
                frames,
                total_frames,
            }) => {
                let stack_frames: Vec<StackFrameInfo> = frames
                    .into_iter()
                    .map(|f| StackFrameInfo {
                        id: f.id as i64,
                        name: f.name,
                        source: Some(Source {
                            path: Some(f.location.filename),
                            ..Default::default()
                        }),
                        line: f.location.line as i64,
                        column: f.location.column.unwrap_or(1) as i64,
                    })
                    .collect();

                let body = StackTraceResponseBody {
                    stack_frames,
                    total_frames: Some(total_frames as i64),
                };

                Response::success(
                    request.seq,
                    "stackTrace",
                    Some(serde_json::to_value(body).unwrap()),
                )
            }
            Ok(DapResponse::Error { message }) => {
                Response::error(request.seq, "stackTrace", &message)
            }
            _ => Response::error(request.seq, "stackTrace", "Unexpected response from VM"),
        }
    }

    /// Handles the 'scopes' request.
    fn handle_scopes(&mut self, request: &Request) -> Response {
        let args: ScopesArguments = match request.arguments_as() {
            Ok(args) => args,
            Err(e) => {
                return Response::error(request.seq, "scopes", &e.to_string());
            }
        };
        let frame_id = match u32::try_from(args.frame_id) {
            Ok(frame_id) => frame_id,
            Err(_) => {
                return Response::error(
                    request.seq,
                    "scopes",
                    "frameId must be between 0 and 4294967295.",
                )
            }
        };

        // Send to VM
        if let Err(e) = self.vm_channel.send(DapRequest::Scopes { frame_id }) {
            return Response::error(request.seq, "scopes", &e.to_string());
        }

        // Wait for response
        match self.recv_vm_response() {
            Ok(DapResponse::Scopes { scopes }) => {
                let scope_infos: Vec<ScopeInfo> = scopes
                    .into_iter()
                    .map(|s| ScopeInfo {
                        name: s.name,
                        variables_reference: s.variables_reference as i64,
                        expensive: s.expensive,
                    })
                    .collect();

                let body = ScopesResponseBody {
                    scopes: scope_infos,
                };
                Response::success(
                    request.seq,
                    "scopes",
                    Some(serde_json::to_value(body).unwrap()),
                )
            }
            Ok(DapResponse::Error { message }) => Response::error(request.seq, "scopes", &message),
            _ => Response::error(request.seq, "scopes", "Unexpected response from VM"),
        }
    }

    /// Handles the 'variables' request.
    fn handle_variables(&mut self, request: &Request) -> Response {
        let args: VariablesArguments = match request.arguments_as() {
            Ok(args) => args,
            Err(e) => {
                return Response::error(request.seq, "variables", &e.to_string());
            }
        };
        let variables_reference = match u32::try_from(args.variables_reference) {
            Ok(reference) if reference >= super::host_funcs::LOCALS_REFERENCE_OFFSET => reference,
            _ => return Response::error(request.seq, "variables", "Invalid variablesReference."),
        };

        let (start, count) = match (
            u32::try_from(args.start.unwrap_or(0)),
            args.count.map(u32::try_from).transpose(),
        ) {
            (Ok(start), Ok(count)) => (start, count.filter(|count| *count != 0)),
            _ => return Response::error(request.seq, "variables", "Invalid start or count."),
        };
        if args.filter.is_some() {
            return Response::error(
                request.seq,
                "variables",
                "Variable filters are not supported.",
            );
        }

        if let Err(e) = self.vm_channel.send(DapRequest::VariablePage {
            variables_reference,
            start,
            count,
        }) {
            return Response::error(request.seq, "variables", &e.to_string());
        }

        // Wait for response
        match self.recv_vm_response() {
            Ok(DapResponse::Variables { variables }) => {
                let var_infos: Vec<VariableInfo> = variables
                    .into_iter()
                    .map(|v| VariableInfo {
                        name: v.name,
                        value: v.value,
                        type_name: v.type_name,
                        variables_reference: v.variables_reference as i64,
                    })
                    .collect();

                let body = VariablesResponseBody {
                    variables: var_infos,
                };
                Response::success(
                    request.seq,
                    "variables",
                    Some(serde_json::to_value(body).unwrap()),
                )
            }
            Ok(DapResponse::Error { message }) => {
                Response::error(request.seq, "variables", &message)
            }
            _ => Response::error(request.seq, "variables", "Unexpected response from VM"),
        }
    }

    /// Handles the 'continue' request.
    fn handle_continue(&mut self, request: &Request) -> Response {
        if let Err(e) = self.vm_channel.send(DapRequest::Continue) {
            return Response::error(request.seq, "continue", &e.to_string());
        }

        self.execution_state = ExecutionState::Running;

        let body = ContinueResponseBody {
            all_threads_continued: true,
        };
        Response::success(
            request.seq,
            "continue",
            Some(serde_json::to_value(body).unwrap()),
        )
    }

    /// Handles the 'next' (step over) request.
    fn handle_next(&mut self, request: &Request) -> Response {
        if let Err(e) = self.vm_channel.send(DapRequest::Next) {
            return Response::error(request.seq, "next", &e.to_string());
        }

        self.execution_state = ExecutionState::Running;
        Response::success(request.seq, "next", None)
    }

    /// Handles the 'stepIn' request.
    fn handle_step_in(&mut self, request: &Request) -> Response {
        if let Err(e) = self.vm_channel.send(DapRequest::StepIn) {
            return Response::error(request.seq, "stepIn", &e.to_string());
        }

        self.execution_state = ExecutionState::Running;
        Response::success(request.seq, "stepIn", None)
    }

    /// Handles the 'stepOut' request.
    fn handle_step_out(&mut self, request: &Request) -> Response {
        if let Err(e) = self.vm_channel.send(DapRequest::StepOut) {
            return Response::error(request.seq, "stepOut", &e.to_string());
        }

        self.execution_state = ExecutionState::Running;
        Response::success(request.seq, "stepOut", None)
    }

    /// Handles the 'pause' request.
    fn handle_pause(&mut self, request: &Request) -> Response {
        if self.execution_state == ExecutionState::AwaitingStop {
            return Response::error(
                request.seq,
                "pause",
                "The guest has not stopped. Wait for a stopped event before issuing this request.",
            );
        }
        if self.execution_state == ExecutionState::Running
            && let Err(error) = self.vm_channel.send(DapRequest::Pause)
        {
            return Response::error(request.seq, "pause", &error.to_string());
        }

        Response::success(request.seq, "pause", None)
    }

    /// Handles the 'evaluate' request.
    fn handle_evaluate(&mut self, request: &Request) -> Response {
        let args: EvaluateArguments = match request.arguments_as() {
            Ok(args) => args,
            Err(e) => {
                return Response::error(request.seq, "evaluate", &e.to_string());
            }
        };
        if args.context.as_deref() != Some("repl") {
            return Response::error(
                request.seq,
                "evaluate",
                "Evaluation is only supported in the Debug Console.",
            );
        }
        let frame_id = match args.frame_id.map(u32::try_from).transpose() {
            Ok(frame_id) => frame_id,
            Err(_) => {
                return Response::error(
                    request.seq,
                    "evaluate",
                    "frameId must be between 0 and 4294967295.",
                )
            }
        };

        // Send to VM
        if let Err(e) = self.vm_channel.send(DapRequest::Evaluate {
            expression: args.expression,
            frame_id,
            context: args.context,
        }) {
            return Response::error(request.seq, "evaluate", &e.to_string());
        }

        // Wait for response
        match self.recv_vm_response() {
            Ok(DapResponse::Evaluate {
                result,
                type_name,
                variables_reference,
            }) => {
                let body = EvaluateResponseBody {
                    result,
                    type_name,
                    variables_reference: variables_reference as i64,
                };
                Response::success(
                    request.seq,
                    "evaluate",
                    Some(serde_json::to_value(body).unwrap()),
                )
            }
            Ok(DapResponse::Error { message }) => {
                Response::error(request.seq, "evaluate", &message)
            }
            _ => Response::error(request.seq, "evaluate", "Unexpected response from VM"),
        }
    }

    /// Handles the 'disconnect' request.
    fn handle_disconnect(&mut self, request: &Request) -> Response {
        let args: DisconnectArguments = match request.arguments_as() {
            Ok(args) => args,
            Err(error) => return Response::error(request.seq, "disconnect", &error.to_string()),
        };
        if args.terminate_debuggee {
            return Response::error(request.seq, "disconnect", "Terminating the debuggee is not supported. Disconnect with terminateDebuggee set to false to detach.");
        }

        // Notify VM
        if let Err(e) = self.vm_channel.send(DapRequest::Disconnect {
            terminate: args.terminate_debuggee,
        }) {
            log::error!("Failed to send disconnect to VM: {}", e);
        }

        self.shutdown.store(true, Ordering::Relaxed);
        self.breakpoints.clear();
        self.verified_breakpoints.clear();
        Response::success(request.seq, "disconnect", None)
    }

    /// Polls for events from the VM and sends them to the client.
    fn poll_vm_events(&mut self) -> Result<(), DapError> {
        if self.configuration_done {
            if let Some(stop) = self.pending_stop.take() {
                if let Some(event) = self.response_to_event(stop) {
                    self.send_event(event)?;
                }
            }
        }
        loop {
            match self.vm_channel.try_recv() {
                Ok(DapResponse::BreakpointsInstalled { breakpoints }) => {
                    self.confirm_breakpoints(breakpoints)?;
                }
                Ok(stop @ DapResponse::Stopped { .. }) if !self.configuration_done => {
                    // Breakpoint confirmations can precede configurationDone; stops cannot.
                    self.pending_stop = Some(stop);
                }
                Ok(response) => {
                    let event = self.response_to_event(response);
                    if let Some(event) = event {
                        self.send_event(event)?;
                    }
                }
                Err(crossbeam_channel::TryRecvError::Empty) => break,
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    log::info!("VM channel disconnected");
                    self.shutdown.store(true, Ordering::Relaxed);
                    break;
                }
            }
        }
        Ok(())
    }

    fn recv_vm_response(&mut self) -> Result<DapResponse, DapError> {
        loop {
            match self.vm_channel.recv()? {
                DapResponse::BreakpointsInstalled { breakpoints } => {
                    self.confirm_breakpoints(breakpoints)?;
                }
                response @ (DapResponse::Stopped { .. } | DapResponse::Output { .. }) => {
                    if let Some(event) = self.response_to_event(response) {
                        self.send_event(event)?;
                    }
                }
                response => return Ok(response),
            }
        }
    }

    fn confirm_breakpoints(&mut self, installed: Vec<DebugBreakpoint>) -> Result<(), DapError> {
        for breakpoint in installed {
            let current = self
                .breakpoints
                .get(&breakpoint.filename)
                .is_some_and(|configured| {
                    configured.iter().any(|candidate| {
                        candidate.id == breakpoint.id
                            && candidate.line == breakpoint.line
                            && candidate.enabled
                            && breakpoint.enabled
                    })
                });
            if !current || !self.verified_breakpoints.insert(breakpoint.id) {
                continue;
            }
            let info = BreakpointInfo {
                id: Some(i64::from(breakpoint.id)),
                verified: true,
                message: Some("Installed in the guest as an exact source/line breakpoint.".into()),
                source: Some(Source {
                    path: Some(breakpoint.filename),
                    ..Default::default()
                }),
                line: Some(i64::from(breakpoint.line)),
                column: None,
            };
            self.send_event(Event::new(
                "breakpoint",
                Some(serde_json::json!({ "reason": "changed", "breakpoint": info })),
            ))?;
        }
        Ok(())
    }

    /// Converts a VM response to a DAP event (if applicable).
    fn response_to_event(&mut self, response: DapResponse) -> Option<Event> {
        match response {
            DapResponse::Stopped {
                reason,
                location,
                hit_breakpoint_ids,
                exception_text,
            } => {
                self.execution_state = ExecutionState::Stopped;

                let body = StoppedEventBody {
                    reason: reason.as_str().to_string(),
                    description: Some(format!("Paused at {}:{}", location.filename, location.line)),
                    thread_id: Some(MAIN_THREAD_ID),
                    all_threads_stopped: true,
                    hit_breakpoint_ids: hit_breakpoint_ids
                        .map(|ids| ids.into_iter().map(|id| id as i64).collect()),
                    text: exception_text,
                };

                Some(Event::new(
                    "stopped",
                    Some(serde_json::to_value(body).unwrap()),
                ))
            }

            DapResponse::Continued => {
                self.execution_state = ExecutionState::Running;

                let body = ContinuedEventBody {
                    thread_id: MAIN_THREAD_ID,
                    all_threads_continued: true,
                };

                Some(Event::new(
                    "continued",
                    Some(serde_json::to_value(body).unwrap()),
                ))
            }

            DapResponse::Output {
                category,
                output,
                location,
            } => {
                let body = OutputEventBody {
                    category: Some(category),
                    output,
                    source: location.as_ref().map(|loc| Source {
                        path: Some(loc.filename.clone()),
                        ..Default::default()
                    }),
                    line: location.as_ref().map(|loc| loc.line as i64),
                    column: location
                        .as_ref()
                        .and_then(|loc| loc.column.map(|c| c as i64)),
                };

                Some(Event::new(
                    "output",
                    Some(serde_json::to_value(body).unwrap()),
                ))
            }

            DapResponse::Terminated => Some(Event::new("terminated", Some(serde_json::json!({})))),

            DapResponse::Exited { exit_code } => {
                let body = ExitedEventBody {
                    exit_code: exit_code as i64,
                };

                Some(Event::new(
                    "exited",
                    Some(serde_json::to_value(body).unwrap()),
                ))
            }

            _ => None,
        }
    }

    /// Sends a response to the client.
    fn send_response(&mut self, mut response: Response) -> Result<(), DapError> {
        response.seq = self.next_seq();
        self.send_message(&response)
    }

    /// Sends an event to the client.
    fn send_event(&mut self, mut event: Event) -> Result<(), DapError> {
        event.seq = self.next_seq();
        self.send_message(&event)
    }

    /// Sends a JSON message to the client with DAP framing.
    fn send_message<T: serde::Serialize>(&mut self, message: &T) -> Result<(), DapError> {
        let json = serde_json::to_string(message)?;
        log::debug!("DAP server: sending: {}", json);

        let framed = format!("Content-Length: {}\r\n\r\n{}", json.len(), json);
        self.writer
            .write_all(framed.as_bytes())
            .map_err(DapError::AcceptError)?;
        self.writer.flush().map_err(DapError::AcceptError)?;

        Ok(())
    }

    /// Returns the next sequence number.
    fn next_seq(&self) -> i64 {
        self.seq.fetch_add(1, Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server_connection() -> (
        DapServer,
        TcpStream,
        DapCommChannel<DapResponse, DapRequest>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let (stream, _) = listener.accept().unwrap();
        let (server_channel, guest_channel) = DapCommChannel::unbounded();
        let mut server = DapServer::new(stream, server_channel).unwrap();
        server.configuration_done = true;
        (server, client, guest_channel)
    }

    fn stopped_server_connection() -> (
        DapServer,
        TcpStream,
        DapCommChannel<DapResponse, DapRequest>,
    ) {
        let (mut server, mut client, guest) = server_connection();
        guest
            .send(DapResponse::Stopped {
                reason: super::super::messages::StopReason::Entry,
                location: super::super::messages::SourceLocation::default(),
                hit_breakpoint_ids: None,
                exception_text: None,
            })
            .unwrap();
        server.poll_vm_events().unwrap();
        assert_eq!(read_message(&mut client)["event"], "stopped");
        (server, client, guest)
    }

    fn request(
        server: &mut DapServer,
        client: &mut TcpStream,
        command: &str,
        arguments: serde_json::Value,
    ) -> serde_json::Value {
        let message = serde_json::to_vec(&serde_json::json!({
            "seq": 1,
            "type": "request",
            "command": command,
            "arguments": arguments,
        }))
        .unwrap();
        write!(client, "Content-Length: {}\r\n\r\n", message.len()).unwrap();
        client.write_all(&message).unwrap();
        let request = server.try_read_request().unwrap().unwrap();
        server.handle_request(request).unwrap();

        read_message(client)
    }

    fn read_message(client: &mut TcpStream) -> serde_json::Value {
        let mut reader = BufReader::with_capacity(1, client);
        let mut header = String::new();
        reader.read_line(&mut header).unwrap();
        let length = DapServer::parse_content_length(&header).unwrap();
        let mut blank = String::new();
        reader.read_line(&mut blank).unwrap();
        assert_eq!(blank, "\r\n");
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    #[test]
    fn out_of_range_inspection_arguments_are_not_forwarded() {
        for value in [i64::MIN, -1, i64::from(u32::MAX) + 1, i64::MAX] {
            for (command, arguments) in [
                ("scopes", serde_json::json!({ "frameId": value })),
                (
                    "variables",
                    serde_json::json!({ "variablesReference": value }),
                ),
                (
                    "evaluate",
                    serde_json::json!({ "expression": "n", "frameId": value, "context": "repl" }),
                ),
                (
                    "stackTrace",
                    serde_json::json!({ "threadId": MAIN_THREAD_ID, "startFrame": value }),
                ),
                (
                    "stackTrace",
                    serde_json::json!({ "threadId": MAIN_THREAD_ID, "levels": value }),
                ),
            ] {
                let (mut server, mut client, guest) = stopped_server_connection();
                guest
                    .send(DapResponse::Error {
                        message: "must not consume this reply".into(),
                    })
                    .unwrap();
                let response = request(&mut server, &mut client, command, arguments);
                assert_eq!(response["success"], false, "{command}: {value}");
                assert!(guest.is_empty(), "{command}: {value} was forwarded");
                assert_eq!(server.vm_channel.len(), 1);
            }
        }
        for reference in [0, 1, 999] {
            let (mut server, mut client, guest) = stopped_server_connection();
            guest
                .send(DapResponse::Error {
                    message: "must not consume this reply".into(),
                })
                .unwrap();
            let response = request(
                &mut server,
                &mut client,
                "variables",
                serde_json::json!({ "variablesReference": reference }),
            );
            assert_eq!(response["success"], false);
            assert!(guest.is_empty());
            assert_eq!(server.vm_channel.len(), 1);
        }
    }

    #[test]
    fn requests_before_the_first_stop_do_not_consume_or_skip_it() {
        let (mut server, mut client, guest) = server_connection();
        guest
            .send(DapResponse::Stopped {
                reason: super::super::messages::StopReason::Entry,
                location: super::super::messages::SourceLocation::default(),
                hit_breakpoint_ids: None,
                exception_text: None,
            })
            .unwrap();
        for (command, arguments) in [
            (
                "stackTrace",
                serde_json::json!({ "threadId": MAIN_THREAD_ID }),
            ),
            ("scopes", serde_json::json!({ "frameId": 0 })),
            (
                "variables",
                serde_json::json!({ "variablesReference": 1000 }),
            ),
            ("evaluate", serde_json::json!({ "expression": "n" })),
            (
                "continue",
                serde_json::json!({ "threadId": MAIN_THREAD_ID }),
            ),
            ("next", serde_json::json!({ "threadId": MAIN_THREAD_ID })),
            ("stepIn", serde_json::json!({ "threadId": MAIN_THREAD_ID })),
            ("stepOut", serde_json::json!({ "threadId": MAIN_THREAD_ID })),
            ("pause", serde_json::json!({ "threadId": MAIN_THREAD_ID })),
        ] {
            let response = request(&mut server, &mut client, command, arguments);
            assert_eq!(response["success"], false, "{command}");
            assert!(
                guest.is_empty(),
                "{command} was forwarded before a confirmed stop"
            );
            assert_eq!(server.vm_channel.len(), 1, "{command} consumed the stop");
        }

        server.poll_vm_events().unwrap();
        let stopped = read_message(&mut client);
        assert_eq!(stopped["event"], "stopped");
        assert_eq!(stopped["body"]["reason"], "entry");
        guest
            .send(DapResponse::StackTrace {
                frames: vec![],
                total_frames: 0,
            })
            .unwrap();
        let response = request(
            &mut server,
            &mut client,
            "stackTrace",
            serde_json::json!({ "threadId": MAIN_THREAD_ID }),
        );
        assert_eq!(response["success"], true);
        assert!(matches!(
            guest.try_recv().unwrap(),
            DapRequest::StackTrace { .. }
        ));
    }

    #[test]
    fn rapid_resume_requests_do_not_queue_actions_for_future_stops() {
        for first in ["continue", "next", "stepIn", "stepOut"] {
            let (mut server, mut client, guest) = stopped_server_connection();
            let response = request(
                &mut server,
                &mut client,
                first,
                serde_json::json!({ "threadId": MAIN_THREAD_ID }),
            );
            assert_eq!(response["success"], true);
            assert_eq!(server.execution_state, ExecutionState::Running);
            let _ = guest.try_recv().unwrap();
            for repeated in ["continue", "next", "stepIn", "stepOut"] {
                let response = request(
                    &mut server,
                    &mut client,
                    repeated,
                    serde_json::json!({ "threadId": MAIN_THREAD_ID }),
                );
                assert_eq!(response["success"], false, "{first} followed by {repeated}");
                assert!(guest.is_empty(), "{repeated} leaked into a future stop");
            }
            guest.send(DapResponse::Continued).unwrap();
            guest
                .send(DapResponse::Stopped {
                    reason: super::super::messages::StopReason::Step,
                    location: super::super::messages::SourceLocation::default(),
                    hit_breakpoint_ids: None,
                    exception_text: None,
                })
                .unwrap();
            server.poll_vm_events().unwrap();
            assert_eq!(read_message(&mut client)["event"], "continued");
            assert_eq!(read_message(&mut client)["event"], "stopped");
            assert_eq!(server.execution_state, ExecutionState::Stopped);
            let response = request(
                &mut server,
                &mut client,
                "stepIn",
                serde_json::json!({"threadId": MAIN_THREAD_ID}),
            );
            assert_eq!(response["success"], true);
            assert!(matches!(guest.try_recv().unwrap(), DapRequest::StepIn));
            assert!(guest.is_empty());
        }
    }

    #[test]
    fn stop_and_output_events_do_not_consume_inspection_responses() {
        for (command, arguments, reply) in [
            (
                "stackTrace",
                serde_json::json!({ "threadId": MAIN_THREAD_ID }),
                DapResponse::StackTrace {
                    frames: vec![],
                    total_frames: 0,
                },
            ),
            (
                "scopes",
                serde_json::json!({ "frameId": 0 }),
                DapResponse::Scopes { scopes: vec![] },
            ),
            (
                "variables",
                serde_json::json!({ "variablesReference": 1000 }),
                DapResponse::Variables { variables: vec![] },
            ),
            (
                "evaluate",
                serde_json::json!({ "expression": "n", "context": "repl" }),
                DapResponse::Evaluate {
                    result: "7".into(),
                    type_name: Some("number".into()),
                    variables_reference: 0,
                },
            ),
        ] {
            let (mut server, mut client, guest) = stopped_server_connection();
            guest
                .send(DapResponse::Output {
                    category: "console".into(),
                    output: "output before reply".into(),
                    location: None,
                })
                .unwrap();
            guest
                .send(DapResponse::Stopped {
                    reason: super::super::messages::StopReason::Step,
                    location: super::super::messages::SourceLocation::default(),
                    hit_breakpoint_ids: None,
                    exception_text: None,
                })
                .unwrap();
            guest.send(reply).unwrap();
            let output = request(&mut server, &mut client, command, arguments);
            assert_eq!(output["event"], "output");
            assert_eq!(output["body"]["output"], "output before reply");
            assert_eq!(read_message(&mut client)["event"], "stopped");
            let response = read_message(&mut client);
            assert_eq!(response["command"], command);
            assert_eq!(response["success"], true);
            assert_eq!(server.execution_state, ExecutionState::Stopped);
            assert!(server.vm_channel.is_empty());
        }
    }

    #[test]
    fn disconnect_is_available_before_the_first_stop() {
        let (mut server, mut client, guest) = server_connection();
        let response = request(
            &mut server,
            &mut client,
            "disconnect",
            serde_json::json!({ "terminateDebuggee": false }),
        );
        assert_eq!(response["success"], true);
        assert!(server.shutdown.load(Ordering::Relaxed));
        assert!(matches!(
            guest.try_recv().unwrap(),
            DapRequest::Disconnect { .. }
        ));
    }

    #[test]
    fn running_inspection_requests_fail_without_waiting_for_the_guest() {
        let (mut server, mut client, guest) = server_connection();
        server.execution_state = ExecutionState::Running;
        guest
            .send(DapResponse::Error {
                message: "inspection must not consume this response".into(),
            })
            .unwrap();
        for (command, arguments) in [
            (
                "stackTrace",
                serde_json::json!({ "threadId": MAIN_THREAD_ID }),
            ),
            ("scopes", serde_json::json!({ "frameId": 0 })),
            (
                "variables",
                serde_json::json!({ "variablesReference": 1000 }),
            ),
            ("evaluate", serde_json::json!({ "expression": "n" })),
        ] {
            let response = request(&mut server, &mut client, command, arguments);
            assert_eq!(response["success"], false);
            assert!(response["message"].as_str().unwrap().contains("running"));
            assert!(guest.is_empty());
            assert_eq!(server.vm_channel.len(), 1);
        }
        let response = request(
            &mut server,
            &mut client,
            "disconnect",
            serde_json::json!({ "terminateDebuggee": false }),
        );
        assert_eq!(response["success"], true);
        assert!(matches!(
            guest.try_recv().unwrap(),
            DapRequest::Disconnect { .. }
        ));
    }

    #[test]
    fn configuration_done_does_not_resume_a_stopped_guest() {
        let (mut server, mut client, guest) = stopped_server_connection();
        server.initialized.store(true, Ordering::Relaxed);
        let response = request(
            &mut server,
            &mut client,
            "configurationDone",
            serde_json::json!({}),
        );
        assert_eq!(response["success"], true);
        assert_eq!(server.execution_state, ExecutionState::Stopped);
        assert!(matches!(
            guest.try_recv().unwrap(),
            DapRequest::ConfigurationDone
        ));
    }

    #[test]
    fn pause_sends_a_running_control_request_only_when_running() {
        let (mut server, mut client, guest) = server_connection();
        server.execution_state = ExecutionState::Running;
        let response = request(
            &mut server,
            &mut client,
            "pause",
            serde_json::json!({ "threadId": MAIN_THREAD_ID }),
        );
        assert_eq!(response["success"], true);
        assert!(matches!(guest.try_recv().unwrap(), DapRequest::Pause));
        server.execution_state = ExecutionState::Stopped;
        let response = request(
            &mut server,
            &mut client,
            "pause",
            serde_json::json!({ "threadId": MAIN_THREAD_ID }),
        );
        assert_eq!(response["success"], true);
        assert!(guest.is_empty());
    }

    #[test]
    fn source_breakpoints_are_unverified_without_runtime_confirmation() {
        let (mut server, mut client, guest) = server_connection();
        let response = request(
            &mut server,
            &mut client,
            "setBreakpoints",
            serde_json::json!({
                "source": { "path": "missing.js" },
                "breakpoints": [{ "line": 123 }],
            }),
        );
        assert_eq!(response["success"], true);
        let breakpoint = &response["body"]["breakpoints"][0];
        assert_eq!(breakpoint["verified"], false);
        assert!(breakpoint["id"].as_u64().is_some());
        assert!(breakpoint["message"]
            .as_str()
            .is_some_and(|message| !message.is_empty()));
        assert_eq!(breakpoint["line"], 123);
        assert!(matches!(
            guest.try_recv().unwrap(),
            DapRequest::SetBreakpointsWithIds { source_path, breakpoints }
                if source_path == "missing.js"
                    && breakpoints.len() == 1
                    && breakpoints[0].line == 123
                    && Some(u64::from(breakpoints[0].id)) == breakpoint["id"].as_u64()
        ));
    }

    #[test]
    fn guest_installation_verifies_the_same_breakpoint_once() {
        let (mut server, mut client, guest) = server_connection();
        let response = request(
            &mut server,
            &mut client,
            "setBreakpoints",
            serde_json::json!({
                "source": { "path": "handler.js" },
                "breakpoints": [{ "line": 4 }],
            }),
        );
        let DapRequest::SetBreakpointsWithIds { breakpoints, .. } = guest.recv().unwrap() else {
            panic!("expected a breakpoint configuration");
        };
        assert!(server.verified_breakpoints.is_empty());
        guest
            .send(DapResponse::BreakpointsInstalled {
                breakpoints: breakpoints.clone(),
            })
            .unwrap();
        server.poll_vm_events().unwrap();
        let event = read_message(&mut client);
        assert_eq!(event["event"], "breakpoint");
        assert_eq!(event["body"]["reason"], "changed");
        assert_eq!(event["body"]["breakpoint"]["verified"], true);
        assert_eq!(
            event["body"]["breakpoint"]["id"],
            response["body"]["breakpoints"][0]["id"]
        );
        assert_eq!(event["body"]["breakpoint"]["source"]["path"], "handler.js");
        assert_eq!(event["body"]["breakpoint"]["line"], 4);
        let sequence = server.seq.load(Ordering::Relaxed);
        server.confirm_breakpoints(breakpoints).unwrap();
        assert_eq!(server.seq.load(Ordering::Relaxed), sequence);
    }

    #[test]
    fn stale_or_mismatched_confirmations_cannot_verify_a_replacement() {
        let (mut server, mut client, guest) = server_connection();
        let mut configurations = Vec::new();
        for _ in 0..2 {
            request(
                &mut server,
                &mut client,
                "setBreakpoints",
                serde_json::json!({
                    "source": { "path": "handler.js" },
                    "breakpoints": [{ "line": 4 }],
                }),
            );
            let DapRequest::SetBreakpointsWithIds { breakpoints, .. } = guest.recv().unwrap()
            else {
                panic!("expected a breakpoint configuration");
            };
            configurations.push(breakpoints);
        }
        assert_ne!(configurations[0][0].id, configurations[1][0].id);
        let sequence = server.seq.load(Ordering::Relaxed);
        server
            .confirm_breakpoints(configurations[0].clone())
            .unwrap();
        let mut wrong_line = configurations[1].clone();
        wrong_line[0].line = 8;
        server.confirm_breakpoints(wrong_line).unwrap();
        let mut wrong_source = configurations[1].clone();
        wrong_source[0].filename = "other.js".into();
        server.confirm_breakpoints(wrong_source).unwrap();
        let mut disabled = configurations[1].clone();
        disabled[0].enabled = false;
        server.confirm_breakpoints(disabled).unwrap();
        assert!(server.verified_breakpoints.is_empty());
        assert_eq!(server.seq.load(Ordering::Relaxed), sequence);

        server
            .confirm_breakpoints(configurations[1].clone())
            .unwrap();
        assert_eq!(
            read_message(&mut client)["body"]["breakpoint"]["verified"],
            true
        );
        request(
            &mut server,
            &mut client,
            "setBreakpoints",
            serde_json::json!({
                "source": { "path": "handler.js" },
                "breakpoints": [],
            }),
        );
        let sequence = server.seq.load(Ordering::Relaxed);
        server
            .confirm_breakpoints(configurations[1].clone())
            .unwrap();
        assert!(server.verified_breakpoints.is_empty());
        assert_eq!(server.seq.load(Ordering::Relaxed), sequence);
    }

    #[test]
    fn installation_events_do_not_consume_stack_trace_responses() {
        let (mut server, mut client, guest) = stopped_server_connection();
        request(
            &mut server,
            &mut client,
            "setBreakpoints",
            serde_json::json!({
                "source": { "path": "handler.js" },
                "breakpoints": [{ "line": 4 }],
            }),
        );
        let DapRequest::SetBreakpointsWithIds { breakpoints, .. } = guest.recv().unwrap() else {
            panic!("expected a breakpoint configuration");
        };
        guest
            .send(DapResponse::BreakpointsInstalled { breakpoints })
            .unwrap();
        guest
            .send(DapResponse::StackTrace {
                frames: vec![],
                total_frames: 0,
            })
            .unwrap();
        let event = request(
            &mut server,
            &mut client,
            "stackTrace",
            serde_json::json!({ "threadId": 1 }),
        );
        assert_eq!(event["event"], "breakpoint");
        let response = read_message(&mut client);
        assert_eq!(response["command"], "stackTrace");
        assert_eq!(response["success"], true);
        assert_eq!(response["body"]["totalFrames"], 0);
    }

    #[test]
    fn unsupported_evaluation_and_termination_are_not_advertised() {
        let (mut server, mut client, guest) = server_connection();
        let response = request(
            &mut server,
            &mut client,
            "initialize",
            serde_json::json!({}),
        );
        assert_eq!(response["success"], true);
        for capability in [
            "supportsEvaluateForHovers",
            "supportTerminateDebuggee",
            "supportsTerminateRequest",
        ] {
            assert_ne!(response["body"][capability], true, "{capability}");
        }
        assert!(matches!(guest.recv().unwrap(), DapRequest::Initialize));
        assert!(guest.is_empty());
    }

    #[test]
    fn terminating_disconnect_is_rejected_without_detaching() {
        for stopped in [false, true] {
            for detach in [
                serde_json::json!({}),
                serde_json::json!({ "terminateDebuggee": false }),
            ] {
                let (mut server, mut client, guest) = if stopped {
                    stopped_server_connection()
                } else {
                    server_connection()
                };
                let response = request(
                    &mut server,
                    &mut client,
                    "disconnect",
                    serde_json::json!({ "terminateDebuggee": true }),
                );
                assert_eq!(response["success"], false);
                assert!(response["message"]
                    .as_str()
                    .is_some_and(|message| !message.is_empty()));
                assert!(!server.shutdown.load(Ordering::Relaxed));
                assert!(guest.is_empty());
                let response = request(&mut server, &mut client, "disconnect", detach);
                assert_eq!(response["success"], true);
                assert!(server.shutdown.load(Ordering::Relaxed));
                assert!(matches!(
                    guest.recv().unwrap(),
                    DapRequest::Disconnect { terminate: false }
                ));
                assert!(guest.is_empty());
            }
        }
    }

    #[test]
    fn function_breakpoints_are_not_advertised_or_silently_accepted() {
        let (mut server, mut client, guest) = server_connection();
        let initialized = request(
            &mut server,
            &mut client,
            "initialize",
            serde_json::json!({}),
        );
        assert_eq!(initialized["success"], true);
        assert_ne!(initialized["body"]["supportsFunctionBreakpoints"], true);
        assert!(matches!(guest.try_recv().unwrap(), DapRequest::Initialize));

        let response = request(
            &mut server,
            &mut client,
            "setFunctionBreakpoints",
            serde_json::json!({ "breakpoints": [{ "name": "fibonacci" }] }),
        );
        assert_eq!(response["success"], false);
        assert!(response["message"]
            .as_str()
            .is_some_and(|message| !message.is_empty()));
        assert!(guest.is_empty());
    }

    #[test]
    fn unsupported_source_breakpoints_are_not_installed_as_unconditional() {
        let (mut server, mut client, guest) = server_connection();
        for option in ["condition", "hitCondition", "logMessage"] {
            let mut breakpoint = serde_json::json!({ "line": 4 });
            breakpoint[option] = serde_json::json!("n > 1");
            let response = request(
                &mut server,
                &mut client,
                "setBreakpoints",
                serde_json::json!({
                    "source": { "path": "handler.js" },
                    "breakpoints": [breakpoint],
                }),
            );
            assert_eq!(response["success"], false);
            assert!(response["message"]
                .as_str()
                .is_some_and(|message| !message.is_empty()));
            assert!(guest.is_empty());
        }
    }

    #[test]
    fn invalid_breakpoint_lines_are_not_wrapped_or_forwarded() {
        let (mut server, mut client, guest) = server_connection();
        for line in [-1, 0, i64::from(u32::MAX) + 1] {
            let response = request(
                &mut server,
                &mut client,
                "setBreakpoints",
                serde_json::json!({
                    "source": { "path": "handler.js" },
                    "breakpoints": [{ "line": line }],
                }),
            );
            assert_eq!(response["success"], false);
            assert!(guest.is_empty());
        }
    }

    #[test]
    fn empty_breakpoint_request_still_clears_the_source() {
        let (mut server, mut client, guest) = server_connection();
        let response = request(
            &mut server,
            &mut client,
            "setBreakpoints",
            serde_json::json!({
                "source": { "path": "handler.js" },
                "breakpoints": [],
            }),
        );
        assert_eq!(response["success"], true);
        assert_eq!(response["body"]["breakpoints"], serde_json::json!([]));
        assert!(matches!(
            guest.try_recv().unwrap(),
            DapRequest::SetBreakpointsWithIds { source_path, breakpoints }
                if source_path == "handler.js" && breakpoints.is_empty()
        ));
    }

    #[test]
    fn stack_frames_preserve_source_paths_and_coordinates() {
        use crate::debug::messages::{SourceLocation, StackFrame};

        let (mut server, mut client, guest) = stopped_server_connection();
        guest
            .send(DapResponse::StackTrace {
                frames: vec![StackFrame {
                    id: 0,
                    name: "fibonacci".to_string(),
                    location: SourceLocation {
                        filename: "/app/fibonacci/handler.js".to_string(),
                        function_name: Some("fibonacci".to_string()),
                        line: 4,
                        column: Some(1),
                    },
                }],
                total_frames: 1,
            })
            .unwrap();
        let response = request(
            &mut server,
            &mut client,
            "stackTrace",
            serde_json::json!({ "threadId": 1 }),
        );
        assert_eq!(response["success"], true);
        let frame = &response["body"]["stackFrames"][0];
        assert_eq!(frame["source"]["path"], "/app/fibonacci/handler.js");
        assert_eq!(frame["line"], 4);
        assert_eq!(frame["column"], 1);
        assert!(matches!(
            guest.try_recv().unwrap(),
            DapRequest::StackTrace { .. }
        ));
    }

    #[test]
    fn test_parse_content_length() {
        assert_eq!(
            DapServer::parse_content_length("Content-Length: 123").unwrap(),
            123
        );
        assert_eq!(
            DapServer::parse_content_length("content-length: 456").unwrap(),
            456
        );
        assert_eq!(
            DapServer::parse_content_length("Content-Length:789").unwrap(),
            789
        );

        assert!(DapServer::parse_content_length("").is_err());
        assert!(DapServer::parse_content_length("Invalid").is_err());
        assert!(DapServer::parse_content_length("Content-Length: abc").is_err());
    }
}
