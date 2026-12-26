use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

pub const MAX_OUTPUT_CHARS: usize = 200_000;
pub const DEFAULT_TIMEOUT_MS: u64 = 60_000;
pub const MAX_TIMEOUT_MS: u64 = 600_000;

#[derive(Debug, thiserror::Error)]
pub enum ExecError {
    #[error("{0}")]
    Invalid(String),
    #[error("shell '{0}' is not installed or not on PATH")]
    MissingShell(String),
    #[error("{0}")]
    Io(String),
}

pub type Result<T> = std::result::Result<T, ExecError>;

async fn drain(
    stream: &mut (impl tokio::io::AsyncRead + Unpin),
    bytes: &mut Vec<u8>,
) -> std::io::Result<()> {
    // Four bytes per Unicode scalar plus one byte to detect overflow.
    (&mut *stream)
        .take((MAX_OUTPUT_CHARS * 4 + 1) as u64)
        .read_to_end(bytes)
        .await?;
    tokio::io::copy(stream, &mut tokio::io::sink()).await?;
    Ok(())
}

fn decode_output(bytes: Vec<u8>) -> (String, bool) {
    let text = String::from_utf8(bytes)
        .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned());
    truncate(text)
}

fn truncate(mut s: String) -> (String, bool) {
    if let Some((end, _)) = s.char_indices().nth(MAX_OUTPUT_CHARS) {
        s.truncate(end);
        (s, true)
    } else {
        (s, false)
    }
}

/// Default shell for this platform: PowerShell on Windows, bash on
/// Linux. Callers may pick another shell explicitly; there is no
/// silent fallback when the chosen shell is missing.
pub fn default_shell() -> &'static str {
    if cfg!(windows) { "powershell" } else { "bash" }
}

/// Map a shell name to (program, leading args). The command itself
/// is passed as one final argument, unchanged.
fn shell_invocation(shell: &str) -> Result<(&'static str, &'static [&'static str])> {
    match shell {
        "powershell" => Ok(("powershell", &["-NoProfile", "-NonInteractive", "-Command"])),
        "pwsh" => Ok(("pwsh", &["-NoProfile", "-NonInteractive", "-Command"])),
        "cmd" => Ok(("cmd", &["/C"])),
        "bash" => Ok(("bash", &["-c"])),
        "sh" => Ok(("sh", &["-c"])),
        other => Err(ExecError::Invalid(format!(
            "shell must be powershell, pwsh, cmd, bash or sh, got '{other}'"
        ))),
    }
}

/// Run a local shell command and report bounded text and the exit code.
/// For this state-changing tool the
/// gateway approval gate applies. On timeout the child is killed
/// and partial output is returned with `timed_out: true` and
/// `exit_code: null`.
pub async fn run(
    command: &str,
    cwd: Option<&str>,
    timeout_ms: Option<u64>,
    shell: Option<&str>,
) -> Result<Value> {
    if command.trim().is_empty() {
        return Err(ExecError::Invalid("command must not be empty".to_string()));
    }
    let timeout_ms = timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);
    if timeout_ms == 0 || timeout_ms > MAX_TIMEOUT_MS {
        return Err(ExecError::Invalid(format!(
            "timeout_ms must be between 1 and {MAX_TIMEOUT_MS}, got {timeout_ms}"
        )));
    }
    let shell_name: &str = match shell {
        Some(s) => s,
        None => default_shell(),
    };
    let (program, lead_args) = shell_invocation(shell_name)?;
    if let Some(dir) = cwd {
        let p = Path::new(dir);
        if !p.is_dir() {
            return Err(ExecError::Invalid(format!(
                "cwd is not an existing directory: {dir}"
            )));
        }
    }

    let mut cmd = Command::new(program);
    cmd.args(lead_args)
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }

    let started = Instant::now();
    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ExecError::MissingShell(shell_name.to_string())
        } else {
            ExecError::Io(format!("failed to run {program}: {e}"))
        }
    })?;
    let mut stdout_pipe = child.stdout.take().expect("stdout piped");
    let mut stderr_pipe = child.stderr.take().expect("stderr piped");
    // Descendants may inherit the pipes after the immediate shell exits.
    // Keep bytes already read when the shared deadline cancels the readers.
    let mut stdout_bytes = Vec::new();
    let mut stderr_bytes = Vec::new();
    let work = async {
        tokio::try_join!(
            child.wait(),
            drain(&mut stdout_pipe, &mut stdout_bytes),
            drain(&mut stderr_pipe, &mut stderr_bytes),
        )
    };
    let timeout = Duration::from_millis(timeout_ms);
    let (exit_code, timed_out) = match tokio::time::timeout(timeout, work).await {
        Ok(Ok((status, (), ()))) => (status.code(), false),
        Ok(Err(e)) => return Err(ExecError::Io(format!("failed collecting {program}: {e}"))),
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            (None, true)
        }
    };
    let (stdout, t1) = decode_output(stdout_bytes);
    let (stderr, t2) = decode_output(stderr_bytes);

    let mut result = json!({
        "shell": shell_name,
        "cwd": cwd,
        "exit_code": exit_code,
        "timed_out": timed_out,
        "timeout_ms": timeout_ms,
        "duration_ms": started.elapsed().as_millis() as u64,
        "truncated": t1 || t2,
    });
    result["stdout"] = Value::String(stdout);
    result["stderr"] = Value::String(stderr);
    Ok(result)
}

fn executable_candidates(name: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let has_sep = name.contains('/') || name.contains('\\');
    let bases: Vec<PathBuf> = if has_sep {
        vec![PathBuf::from(name)]
    } else {
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|dir| dir.join(name))
            .collect()
    };
    for base in bases {
        if base.is_file() {
            out.push(base.clone());
        }
        // Windows: also try PATHEXT extensions when the name has none.
        if cfg!(windows) && base.extension().is_none() {
            let pathext =
                std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
            for ext in pathext.split(';').filter(|e| !e.is_empty()) {
                let candidate = base.with_extension(ext.trim_start_matches('.'));
                if candidate.is_file() {
                    out.push(candidate);
                }
            }
        }
    }
    out
}

/// exec.which: look a program name up on PATH (PATHEXT included on
/// Windows) and report every match in PATH order. Read-only.
pub fn which(name: &str) -> Result<Value> {
    if name.trim().is_empty() {
        return Err(ExecError::Invalid("name must not be empty".to_string()));
    }
    let matches: Vec<String> = executable_candidates(name)
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    Ok(json!({
        "name": name,
        "found": !matches.is_empty(),
        "path": matches.first(),
        "matches": matches,
    }))
}

/// exec.env: report environment variables of this module process.
/// With `name`, only that variable; without, all of them sorted by
/// name. Values can contain secrets, so this is a state-changing
/// class tool for approval purposes even though it only reads.
pub fn env(name: Option<&str>) -> Result<Value> {
    match name {
        Some(key) => {
            if key.trim().is_empty() {
                return Err(ExecError::Invalid("name must not be empty".to_string()));
            }
            Ok(json!({
                "name": key,
                "present": std::env::var_os(key).is_some(),
                "value": std::env::var(key).ok(),
            }))
        }
        None => {
            let mut vars: Vec<(String, String)> = std::env::vars().collect();
            vars.sort_by(|a, b| a.0.cmp(&b.0));
            let map: serde_json::Map<String, Value> = vars
                .into_iter()
                .map(|(k, v)| (k, Value::String(v)))
                .collect();
            Ok(json!({ "variables": map }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn run_echo_returns_stdout_and_exit_code() {
        let (shell, command) = if cfg!(windows) {
            ("powershell", "Write-Output joons-exec-ok")
        } else {
            ("bash", "echo joons-exec-ok")
        };
        let v = run(command, None, Some(30_000), Some(shell)).await.unwrap();
        assert_eq!(v["exit_code"], json!(0), "{v}");
        assert!(
            v["stdout"].as_str().unwrap().contains("joons-exec-ok"),
            "{v}"
        );
        assert_eq!(v["timed_out"], json!(false));
    }

    #[tokio::test]
    async fn run_nonzero_exit_is_reported_not_hidden() {
        let (shell, command) = if cfg!(windows) {
            ("cmd", "exit 3")
        } else {
            ("sh", "exit 3")
        };
        let v = run(command, None, Some(30_000), Some(shell)).await.unwrap();
        assert_eq!(v["exit_code"], json!(3), "{v}");
    }

    #[tokio::test]
    async fn bounded_drain_preserves_utf8_prefix_and_consumes_excess() {
        let text = "🌐".repeat(MAX_OUTPUT_CHARS + 10);
        let mut stream = text.as_bytes();
        let mut bytes = Vec::new();
        drain(&mut stream, &mut bytes).await.unwrap();
        assert!(stream.is_empty());
        assert_eq!(bytes.len(), MAX_OUTPUT_CHARS * 4 + 1);
        let (prefix, clipped) = truncate(String::from_utf8_lossy(&bytes).into_owned());
        assert!(clipped);
        assert_eq!(prefix, &text[..MAX_OUTPUT_CHARS * 4]);
    }

    #[tokio::test]
    async fn run_timeout_kills_and_reports() {
        let (shell, command) = if cfg!(windows) {
            ("powershell", "Start-Sleep -Seconds 30")
        } else {
            ("sh", "printf partial; sleep 6")
        };
        let v = run(command, None, Some(300), Some(shell)).await.unwrap();
        assert_eq!(v["timed_out"], json!(true), "{v}");
        #[cfg(unix)]
        {
            assert_eq!(v["stdout"], "partial");
            assert!(v["duration_ms"].as_u64().unwrap() < 5000);
        }
        assert_eq!(v["exit_code"], Value::Null, "{v}");
    }

    #[tokio::test]
    async fn run_rejects_bad_inputs() {
        assert!(run("  ", None, None, None).await.is_err());
        assert!(run("echo x", None, Some(0), None).await.is_err());
        assert!(
            run("echo x", None, Some(MAX_TIMEOUT_MS + 1), None)
                .await
                .is_err()
        );
        assert!(run("echo x", None, None, Some("fish")).await.is_err());
        assert!(
            run(
                "echo x",
                Some("Z:/definitely/not/here-joons-exec"),
                None,
                None
            )
            .await
            .is_err()
        );
    }

    #[test]
    fn output_decoding_keeps_text_boundaries_and_reuses_valid_input() {
        for bytes in [
            b"".to_vec(),
            b"ascii".to_vec(),
            "한글😄".as_bytes().to_vec(),
            b"bad\xff\xe2\x82".to_vec(),
        ] {
            let expected = String::from_utf8_lossy(&bytes).into_owned();
            assert_eq!(decode_output(bytes), (expected, false));
        }
        let text = "한".repeat(MAX_OUTPUT_CHARS);
        assert_eq!(
            decode_output(text.as_bytes().to_vec()),
            (text.clone(), false)
        );
        let mut over = text.as_bytes().to_vec();
        over.push(0xff);
        assert_eq!(decode_output(over), (text, true));
        let bytes = b"text".to_vec();
        let input = bytes.as_ptr();
        let (out, _) = decode_output(bytes);
        assert_eq!(out.as_ptr(), input);
    }

    #[test]
    fn which_finds_shell_and_misses_unknown() {
        let shell = default_shell();
        let v = which(shell).unwrap();
        assert_eq!(v["found"], json!(true), "{v}");
        let v = which("joons-exec-no-such-program-xyz").unwrap();
        assert_eq!(v["found"], json!(false), "{v}");
        assert!(which("").is_err());
    }

    #[test]
    fn env_named_lookup() {
        // PATH is set in every test environment we support.
        let v = env(Some("PATH")).unwrap();
        assert_eq!(v["present"], json!(true), "{v}");
        let v = env(Some("JOONS_EXEC_NO_SUCH_VAR_XYZ")).unwrap();
        assert_eq!(v["present"], json!(false), "{v}");
    }
}
