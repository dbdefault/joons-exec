use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

fn call_which(arguments: Option<Value>) -> Value {
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_joons-exec"));
    cmd.current_dir(dir.path())
        .arg("serve")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env("JOONS_CONTRACT_PROBE", "1");
    let mut child = cmd.spawn().unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut params = json!({"name": "exec.which"});
    if let Some(arguments) = arguments {
        params["arguments"] = arguments;
    }
    let mut reply = None;
    for message in [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-06-18","capabilities":{},
            "clientInfo":{"name":"test","version":"1"}}}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":params}),
    ] {
        writeln!(input, "{message}").unwrap();
        if let Some(id) = message.get("id") {
            let response = lines
                .by_ref()
                .map(|s| serde_json::from_str::<Value>(&s.unwrap()).unwrap())
                .find(|r| r.get("id") == Some(id))
                .unwrap();
            if id == 2 {
                reply = Some(response);
            }
        }
    }
    drop(input);
    assert!(child.wait().unwrap().success());
    reply.unwrap()
}

#[test]
fn which_non_string_name_reports_structured_type_error() {
    let reply = call_which(Some(json!({"name": 123})));
    assert_eq!(reply["error"]["code"], -32602, "{reply}");
    assert_eq!(
        reply["error"]["data"]["error_code"], "INVALID_ARGUMENTS",
        "{reply}"
    );
    assert_eq!(reply["error"]["data"]["field"], "name", "{reply}");
    assert_eq!(reply["error"]["data"]["received"], 123, "{reply}");
    assert!(
        reply["error"]["message"]
            .as_str()
            .unwrap()
            .contains("expected a string"),
        "{reply}"
    );
    assert!(
        !reply["error"]["message"]
            .as_str()
            .unwrap()
            .contains("missing"),
        "{reply}"
    );
}

#[test]
fn which_missing_name_reports_structured_missing_argument() {
    let reply = call_which(None);
    assert_eq!(reply["error"]["code"], -32602, "{reply}");
    assert_eq!(
        reply["error"]["data"]["error_code"], "INVALID_ARGUMENTS",
        "{reply}"
    );
    assert_eq!(reply["error"]["data"]["field"], "name", "{reply}");
    assert_eq!(reply["error"]["data"]["missing"], true, "{reply}");
    assert!(reply["error"]["data"].get("received").is_none(), "{reply}");
    assert!(
        reply["error"]["message"]
            .as_str()
            .unwrap()
            .contains("missing string argument 'name'"),
        "{reply}"
    );
}

#[test]
fn which_whitespace_only_name_reports_invalid_arguments() {
    let reply = call_which(Some(json!({"name": "   "})));
    assert_eq!(reply["error"]["code"], -32602, "{reply}");
    assert_eq!(
        reply["error"]["data"]["error_code"], "INVALID_ARGUMENTS",
        "{reply}"
    );
    assert_eq!(reply["error"]["data"]["field"], "name", "{reply}");
    assert_eq!(reply["error"]["data"]["received"], "   ", "{reply}");
    assert!(
        reply["error"]["message"]
            .as_str()
            .unwrap()
            .contains("name must not be empty"),
        "{reply}"
    );
}

#[test]
fn rpc_failures_reach_the_caller_without_logging_private_fields() {
    for level in [None, Some("trace"), Some("rmcp::service=trace")] {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("stderr");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_joons-exec"));
        cmd.current_dir(dir.path())
            .arg("serve")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&log).unwrap())
            .env_remove("RUST_LOG");
        if let Some(level) = level {
            cmd.env("RUST_LOG", level);
        }
        let mut child = cmd.spawn().unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let marker = "private-fixture-689321";
        for message in [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                "protocolVersion":"2025-06-18","capabilities":{},
                "clientInfo":{"name":"test","version":"1"}}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
                "name":marker,"arguments":{"path":marker,"content":marker}}}),
        ] {
            writeln!(input, "{message}").unwrap();
            if let Some(id) = message.get("id") {
                let reply = lines
                    .by_ref()
                    .map(|s| serde_json::from_str::<Value>(&s.unwrap()).unwrap())
                    .find(|r| r.get("id") == Some(id))
                    .unwrap();
                if id == 2 {
                    assert!(reply["error"].is_object() || reply["result"]["isError"] == true);
                }
            }
        }
        drop(input);
        assert!(child.wait().unwrap().success());
        assert!(!std::fs::read_to_string(log).unwrap().contains(marker));
    }
}
