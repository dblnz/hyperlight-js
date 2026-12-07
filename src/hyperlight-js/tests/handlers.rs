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
//! Test the behaviour of JavaScript handlers

use hyperlight_js::{SandboxBuilder, Script};

#[cfg(feature = "debugger")]
#[test]
fn dap_breakpoints_are_verified_after_guest_installation() {
    run_dap_breakpoint_installation(InitialDebugConfiguration::StopOnEntry);
}

#[cfg(feature = "debugger")]
#[test]
fn dap_builder_reports_an_occupied_port() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let Err(error) = SandboxBuilder::new().with_debugger_port(port).build() else {
        panic!("sandbox accepted an unavailable DAP port");
    };
    assert!(error
        .to_string()
        .contains(&format!("DAP listener on port {port}")));
}

#[cfg(feature = "debugger")]
#[test]
fn dap_debugging_survives_snapshot_restore() {
    run_dap_breakpoint_installation(InitialDebugConfiguration::Restore);
}

#[cfg(feature = "debugger")]
#[test]
fn dap_breakpoints_work_without_stopping_on_entry() {
    run_dap_breakpoint_installation(InitialDebugConfiguration::Breakpoints);
}

#[cfg(feature = "debugger")]
#[test]
fn dap_configuration_without_breakpoints_does_not_stop() {
    run_dap_breakpoint_installation(InitialDebugConfiguration::Empty);
}

#[cfg(feature = "debugger")]
#[test]
fn dap_disconnect_during_initial_configuration_resumes_execution() {
    run_dap_breakpoint_installation(InitialDebugConfiguration::Disconnect);
}

#[cfg(feature = "debugger")]
#[test]
fn dap_lost_connection_during_configuration_does_not_block_execution() {
    run_dap_breakpoint_installation(InitialDebugConfiguration::LostConnection);
}

#[cfg(feature = "debugger")]
#[test]
fn dap_running_pause_and_live_inspection() {
    run_dap_breakpoint_installation(InitialDebugConfiguration::LiveInspection);
}

#[cfg(feature = "debugger")]
enum InitialDebugConfiguration {
    StopOnEntry,
    Restore,
    Breakpoints,
    Empty,
    Disconnect,
    LostConnection,
    LiveInspection,
}

#[cfg(feature = "debugger")]
fn run_dap_breakpoint_installation(configuration: InitialDebugConfiguration) {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::time::Duration;

    use serde_json::{json, Value};

    struct Client {
        writer: TcpStream,
        reader: BufReader<TcpStream>,
        sequence: u32,
        events: Vec<Value>,
    }

    impl Client {
        fn read(&mut self) -> Value {
            let mut length = None;
            loop {
                let mut header = String::new();
                assert_ne!(self.reader.read_line(&mut header).unwrap(), 0);
                if header == "\r\n" {
                    break;
                }
                if let Some(value) = header.strip_prefix("Content-Length:") {
                    length = Some(value.trim().parse::<usize>().unwrap());
                }
            }
            let mut payload = vec![0; length.unwrap()];
            self.reader.read_exact(&mut payload).unwrap();
            serde_json::from_slice(&payload).unwrap()
        }

        fn request(&mut self, command: &str, arguments: Value) -> Value {
            let response = self.exchange(command, arguments);
            assert_eq!(response["success"], true, "{response}");
            response
        }

        fn exchange(&mut self, command: &str, arguments: Value) -> Value {
            self.sequence += 1;
            let payload = serde_json::to_vec(&json!({
                "seq": self.sequence,
                "type": "request",
                "command": command,
                "arguments": arguments,
            }))
            .unwrap();
            write!(self.writer, "Content-Length: {}\r\n\r\n", payload.len()).unwrap();
            self.writer.write_all(&payload).unwrap();
            loop {
                let message = self.read();
                if message["type"] == "response" {
                    assert_eq!(message["request_seq"], self.sequence);
                    return message;
                }
                self.events.push(message);
            }
        }

        fn event(&mut self, name: &str) -> Value {
            if let Some(index) = self.events.iter().position(|event| event["event"] == name) {
                return self.events.remove(index);
            }
            loop {
                let message = self.read();
                if message["event"] == name {
                    return message;
                }
                self.events.push(message);
            }
        }
    }

    let reservation = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = reservation.local_addr().unwrap();
    drop(reservation);
    let proto = SandboxBuilder::new()
        .with_debugger_port(address.port())
        .build()
        .unwrap();
    let stop_on_entry = matches!(
        configuration,
        InitialDebugConfiguration::StopOnEntry | InitialDebugConfiguration::Restore
    );
    let restore = matches!(configuration, InitialDebugConfiguration::Restore);
    let live = matches!(configuration, InitialDebugConfiguration::LiveInspection);
    let script = if live {
        r#"function handler(event) {
    let finish = false;
    let getterCalls = 0;
    const obj = { a: 10, get b() { getterCalls++; return 20; }, c: 30 };
    const outer = 7;
    function run() {
        debugger;
        for (let i = 0; i < 5_000_000; i++) {
            if (finish) break;
        }
        return outer + getterCalls + obj.a - 10;
    }
    return run();
}"#
    } else {
        "let marker = 0;\nmarker = 1;\nfunction handler(event) {\n    return marker;\n}\nfunction recursive(n) {\n    if (n === 0) return 0;\n    return recursive(n - 1) + 1;\n}\nmarker = recursive(4);\nmarker += 1;\nfunction first() {\n    return 1;\n}\nfunction second() {\n    return 2;\n}\nconst pair = first() + second();\n"
    };
    let (completed, completion) = std::sync::mpsc::channel();
    let execution = std::thread::spawn(move || {
        let mut runtime = proto.load_runtime().unwrap();
        runtime.enable_debugger(stop_on_entry).unwrap();
        runtime
            .add_handler("handler", Script::from_content(script))
            .unwrap();
        let mut loaded = runtime.get_loaded_sandbox().unwrap();
        let snapshot = restore.then(|| loaded.snapshot().unwrap());
        let mut result = loaded.handle_event("handler", "{}".into(), None).unwrap();
        if let Some(snapshot) = snapshot {
            assert_eq!(result, "5");
            loaded.restore(snapshot).unwrap();
            result = loaded.handle_event("handler", "{}".into(), None).unwrap();
        }
        completed.send(result.clone()).unwrap();
        result
    });
    let writer = TcpStream::connect(address).unwrap();
    writer
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let reader = BufReader::new(writer.try_clone().unwrap());
    let mut client = Client {
        writer,
        reader,
        sequence: 0,
        events: vec![],
    };
    client.request("initialize", json!({ "adapterID": "hyperlight-js" }));
    client.request("attach", json!({}));
    if stop_on_entry {
        let response = client.exchange("continue", json!({ "threadId": 1 }));
        assert_eq!(response["success"], false);
        assert!(!client
            .events
            .iter()
            .any(|event| event["event"] == "stopped"));
    }
    if live {
        client.request("configurationDone", json!({}));
        assert_eq!(client.event("stopped")["body"]["reason"], "breakpoint");
        let stack = client.request("stackTrace", json!({ "threadId": 1 }));
        let frames = stack["body"]["stackFrames"].as_array().unwrap();
        assert_eq!(frames[0]["name"], "run");
        assert_eq!(frames[1]["name"], "handler");
        let parent = &frames[1]["id"];
        let parent_result = client.request(
            "evaluate",
            json!({ "frameId": parent, "expression": "typeof event", "context": "repl" }),
        );
        assert_eq!(parent_result["body"]["result"], "\"object\"");
        let result = client.request(
            "evaluate",
            json!({ "expression": "obj", "context": "repl" }),
        );
        let object = result["body"]["variablesReference"].as_u64().unwrap();
        assert_ne!(object, 0);
        let page = client.request(
            "variables",
            json!({ "variablesReference": object, "start": 1, "count": 1 }),
        );
        let properties = page["body"]["variables"].as_array().unwrap();
        assert_eq!(properties.len(), 1);
        assert_eq!(properties[0]["name"], "b");
        let watch = client.exchange(
            "evaluate",
            json!({ "expression": "getterCalls += 1", "context": "watch" }),
        );
        assert_eq!(watch["success"], false);
        let result = client.request(
            "evaluate",
            json!({ "expression": "getterCalls", "context": "repl" }),
        );
        assert_eq!(result["body"]["result"], "0");
        let failure = client.exchange(
            "evaluate",
            json!({ "expression": "while (true) {}", "context": "repl" }),
        );
        assert!(failure["message"].as_str().unwrap().contains("budget"));
        let result = client.request(
            "evaluate",
            json!({ "expression": "new Promise(() => {})", "context": "repl" }),
        );
        assert_eq!(result["body"]["result"], "[promise]");

        client.request("continue", json!({ "threadId": 1 }));
        client.request("pause", json!({ "threadId": 1 }));
        assert_eq!(client.event("stopped")["body"]["reason"], "pause");
        assert_eq!(
            client.exchange("variables", json!({ "variablesReference": object }))["success"],
            false
        );
        client.request(
            "evaluate",
            json!({ "expression": "finish = true", "context": "repl" }),
        );
        drop(client);
        assert_eq!(
            completion.recv_timeout(Duration::from_secs(10)).unwrap(),
            "7"
        );
        assert_eq!(execution.join().unwrap(), "7");
        return;
    }
    if !stop_on_entry {
        for (command, arguments) in [
            ("stackTrace", json!({ "threadId": 1 })),
            ("scopes", json!({ "frameId": 0 })),
            ("variables", json!({ "variablesReference": 1000 })),
            (
                "evaluate",
                json!({ "expression": "marker", "context": "repl" }),
            ),
            ("continue", json!({ "threadId": 1 })),
            ("next", json!({ "threadId": 1 })),
            ("stepIn", json!({ "threadId": 1 })),
            ("stepOut", json!({ "threadId": 1 })),
            ("pause", json!({ "threadId": 1 })),
        ] {
            let response = client.exchange(command, arguments);
            assert_eq!(response["success"], false, "{command}: {response}");
            assert!(response["message"].as_str().unwrap().contains("stopped"));
        }
        assert!(!client
            .events
            .iter()
            .any(|event| event["event"] == "stopped"));
    }
    if matches!(configuration, InitialDebugConfiguration::LostConnection) {
        drop(client);
        assert_eq!(
            completion.recv_timeout(Duration::from_secs(10)).unwrap(),
            "5"
        );
        assert_eq!(execution.join().unwrap(), "5");
        return;
    }
    if matches!(
        configuration,
        InitialDebugConfiguration::Empty | InitialDebugConfiguration::Disconnect
    ) {
        if matches!(configuration, InitialDebugConfiguration::Empty) {
            client.request(
                "setBreakpoints",
                json!({ "source": { "path": "handler.js" }, "breakpoints": [] }),
            );
            client.request("configurationDone", json!({}));
        } else {
            client.request("disconnect", json!({ "terminateDebuggee": false }));
        }
        assert_eq!(
            completion.recv_timeout(Duration::from_secs(10)).unwrap(),
            "5"
        );
        assert_eq!(execution.join().unwrap(), "5");
        assert!(!client
            .events
            .iter()
            .any(|event| event["event"] == "stopped"));
        return;
    }
    if !stop_on_entry {
        let source = json!({ "path": "handler.js" });
        let pending = client.request(
            "setBreakpoints",
            json!({ "source": source, "breakpoints": [{ "line": 1 }, { "line": 4 }] }),
        );
        for breakpoint in pending["body"]["breakpoints"].as_array().unwrap() {
            assert_eq!(breakpoint["verified"], false);
            let event = client.event("breakpoint");
            assert_eq!(event["body"]["breakpoint"]["id"], breakpoint["id"]);
            assert_eq!(event["body"]["breakpoint"]["verified"], true);
        }
        assert!(!client
            .events
            .iter()
            .any(|event| event["event"] == "stopped" || event["event"] == "continued"));
        client.request(
            "setBreakpoints",
            json!({ "source": source, "breakpoints": [] }),
        );
        let replacement = client.request(
            "setBreakpoints",
            json!({ "source": source, "breakpoints": [{ "line": 1 }, { "line": 4 }] }),
        );
        for breakpoint in replacement["body"]["breakpoints"].as_array().unwrap() {
            assert!(pending["body"]["breakpoints"]
                .as_array()
                .unwrap()
                .iter()
                .all(|previous| previous["id"] != breakpoint["id"]));
            let event = client.event("breakpoint");
            assert_eq!(event["body"]["breakpoint"]["id"], breakpoint["id"]);
            assert_eq!(event["body"]["breakpoint"]["verified"], true);
        }
        client.request("configurationDone", json!({}));
        assert_eq!(client.event("stopped")["body"]["reason"], "breakpoint");
        let stack = client.request("stackTrace", json!({ "threadId": 1 }));
        assert_eq!(stack["body"]["stackFrames"][0]["line"], 1);
        client.request(
            "setBreakpoints",
            json!({ "source": source, "breakpoints": [{ "line": 4 }] }),
        );
        client.event("breakpoint");
        client.request("continue", json!({ "threadId": 1 }));
        assert_eq!(client.event("stopped")["body"]["reason"], "breakpoint");
        let stack = client.request("stackTrace", json!({ "threadId": 1 }));
        assert_eq!(stack["body"]["stackFrames"][0]["line"], 4);
        client.request("disconnect", json!({ "terminateDebuggee": false }));
        assert_eq!(execution.join().unwrap(), "5");
        return;
    }
    client.request("configurationDone", json!({}));
    assert_eq!(client.event("stopped")["body"]["reason"], "entry");
    let stack = client.request("stackTrace", json!({ "threadId": 1 }));
    let source = stack["body"]["stackFrames"][0]["source"].clone();
    assert_eq!(stack["body"]["stackFrames"][0]["line"], 1);
    let response = client.exchange("disconnect", json!({ "terminateDebuggee": true }));
    assert_eq!(response["success"], false);
    assert!(response["message"]
        .as_str()
        .unwrap()
        .contains("not supported"));
    for context in [None, Some("hover"), Some("watch"), Some("repl")] {
        for frame_id in [None, Some(0)] {
            let response = client.exchange(
                "evaluate",
                json!({
                    "expression": "1 + 1", "frameId": frame_id, "context": context,
                }),
            );
            if context == Some("repl") {
                assert_eq!(response["success"], true, "{response}");
                assert_eq!(response["body"]["result"], "2");
            } else {
                assert_eq!(response["success"], false);
            }
        }
    }
    for frame_id in [
        -1,
        1,
        i64::from(u32::MAX),
        i64::from(u32::MAX) + 1,
        i64::MAX,
    ] {
        for (command, arguments) in [
            ("scopes", json!({ "frameId": frame_id })),
            (
                "evaluate",
                json!({ "expression": "marker", "frameId": frame_id, "context": "repl" }),
            ),
        ] {
            let response = client.exchange(command, arguments);
            assert_eq!(response["success"], false, "{command}: {frame_id}");
            assert!(!response["message"].as_str().unwrap().is_empty());
        }
    }
    for reference in [
        -1,
        0,
        1,
        999,
        1001,
        i64::from(u32::MAX),
        i64::from(u32::MAX) + 1,
        i64::MAX,
    ] {
        let response = client.exchange("variables", json!({ "variablesReference": reference }));
        assert_eq!(response["success"], false, "variables: {reference}");
    }
    let scopes = client.request("scopes", json!({ "frameId": 0 }));
    let reference = &scopes["body"]["scopes"][0]["variablesReference"];
    assert!(reference.as_u64().unwrap() > 0);
    let variables = client.request("variables", json!({ "variablesReference": reference }));
    assert!(variables["body"]["variables"].is_array());
    let unchanged = client.request("stackTrace", json!({ "threadId": 1 }));
    assert_eq!(unchanged["body"], stack["body"]);
    let pending = client.request(
        "setBreakpoints",
        json!({ "source": source, "breakpoints": [{ "line": 2 }, { "line": 4 }, { "line": 8 }, { "line": 11 }] }),
    );
    let pending = pending["body"]["breakpoints"].as_array().unwrap();
    assert!(pending
        .iter()
        .all(|breakpoint| breakpoint["verified"] == false));
    for breakpoint in pending {
        let event = client.event("breakpoint");
        assert_eq!(event["body"]["reason"], "changed");
        assert_eq!(event["body"]["breakpoint"]["id"], breakpoint["id"]);
        assert_eq!(event["body"]["breakpoint"]["line"], breakpoint["line"]);
        assert_eq!(event["body"]["breakpoint"]["verified"], true);
    }
    assert!(!client
        .events
        .iter()
        .any(|event| event["event"] == "stopped" || event["event"] == "continued"));
    let unchanged = client.request("stackTrace", json!({ "threadId": 1 }));
    assert_eq!(unchanged["body"], stack["body"]);
    client.request(
        "setBreakpoints",
        json!({ "source": source, "breakpoints": [] }),
    );
    let unchanged = client.request("stackTrace", json!({ "threadId": 1 }));
    assert_eq!(unchanged["body"], stack["body"]);
    let replacement = client.request(
        "setBreakpoints",
        json!({ "source": source, "breakpoints": [{ "line": 2 }, { "line": 4 }, { "line": 8 }, { "line": 11 }] }),
    );
    for breakpoint in replacement["body"]["breakpoints"].as_array().unwrap() {
        assert!(pending
            .iter()
            .all(|previous| previous["id"] != breakpoint["id"]));
        let event = client.event("breakpoint");
        assert_eq!(event["body"]["breakpoint"]["id"], breakpoint["id"]);
        assert_eq!(event["body"]["breakpoint"]["verified"], true);
    }
    assert!(!client
        .events
        .iter()
        .any(|event| event["event"] == "stopped" || event["event"] == "continued"));
    let unchanged_scopes = client.request("scopes", json!({ "frameId": 0 }));
    assert_eq!(unchanged_scopes["body"], scopes["body"]);
    let unchanged_variables =
        client.request("variables", json!({ "variablesReference": reference }));
    assert_eq!(unchanged_variables["body"], variables["body"]);
    client.request("continue", json!({ "threadId": 1 }));
    assert_eq!(client.event("stopped")["body"]["reason"], "breakpoint");
    let stack = client.request("stackTrace", json!({ "threadId": 1 }));
    assert_eq!(stack["body"]["stackFrames"][0]["line"], 2);
    let frame_id = &stack["body"]["stackFrames"][0]["id"];
    assert_ne!(frame_id, &json!(0));
    for (command, arguments) in [
        ("scopes", json!({ "frameId": 0 })),
        (
            "evaluate",
            json!({ "expression": "marker", "frameId": 0, "context": "repl" }),
        ),
        ("variables", json!({ "variablesReference": reference })),
    ] {
        let response = client.exchange(command, arguments);
        assert_eq!(
            response["success"], false,
            "{command} accepted a stale handle"
        );
    }
    let scopes = client.request("scopes", json!({ "frameId": frame_id }));
    let current_reference = &scopes["body"]["scopes"][0]["variablesReference"];
    assert_ne!(current_reference, reference);
    let variables = client.request(
        "variables",
        json!({ "variablesReference": current_reference }),
    );
    assert!(variables["body"]["variables"].is_array());
    client.request("continue", json!({ "threadId": 1 }));
    assert_eq!(client.event("stopped")["body"]["reason"], "breakpoint");
    let stack = client.request("stackTrace", json!({ "threadId": 1 }));
    assert_eq!(stack["body"]["stackFrames"][0]["line"], 8);
    client.request("stepIn", json!({ "threadId": 1 }));
    assert_eq!(client.event("stopped")["body"]["reason"], "step");
    let stack = client.request("stackTrace", json!({ "threadId": 1 }));
    assert_eq!(stack["body"]["stackFrames"][0]["line"], 7);
    assert_eq!(stack["body"]["totalFrames"], 3);
    client.request("stepOut", json!({ "threadId": 1 }));
    assert_eq!(client.event("stopped")["body"]["reason"], "breakpoint");
    let stack = client.request("stackTrace", json!({ "threadId": 1 }));
    assert_eq!(stack["body"]["stackFrames"][0]["line"], 8);
    assert_eq!(stack["body"]["totalFrames"], 3);
    client.request(
        "setBreakpoints",
        json!({ "source": source, "breakpoints": [{ "line": 4 }, { "line": 11 }] }),
    );
    client.request("stepOut", json!({ "threadId": 1 }));
    assert_eq!(client.event("stopped")["body"]["reason"], "step");
    let stack = client.request("stackTrace", json!({ "threadId": 1 }));
    assert_eq!(stack["body"]["stackFrames"][0]["line"], 8);
    assert_eq!(stack["body"]["totalFrames"], 2);
    client.request("continue", json!({ "threadId": 1 }));
    assert_eq!(client.event("stopped")["body"]["reason"], "breakpoint");
    let stack = client.request("stackTrace", json!({ "threadId": 1 }));
    assert_eq!(stack["body"]["stackFrames"][0]["line"], 11);
    client.request(
        "setBreakpoints",
        json!({ "source": source, "breakpoints": [{ "line": 4 }, { "line": 13 }] }),
    );
    client.request("continue", json!({ "threadId": 1 }));
    assert_eq!(client.event("stopped")["body"]["reason"], "breakpoint");
    let stack = client.request("stackTrace", json!({ "threadId": 1 }));
    assert_eq!(stack["body"]["stackFrames"][0]["name"], "first");
    assert_eq!(stack["body"]["stackFrames"][0]["line"], 13);
    assert_eq!(stack["body"]["totalFrames"], 2);
    client.request("next", json!({ "threadId": 1 }));
    assert_eq!(client.event("stopped")["body"]["reason"], "step");
    let stack = client.request("stackTrace", json!({ "threadId": 1 }));
    assert_eq!(stack["body"]["stackFrames"][0]["line"], 18);
    assert_eq!(stack["body"]["totalFrames"], 1);
    client.request("continue", json!({ "threadId": 1 }));
    assert_eq!(client.event("stopped")["body"]["reason"], "entry");
    let stack = client.request("stackTrace", json!({ "threadId": 1 }));
    assert_eq!(stack["body"]["stackFrames"][0]["line"], 4);
    if restore {
        let frame_id = &stack["body"]["stackFrames"][0]["id"];
        let scopes = client.request("scopes", json!({ "frameId": frame_id }));
        let reference = &scopes["body"]["scopes"][0]["variablesReference"];
        client.request("continue", json!({ "threadId": 1 }));
        assert_eq!(client.event("stopped")["body"]["reason"], "entry");
        let mut restored = client.request("stackTrace", json!({ "threadId": 1 }));
        assert_ne!(restored["body"]["stackFrames"][0]["id"], *frame_id);
        for (command, arguments) in [
            ("scopes", json!({ "frameId": frame_id })),
            (
                "evaluate",
                json!({ "expression": "marker", "frameId": frame_id, "context": "repl" }),
            ),
            ("variables", json!({ "variablesReference": reference })),
        ] {
            assert_eq!(
                client.exchange(command, arguments)["success"],
                false,
                "{command} accepted a handle from before snapshot restore"
            );
        }
        let scopes = client.request(
            "scopes",
            json!({ "frameId": restored["body"]["stackFrames"][0]["id"] }),
        );
        let restored_reference = &scopes["body"]["scopes"][0]["variablesReference"];
        assert_ne!(restored_reference, reference);
        let variables = client.request(
            "variables",
            json!({ "variablesReference": restored_reference }),
        );
        assert!(variables["body"]["variables"].is_array());
        for (restored, original) in restored["body"]["stackFrames"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .zip(stack["body"]["stackFrames"].as_array().unwrap())
        {
            assert_ne!(restored["id"], original["id"]);
            restored["id"] = original["id"].clone();
        }
        assert_eq!(restored["body"], stack["body"]);
    }
    client.request("disconnect", json!({ "terminateDebuggee": false }));
    assert_eq!(execution.join().unwrap(), "5");
}

#[test]
fn handle_event() {
    let handler = Script::from_content(
        r#"
        function handler(event) {
            event.result = "Hello, " + event.name + "!";
            return event
        }
        "#,
    );

    let event = r#"
    {
        "name": "world",
        "result": ""
    }"#;

    let proto_js_sandbox = SandboxBuilder::new().build().unwrap();
    let mut sandbox = proto_js_sandbox.load_runtime().unwrap();

    sandbox.add_handler("handler", handler).unwrap();

    let mut loaded_sandbox = sandbox.get_loaded_sandbox().unwrap();

    let res = loaded_sandbox.handle_event("handler", event.to_string(), None);
    assert!(res.is_ok());

    let res = res.unwrap();
    assert_eq!(res, r#"{"name":"world","result":"Hello, world!"}"#);
}

#[test]
fn check_javascript_handler_returns_value() {
    let handler = Script::from_content(
        r#"
        function handler(event) {
            1
        }
        "#,
    );

    let event = r#"{}"#;

    let proto_js_sandbox = SandboxBuilder::new().build().unwrap();
    let mut sandbox = proto_js_sandbox.load_runtime().unwrap();

    sandbox.add_handler("handler", handler).unwrap();

    let mut loaded_sandbox = sandbox.get_loaded_sandbox().unwrap();

    let res = loaded_sandbox.handle_event("handler", event.to_string(), None);

    assert!(res.is_err());

    let err = res.unwrap_err();

    assert_eq!(
        err.to_string(),
        "Guest error occurred GuestError: Error: The handler function did not return a value"
    );
}

#[test]
fn add_handler_rejects_empty_name() {
    let proto = SandboxBuilder::new().build().unwrap();
    let mut sandbox = proto.load_runtime().unwrap();

    let script = Script::from_content("function handler(e) { return e; }");
    let result = sandbox.add_handler("", script);
    assert!(result.is_err(), "Empty handler name should be rejected");
    let err = format!("{}", result.unwrap_err());
    assert!(
        err.contains("must not be empty"),
        "Error should mention empty name, got: {err}"
    );
}

#[test]
fn remove_handler_rejects_empty_name() {
    let proto = SandboxBuilder::new().build().unwrap();
    let mut sandbox = proto.load_runtime().unwrap();

    let result = sandbox.remove_handler("");
    assert!(result.is_err(), "Empty handler name should be rejected");
    let err = format!("{}", result.unwrap_err());
    assert!(
        err.contains("must not be empty"),
        "Error should mention empty name, got: {err}"
    );
}

#[test]
fn handle_event_rejects_empty_name() {
    let handler = Script::from_content("function handler(e) { return e; }");
    let proto = SandboxBuilder::new().build().unwrap();
    let mut sandbox = proto.load_runtime().unwrap();
    sandbox.add_handler("handler", handler).unwrap();
    let mut loaded = sandbox.get_loaded_sandbox().unwrap();

    let result = loaded.handle_event("", "{}".to_string(), None);
    assert!(result.is_err(), "Empty handler name should be rejected");
    let err = format!("{}", result.unwrap_err());
    assert!(
        err.contains("must not be empty"),
        "Error should mention empty name, got: {err}"
    );
}
