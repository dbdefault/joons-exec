use std::sync::Arc;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ErrorData, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    ToolAnnotations,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ServerHandler, ServiceExt, transport::stdio};
use serde_json::{Map, Value, json};

use crate::tools::{self, ExecError};
use crate::{MODULE, REVISION};

fn schema(props: &[(&str, &str, &str)], required: &[&str]) -> Arc<Map<String, Value>> {
    let mut properties = Map::new();
    for (name, kind, desc) in props {
        properties.insert(name.to_string(), json!({"type": kind, "description": desc}));
    }
    let value = json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    });
    Arc::new(value.as_object().unwrap().clone())
}

fn probe_response(tool: &str) -> Option<Value> {
    // Isolated contract probe: never run a command or read the env.
    if std::env::var("JOONS_CONTRACT_PROBE").as_deref() == Ok("1") {
        Some(json!({"ok": true, "probe": true, "tool": tool,
            "note": "isolated contract probe; no command executed"}))
    } else {
        None
    }
}

fn annotations(read_only: bool) -> ToolAnnotations {
    ToolAnnotations::new()
        .read_only(read_only)
        .destructive(!read_only)
        .idempotent(read_only)
        .open_world(false)
}

struct ToolDef {
    name: &'static str,
    description: &'static str,
    props: &'static [(&'static str, &'static str, &'static str)],
    required: &'static [&'static str],
    read_only: bool,
}

const TOOLS: &[ToolDef] = &[
    ToolDef {
        name: "exec.run",
        description: "Run one approved command in the local shell. Required argument: command. Optional arguments: cwd, timeout_ms and shell. Each output stream is limited to 200,000 characters. Check exit_code, truncated, timed_out and encoding_lossy. PowerShell, pwsh and cmd emit UTF-8. encoding_lossy is true when stdout or stderr was not valid UTF-8. The deadline includes output collection.",
        props: &[
            (
                "command",
                "string",
                "Required. Nonblank command line, passed to the shell unchanged",
            ),
            ("cwd", "string", "Optional. Working directory (must exist)"),
            (
                "timeout_ms",
                "integer",
                "Optional. Kill after this many milliseconds (default 60000, max 600000)",
            ),
            (
                "shell",
                "string",
                "Optional. powershell, pwsh, cmd, bash or sh (default: powershell on Windows, bash on Linux)",
            ),
        ],
        required: &["command"],
        read_only: false,
    },
    ToolDef {
        name: "exec.which",
        description: "Look a program name up on PATH and report every match in PATH order.",
        props: &[("name", "string", "Program name")],
        required: &["name"],
        read_only: true,
    },
    ToolDef {
        name: "exec.env",
        description: "Report environment names or presence. All values are redacted except validated OS, PROCESSOR_ARCHITECTURE and NUMBER_OF_PROCESSORS on explicit lookup. Requires user approval.",
        props: &[("name", "string", "Variable name; omit for all variables")],
        required: &[],
        read_only: false,
    },
];

#[derive(Clone, Default)]
pub struct ExecServer;

impl ExecServer {
    fn tools(&self) -> Vec<Tool> {
        TOOLS
            .iter()
            .map(|def| {
                let mut tool =
                    Tool::new(def.name, def.description, schema(def.props, def.required));
                tool.annotations = Some(annotations(def.read_only));
                tool
            })
            .collect()
    }
}

fn invalid_argument(message: String, data: Value) -> ErrorData {
    let mut error = ErrorData::invalid_params(message, None);
    error.data = Some(data);
    error
}

fn arg<'a>(args: &'a Map<String, Value>, name: &str) -> Result<&'a str, ErrorData> {
    match args.get(name) {
        Some(Value::String(value)) => Ok(value),
        Some(value) => Err(invalid_argument(
            format!("expected a string for '{name}'"),
            json!({"error_code": "INVALID_ARGUMENTS", "field": name, "received": value}),
        )),
        None => Err(invalid_argument(
            format!("missing string argument '{name}'"),
            json!({"error_code": "INVALID_ARGUMENTS", "field": name, "missing": true}),
        )),
    }
}

fn opt_arg<'a>(args: &'a Map<String, Value>, name: &str) -> Result<Option<&'a str>, ErrorData> {
    args.get(name).map(|_| arg(args, name)).transpose()
}

fn nonblank_arg<'a>(args: &'a Map<String, Value>, name: &str) -> Result<&'a str, ErrorData> {
    let value = arg(args, name)?;
    if value.trim().is_empty() {
        return Err(invalid_argument(
            format!("{name} must not be empty"),
            json!({"error_code": "INVALID_ARGUMENTS", "field": name, "received": value}),
        ));
    }
    Ok(value)
}

fn validate_keys(tool: &str, args: &Map<String, Value>) -> Result<(), ErrorData> {
    if let Some(def) = TOOLS.iter().find(|def| def.name == tool)
        && args
            .keys()
            .any(|key| !def.props.iter().any(|(name, _, _)| name == key))
    {
        return Err(ErrorData::invalid_params("unsupported argument", None));
    }
    Ok(())
}

#[test]
fn invalid_filters_never_become_omissions() {
    let mut args = Map::new();
    assert_eq!(opt_arg(&args, "name").unwrap(), None);
    for key in ["name", "cwd", "shell"] {
        for invalid in [Value::Null, json!(123), json!(false), json!([])] {
            args.insert(key.into(), invalid);
            assert!(opt_arg(&args, key).is_err());
        }
        args.insert(key.into(), json!("fixture"));
        assert_eq!(opt_arg(&args, key).unwrap(), Some("fixture"));
        args.clear();
    }
    args.insert("nam".into(), json!("fixture"));
    assert!(validate_keys("exec.env", &args).is_err());
    let tool = ExecServer
        .tools()
        .into_iter()
        .find(|t| t.name == "exec.which")
        .unwrap();
    assert_eq!(tool.input_schema["required"], json!(["name"]));
}

#[test]
fn missing_required_argument_reports_invalid_arguments() {
    let args = Map::new();
    let error = arg(&args, "name").unwrap_err();
    let data = error.data.as_ref().expect("missing argument error data");
    assert_eq!(data["error_code"], "INVALID_ARGUMENTS", "{data}");
    assert_eq!(data["field"], "name", "{data}");
    assert_eq!(data["missing"], true, "{data}");
}

#[test]
fn whitespace_only_which_name_reports_invalid_arguments() {
    for blank in ["", " ", "   ", "\t\n"] {
        let mut args = Map::new();
        args.insert("name".into(), json!(blank));
        let error = nonblank_arg(&args, "name").unwrap_err();
        let data = error.data.as_ref().expect("blank argument error data");
        assert_eq!(data["error_code"], "INVALID_ARGUMENTS", "{data}");
        assert_eq!(data["field"], "name", "{data}");
        assert_eq!(data["received"], json!(blank), "{data}");
        assert!(error.message.contains("name must not be empty"), "{error}");
    }
}

#[test]
fn exec_run_description_and_schema_mark_required_and_optional_arguments() {
    let tool = ExecServer
        .tools()
        .into_iter()
        .find(|t| t.name == "exec.run")
        .unwrap();
    let description = tool.description.as_deref().unwrap_or_default();
    assert!(
        description.contains("Required argument: command."),
        "{description}"
    );
    assert!(
        description.contains("Optional arguments: cwd, timeout_ms and shell."),
        "{description}"
    );
    assert_eq!(tool.input_schema["required"], json!(["command"]));
    for (name, prefix) in [
        ("command", "Required."),
        ("cwd", "Optional."),
        ("timeout_ms", "Optional."),
        ("shell", "Optional."),
    ] {
        let text = tool.input_schema["properties"][name]["description"]
            .as_str()
            .unwrap();
        assert!(text.starts_with(prefix), "{name}: {text}");
    }
}

fn map_err(e: ExecError) -> ErrorData {
    match e {
        ExecError::Invalid(m) => ErrorData::invalid_params(m, None),
        ExecError::MissingShell(p) => {
            ErrorData::internal_error(format!("shell '{p}' is not installed or not on PATH"), None)
        }
        ExecError::Io(m) => ErrorData::internal_error(m, None),
    }
}

impl ServerHandler for ExecServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("joons-exec", REVISION).with_title(MODULE))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(self.tools()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let args = request.arguments.unwrap_or_default();
        validate_keys(request.name.as_ref(), &args)?;
        if request.name == "exec.which" {
            nonblank_arg(&args, "name")?;
        }
        if TOOLS
            .iter()
            .any(|d| d.name == request.name.as_ref() && d.read_only)
            && let Some(probe) = probe_response(request.name.as_ref())
        {
            return Ok(CallToolResult::structured(probe).into());
        }
        let value = match request.name.as_ref() {
            "exec.run" => {
                let timeout_ms = match args.get("timeout_ms") {
                    None => None,
                    Some(v) => Some(v.as_u64().ok_or_else(|| {
                        ErrorData::invalid_params(
                            "timeout_ms must be a non-negative integer".to_string(),
                            None,
                        )
                    })?),
                };
                tools::run(
                    arg(&args, "command")?,
                    opt_arg(&args, "cwd")?,
                    timeout_ms,
                    opt_arg(&args, "shell")?,
                )
                .await
            }
            "exec.which" => tools::which(arg(&args, "name")?),
            "exec.env" => tools::env(opt_arg(&args, "name")?),
            other => {
                return Err(ErrorData::invalid_params(
                    format!("unknown tool '{other}'"),
                    None,
                ));
            }
        }
        .map_err(map_err)?;
        if request.name == "exec.run" && value["ok"] == false {
            return Ok(CallToolResult::structured_error(value).into());
        }
        Ok(CallToolResult::structured(value).into())
    }
}

pub async fn serve_stdio() -> Result<(), Box<dyn std::error::Error>> {
    let server = ExecServer;
    server.serve(stdio()).await?.waiting().await?;
    Ok(())
}
