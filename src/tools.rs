use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

pub const MAX_OUTPUT_CHARS: usize = 200_000;
const DRAIN_CAP_BYTES: usize = MAX_OUTPUT_CHARS * 4 + 1;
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
        .take(DRAIN_CAP_BYTES as u64)
        .read_to_end(bytes)
        .await?;
    tokio::io::copy(stream, &mut tokio::io::sink()).await?;
    Ok(())
}

fn decode_output(bytes: Vec<u8>) -> (String, bool, bool) {
    match String::from_utf8(bytes) {
        Ok(text) => {
            let (text, truncated) = truncate(text);
            (text, truncated, false)
        }
        Err(err) => {
            let utf8 = err.utf8_error();
            let at_drain_cap = err.as_bytes().len() == DRAIN_CAP_BYTES;
            if utf8.error_len().is_none() && at_drain_cap {
                let bytes = err.into_bytes();
                let prefix = bytes[..utf8.valid_up_to()].to_vec();
                let text = String::from_utf8(prefix).expect("valid UTF-8 prefix");
                let (text, _) = truncate(text);
                (text, true, false)
            } else {
                let (text, truncated) =
                    truncate(String::from_utf8_lossy(err.as_bytes()).into_owned());
                (text, truncated, true)
            }
        }
    }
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
/// is passed as one final argument. PowerShell, pwsh and cmd receive
/// a UTF-8 encoding prefix so redirected stdout/stderr are not left
/// on the Windows OEM/ANSI code page.
fn shell_invocation(shell: &str) -> Result<(&'static str, &'static [&'static str])> {
    match shell {
        "powershell" => Ok(("powershell", &["-NoProfile", "-NonInteractive", "-Command"])),
        "pwsh" => Ok(("pwsh", &["-NoProfile", "-NonInteractive", "-Command"])),
        "cmd" => Ok(("cmd", &["/D", "/S", "/C"])),
        "bash" => Ok(("bash", &["-c"])),
        "sh" => Ok(("sh", &["-c"])),
        other => Err(ExecError::Invalid(format!(
            "shell must be powershell, pwsh, cmd, bash or sh, got '{other}'"
        ))),
    }
}

/// UTF-8 without BOM. Windows PowerShell 5.1 otherwise writes
/// redirected streams in the OEM/ANSI code page (CP949 on Korean
/// Windows), which UTF-8 decoding then garbles.
const POWERSHELL_UTF8_PREFIX: &str = "$OutputEncoding = [Console]::InputEncoding = [Console]::OutputEncoding = (New-Object System.Text.UTF8Encoding $false);\n";

/// Prefix native Windows shells so console and pipeline output use
/// UTF-8. The caller's command text is appended unchanged.
fn wrap_shell_command(shell: &str, command: &str) -> String {
    match shell {
        "powershell" | "pwsh" => {
            let mut wrapped = String::with_capacity(POWERSHELL_UTF8_PREFIX.len() + command.len());
            wrapped.push_str(POWERSHELL_UTF8_PREFIX);
            wrapped.push_str(command);
            wrapped
        }
        "cmd" => {
            let mut wrapped = String::from("chcp 65001>nul & ");
            wrapped.push_str(command);
            wrapped
        }
        _ => command.to_string(),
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

    let wrapped = wrap_shell_command(shell_name, command);
    let mut cmd = Command::new(program);
    cmd.args(lead_args);
    // cmd.exe parses the rest of its command line itself. /S strips just
    // the outer quotes, preserving nested quotes in the approved command.
    #[cfg(windows)]
    if shell_name == "cmd" {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Console::SetConsoleOutputCP;

        // cmd caches its output code page at startup. A later chcp helps
        // descendants, but redirected built-ins can still use the OEM page
        // from the SSH session. Select the same UTF-8 page before spawning.
        // SAFETY: Only a numeric code page is passed. Without a console the
        // call fails harmlessly and the existing child setup still applies.
        unsafe {
            SetConsoleOutputCP(65001);
        }
        cmd.as_std_mut().raw_arg(format!("\"{wrapped}\""));
    } else {
        cmd.arg(&wrapped);
    }
    #[cfg(not(windows))]
    cmd.arg(&wrapped);
    cmd.stdin(Stdio::null())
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
    let (status, timed_out) = match tokio::time::timeout(timeout, work).await {
        Ok(Ok((status, (), ()))) => (Some(status), false),
        Ok(Err(e)) => return Err(ExecError::Io(format!("failed collecting {program}: {e}"))),
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            (None, true)
        }
    };
    let (stdout, t1, l1) = decode_output(stdout_bytes);
    let (stderr, t2, l2) = decode_output(stderr_bytes);

    let mut result = json!({
        "shell": shell_name,
        "cwd": cwd,
        "exit_code": status.and_then(|s| s.code()),
        "timed_out": timed_out,
        "timeout_ms": timeout_ms,
        "duration_ms": started.elapsed().as_millis() as u64,
        "truncated": t1 || t2,
        "encoding_lossy": l1 || l2,
    });
    if timed_out {
        result["ok"] = Value::Bool(false);
        result["error_code"] = json!("TIMEOUT");
        result["message"] =
            json!("The deadline expired. Check the command's effects before another run.");
    }
    #[cfg(unix)]
    if let Some(signal) = status.and_then(|s| std::os::unix::process::ExitStatusExt::signal(&s)) {
        result["ok"] = json!(false);
        result["error_code"] = json!("PROCESS_SIGNALED");
        result["signal"] = json!(signal);
        result["message"] = json!(format!("The command ended on signal {signal}."));
    }
    result["stdout"] = Value::String(stdout);
    result["stderr"] = Value::String(stderr);
    Ok(result)
}

fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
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
    let pathext = if cfg!(windows) {
        Some(std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string()))
    } else {
        None
    };
    for base in bases {
        if is_executable_file(&base) {
            out.push(base.clone());
        }
        // Windows: also try PATHEXT extensions when the name has none.
        if let Some(pathext) = &pathext
            && base.extension().is_none()
        {
            for ext in pathext.split(';').filter(|e| !e.is_empty()) {
                let candidate = base.with_extension(ext.trim_start_matches('.'));
                if is_executable_file(&candidate) {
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

const MASK: &str = "[REDACTED]";

fn valid_name(key: &str) -> bool {
    !key.trim().is_empty()
        && key.len() <= 256
        && !key.contains('=')
        && !key.chars().any(char::is_control)
}

fn diagnostic(key: &str, value: &str) -> bool {
    match key.to_ascii_uppercase().as_str() {
        "OS" => value == "Windows_NT",
        "PROCESSOR_ARCHITECTURE" => matches!(
            value.to_ascii_uppercase().as_str(),
            "AMD64" | "ARM64" | "X86" | "IA64" | "ARM"
        ),
        "NUMBER_OF_PROCESSORS" => {
            (1..=5).contains(&value.len())
                && !value.starts_with('0')
                && value.bytes().all(|b| b.is_ascii_digit())
        }
        _ => false,
    }
}

/// Never serialize an environment dump. Preserve the named lookup's
/// presence indicator and only return validated diagnostic values.
pub fn env(name: Option<&str>) -> Result<Value> {
    match name {
        Some(key) => {
            if !valid_name(key) {
                return Err(ExecError::Invalid(
                    "name must not be empty, contain controls or '=', or exceed 256 bytes".into(),
                ));
            }
            let raw = std::env::var_os(key);
            let allowed = raw
                .as_deref()
                .and_then(|s| s.to_str())
                .filter(|v| diagnostic(key, v));
            Ok(json!({
                "name": key,
                "present": raw.is_some(),
                "redacted": raw.is_some() && allowed.is_none(),
                "value": raw.as_ref().map(|_| allowed.unwrap_or(MASK)),
            }))
        }
        None => {
            let names = std::env::vars_os()
                .filter_map(|(k, _)| k.into_string().ok())
                .filter(|k| valid_name(k))
                .map(|k| (k, MASK))
                .collect::<std::collections::BTreeMap<_, _>>();
            Ok(json!({ "variables": names, "redacted": true }))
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
        assert_eq!(v["encoding_lossy"], json!(false), "{v}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_reports_signal_and_preserves_output() {
        let v = run(
            "printf before; kill -TERM $$",
            None,
            Some(5_000),
            Some("sh"),
        )
        .await
        .unwrap();
        assert_eq!(v["timed_out"], false);
        assert_eq!(v["exit_code"], Value::Null);
        assert_eq!(v["stdout"], "before");
        assert_eq!(v["ok"], false);
        assert_eq!(v["signal"], 15);
        assert_eq!(v["error_code"], "PROCESS_SIGNALED");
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
        assert_eq!(v["error_code"], "TIMEOUT");
        assert_eq!(v["ok"], false);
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
        ] {
            let expected = String::from_utf8(bytes.clone()).unwrap();
            assert_eq!(decode_output(bytes), (expected, false, false));
        }
        let invalid = b"bad\xff\xe2\x82".to_vec();
        let expected = String::from_utf8_lossy(&invalid).into_owned();
        assert_eq!(decode_output(invalid), (expected, false, true));
        let text = "한".repeat(MAX_OUTPUT_CHARS);
        assert_eq!(
            decode_output(text.as_bytes().to_vec()),
            (text.clone(), false, false)
        );
        let mut over = text.as_bytes().to_vec();
        over.push(0xff);
        assert_eq!(decode_output(over), (text, true, true));
        let bytes = b"text".to_vec();
        let input = bytes.as_ptr();
        let (out, _, lossy) = decode_output(bytes);
        assert!(!lossy);
        assert_eq!(out.as_ptr(), input);
    }

    #[test]
    fn windows_shells_prefix_utf8_encoding_and_keep_the_caller_command() {
        let command = "Write-Output '한국어시험0528'";
        for shell in ["powershell", "pwsh"] {
            let wrapped = wrap_shell_command(shell, command);
            assert!(
                wrapped.starts_with(POWERSHELL_UTF8_PREFIX),
                "{shell}: {wrapped}"
            );
            assert!(wrapped.contains("[Console]::OutputEncoding"), "{wrapped}");
            assert!(wrapped.contains("[Console]::InputEncoding"), "{wrapped}");
            assert!(wrapped.contains("$OutputEncoding"), "{wrapped}");
            assert!(wrapped.contains("UTF8Encoding $false"), "{wrapped}");
            assert!(wrapped.contains("\n"), "{wrapped}");
            assert!(wrapped.ends_with(command), "{wrapped}");
            let (setup, user) = wrapped.split_once('\n').unwrap();
            assert!(setup.ends_with(';'), "{setup}");
            assert_eq!(user, command);
        }
        let cmd = wrap_shell_command("cmd", "echo 한국어시험0528");
        assert!(cmd.starts_with("chcp 65001>nul & "), "{cmd}");
        assert!(cmd.ends_with("echo 한국어시험0528"), "{cmd}");
        assert_eq!(
            wrap_shell_command("bash", "printf '%s' '한국어시험0528'"),
            "printf '%s' '한국어시험0528'"
        );
        assert_eq!(wrap_shell_command("sh", "echo ok"), "echo ok");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn missing_powershell_command_error_omits_encoding_setup() {
        let v = run(
            "joons-exec-missing-command-xyz",
            None,
            Some(30_000),
            Some("powershell"),
        )
        .await
        .unwrap();
        assert_eq!(v["exit_code"], json!(1), "{v}");
        let stderr = v["stderr"].as_str().unwrap();
        assert!(stderr.contains("joons-exec-missing-command-xyz"), "{v}");
        assert!(!stderr.contains("UTF8Encoding"), "{v}");
        assert!(!stderr.contains("OutputEncoding"), "{v}");
        assert!(
            stderr.contains("char:1") || stderr.contains("문자:1"),
            "{v}"
        );
    }

    #[tokio::test]
    async fn run_preserves_korean_utf8_and_reports_clean_encoding() {
        let (shell, command) = if cfg!(windows) {
            ("powershell", "Write-Output '한국어시험0528'")
        } else {
            ("bash", "printf '%s\\n' '한국어시험0528'")
        };
        let v = run(command, None, Some(30_000), Some(shell)).await.unwrap();
        assert_eq!(v["exit_code"], json!(0), "{v}");
        assert!(
            v["stdout"].as_str().unwrap().contains("한국어시험0528"),
            "{v}"
        );
        assert_eq!(v["encoding_lossy"], json!(false), "{v}");
        assert_eq!(v["truncated"], json!(false), "{v}");
    }

    #[tokio::test]
    async fn run_marks_invalid_utf8_bytes_as_encoding_lossy() {
        let (shell, command) = if cfg!(windows) {
            (
                "powershell",
                "$stdout = [Console]::OpenStandardOutput(); $stdout.Write([byte[]](0x6f,0x6b,0xff,0x62,0x61,0x64), 0, 6)",
            )
        } else {
            ("bash", "printf 'ok\\xffbad'")
        };
        let v = run(command, None, Some(30_000), Some(shell)).await.unwrap();
        assert_eq!(v["encoding_lossy"], json!(true), "{v}");
        let stdout = v["stdout"].as_str().unwrap();
        assert!(stdout.contains('\u{FFFD}'), "{v}");
        assert!(stdout.contains("ok") && stdout.contains("bad"), "{v}");
    }

    #[test]
    fn decode_output_handles_exact_limit_invalid_bytes_and_eof_tails() {
        let exact = "🌐".repeat(MAX_OUTPUT_CHARS);
        assert_eq!(
            decode_output(exact.as_bytes().to_vec()),
            (exact.clone(), false, false)
        );

        let mut emojis = "🌐".repeat(MAX_OUTPUT_CHARS + 10).into_bytes();
        emojis.truncate(DRAIN_CAP_BYTES);
        assert_eq!(decode_output(emojis), (exact, true, false));

        let invalid = b"ok\xffbad".to_vec();
        assert_eq!(
            decode_output(invalid.clone()),
            (String::from_utf8_lossy(&invalid).into_owned(), false, true)
        );

        let eof_tail = b"ok\xe2\x82".to_vec();
        assert_eq!(
            decode_output(eof_tail.clone()),
            (String::from_utf8_lossy(&eof_tail).into_owned(), false, true)
        );
    }

    #[test]
    fn which_requires_executable_regular_files_on_unix() {
        let dir = std::env::temp_dir().join(format!("joons-exec-which-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let plain = dir.join("not-executable");
        std::fs::write(&plain, "plain").unwrap();
        let missing = dir.join("missing");
        let _ = std::fs::remove_file(&missing);

        let absent = which(missing.to_str().unwrap()).unwrap();
        assert_eq!(absent["found"], json!(false), "{absent}");
        assert!(absent["path"].is_null(), "{absent}");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o644)).unwrap();
            let v = which(plain.to_str().unwrap()).unwrap();
            assert_eq!(v["found"], json!(false), "{v}");
            assert_eq!(v["matches"], json!([]), "{v}");
            assert!(v["path"].is_null(), "{v}");

            let executable = dir.join("executable");
            std::fs::write(&executable, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
            let path = executable.to_string_lossy().into_owned();
            let v = which(&path).unwrap();
            assert_eq!(v["found"], json!(true), "{v}");
            assert_eq!(v["path"], json!(path), "{v}");
            assert_eq!(v["matches"], json!([path]), "{v}");
        }

        #[cfg(windows)]
        {
            let v = which(plain.to_str().unwrap()).unwrap();
            assert_eq!(v["found"], json!(true), "{v}");
        }

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn which_finds_shell_and_misses_unknown() {
        let shell = default_shell();
        let v = which(shell).unwrap();
        assert_eq!(v["found"], json!(true), "{v}");
        let v = which("joons-exec-no-such-program-xyz").unwrap();
        assert_eq!(v["found"], json!(false), "{v}");
    }

    #[test]
    fn which_rejects_blank_names() {
        for name in ["", " ", "   ", "\t\n"] {
            let error = which(name).unwrap_err();
            assert!(
                matches!(&error, ExecError::Invalid(message) if message == "name must not be empty"),
                "{name}: {error}"
            );
        }
    }

    #[test]
    fn env_named_lookup() {
        assert!(diagnostic("OS", "Windows_NT"));
        assert!(!diagnostic("OS", "other"));
        assert!(diagnostic("NUMBER_OF_PROCESSORS", "32"));
        assert!(!diagnostic("NUMBER_OF_PROCESSORS", "0"));
        assert!(!diagnostic("NUMBER_OF_PROCESSORS", "1e9"));
        assert!(!diagnostic("OTHER", "AMD64"));
        assert!(env(Some("NUL\0field")).is_err());
        assert!(env(Some("FAKE=VALUE")).is_err());
        // PATH is set in every test environment we support.
        let v = env(Some("PATH")).unwrap();
        assert_eq!(v["present"], true);
        assert_eq!(v["redacted"], true);
        assert!(v["value"] == MASK);
        let v = env(Some("JOONS_EXEC_NO_SUCH_VAR_XYZ")).unwrap();
        assert_eq!(v["present"], json!(false), "{v}");
    }
}
