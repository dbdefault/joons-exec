use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::tools::{ExecError, POWERSHELL_UTF8_PREFIX, Result, default_shell, shell_invocation};

pub const DEFAULT_TAIL_BYTES: usize = 8192;
pub const MAX_TAIL_BYTES: usize = 65536;
pub const MAX_LIST_JOBS: usize = 30;

#[cfg(any(windows, test))]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
#[cfg(any(windows, test))]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static JOB_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JobMeta {
    job_id: String,
    pid: u32,
    shell: String,
    cwd: Option<String>,
    command: String,
    started_at: String,
    log_dir: String,
}

fn jobs_root() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(dir) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            return PathBuf::from(dir).join("joons-exec-jobs");
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(dir) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(dir).join(".joons-exec-jobs");
        }
    }
    std::env::temp_dir().join("joons-exec-jobs")
}

fn validate_job_id(job_id: &str) -> Result<()> {
    if job_id.is_empty()
        || job_id.len() > 128
        || !job_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(ExecError::Invalid(format!(
            "invalid job_id '{job_id}': must be 1..=128 ASCII alphanumeric, dash or underscore characters"
        )));
    }
    Ok(())
}

fn format_iso_utc(secs: u64, millis: u32) -> String {
    let days = (secs / 86_400) as i64;
    let day_secs = secs % 86_400;
    let hour = day_secs / 3_600;
    let min = (day_secs % 3_600) / 60;
    let sec = day_secs % 60;

    // Howard Hinnant civil-from-days algorithm (UTC).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2);

    format!("{y:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}.{millis:03}Z")
}

fn system_time_iso_utc(time: SystemTime) -> String {
    let dur = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    format_iso_utc(dur.as_secs(), dur.subsec_millis())
}

fn now_iso_utc() -> String {
    system_time_iso_utc(SystemTime::now())
}

fn generate_job_id() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let seq = JOB_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("job-{millis}-{}-{seq}", std::process::id())
}

#[cfg(unix)]
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn build_command(
    shell_name: &str,
    command: &str,
    job_dir: &Path,
    exit_code_path: &Path,
    finished_at_path: &Path,
) -> Result<Command> {
    let (program, lead_args) = shell_invocation(shell_name)?;
    let mut cmd = Command::new(program);
    match shell_name {
        "powershell" | "pwsh" => {
            let script_path = job_dir.join("run.ps1");
            // Windows PowerShell 5.1 reads BOM-less scripts using the system code page.
            let user_script = format!("\u{feff}{POWERSHELL_UTF8_PREFIX}{command}\n");
            fs::write(&script_path, user_script)
                .map_err(|e| ExecError::Io(format!("failed to write job script: {e}")))?;
            let run_path = ps_quote(&script_path.to_string_lossy());
            let ec_path = ps_quote(&exit_code_path.to_string_lossy());
            let fin_path = ps_quote(&finished_at_path.to_string_lossy());
            // Run the user command via a child -File invocation so `exit N` and
            // terminating errors always yield an exact $LASTEXITCODE before writing status.
            let wrapper = format!(
                "{POWERSHELL_UTF8_PREFIX}$__joons_code = 0\ntry {{\n  & {program} -NoProfile -NonInteractive -ExecutionPolicy Bypass -File {run_path}\n  if ($null -ne $LASTEXITCODE) {{ $__joons_code = [int]$LASTEXITCODE }}\n  elseif (-not $?) {{ $__joons_code = 1 }}\n}} catch {{\n  [Console]::Error.WriteLine($_.ToString())\n  $__joons_code = if ($LASTEXITCODE) {{ [int]$LASTEXITCODE }} else {{ 1 }}\n}} finally {{\n  [System.IO.File]::WriteAllText({ec_path}, [string]$__joons_code)\n  [System.IO.File]::WriteAllText({fin_path}, [DateTime]::UtcNow.ToString('yyyy-MM-ddTHH:mm:ss.fffZ'))\n}}\nexit $__joons_code\n"
            );
            let wrapper_path = job_dir.join("wrapper.ps1");
            fs::write(&wrapper_path, format!("\u{feff}{wrapper}"))
                .map_err(|e| ExecError::Io(format!("failed to write job wrapper: {e}")))?;
            cmd.args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(wrapper_path);
        }
        "cmd" => {
            let script_path = job_dir.join("run.cmd");
            let ec_str = exit_code_path.to_string_lossy();
            let script = format!(
                "@echo off\r\nchcp 65001>nul\r\n{command}\r\nset \"__jc=%ERRORLEVEL%\"\r\n> \"{ec_str}\" echo %__jc%\r\nexit /b %__jc%\r\n"
            );
            fs::write(&script_path, script)
                .map_err(|e| ExecError::Io(format!("failed to write job script: {e}")))?;
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.args(["/D", "/S", "/C"])
                    .raw_arg(format!("\"\"{}\"\"", script_path.to_string_lossy()));
            }
            #[cfg(not(windows))]
            {
                cmd.args(lead_args).arg(script_path);
            }
        }
        "bash" | "sh" => {
            #[cfg(unix)]
            let (ec_q, fin_q) = (
                sh_quote(&exit_code_path.to_string_lossy()),
                sh_quote(&finished_at_path.to_string_lossy()),
            );
            #[cfg(not(unix))]
            let (ec_q, fin_q) = (
                format!("'{}'", exit_code_path.to_string_lossy().replace('\'', "'\\''")),
                format!("'{}'", finished_at_path.to_string_lossy().replace('\'', "'\\''")),
            );
            let script = format!(
                "(\n{command}\n)\n__joons_ec=$?\nprintf '%s\\n' \"$__joons_ec\" > {ec_q}\ndate -u '+%Y-%m-%dT%H:%M:%S.000Z' > {fin_q}\nexit \"$__joons_ec\"\n"
            );
            cmd.args(lead_args).arg(script);
        }
        _ => unreachable!("shell_invocation validates shell names"),
    }
    Ok(cmd)
}

#[cfg(any(windows, test))]
fn spawn_windows<T>(mut spawn: impl FnMut(u32) -> std::io::Result<T>) -> std::io::Result<T> {
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    const ERROR_ACCESS_DENIED: i32 = 5;
    let flags = CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW;
    match spawn(flags | CREATE_BREAKAWAY_FROM_JOB) {
        Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED) => spawn(flags),
        result => result,
    }
}

fn spawn_detached(cmd: &mut Command) -> std::io::Result<std::process::Child> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        spawn_windows(|flags| cmd.creation_flags(flags).spawn())
    }
    #[cfg(not(windows))]
    cmd.spawn()
}

pub fn start(command: &str, cwd: Option<&str>, shell: Option<&str>) -> Result<Value> {
    if command.trim().is_empty() {
        return Err(ExecError::Invalid("command must not be empty".to_string()));
    }
    let shell_name: &str = match shell {
        Some(s) => s,
        None => default_shell(),
    };
    let (program, _) = shell_invocation(shell_name)?;
    if let Some(dir) = cwd
        && !Path::new(dir).is_dir()
    {
        return Err(ExecError::Invalid(format!(
            "cwd is not an existing directory: {dir}"
        )));
    }

    let root = jobs_root();
    let job_id = generate_job_id();
    let job_dir = root.join(&job_id);
    fs::create_dir_all(&job_dir)
        .map_err(|e| ExecError::Io(format!("failed to create job dir: {e}")))?;

    let stdout_path = job_dir.join("stdout.log");
    let stderr_path = job_dir.join("stderr.log");
    let exit_code_path = job_dir.join("exit_code");
    let finished_at_path = job_dir.join("finished_at");

    let stdout_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&stdout_path)
        .map_err(|e| ExecError::Io(format!("failed to create stdout.log: {e}")))?;
    let stderr_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&stderr_path)
        .map_err(|e| ExecError::Io(format!("failed to create stderr.log: {e}")))?;

    let mut cmd = build_command(shell_name, command, &job_dir, &exit_code_path, &finished_at_path)?;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }

    let started_at = now_iso_utc();
    let child = spawn_detached(&mut cmd).map_err(|e| {
        let _ = fs::remove_dir_all(&job_dir);
        if e.kind() == std::io::ErrorKind::NotFound {
            ExecError::MissingShell(shell_name.to_string())
        } else {
            ExecError::Io(format!("failed to start {program}: {e}"))
        }
    })?;
    let pid = child.id();
    let log_dir = job_dir.to_string_lossy().into_owned();
    let meta = JobMeta {
        job_id: job_id.clone(),
        pid,
        shell: shell_name.to_string(),
        cwd: cwd.map(str::to_string),
        command: command.to_string(),
        started_at: started_at.clone(),
        log_dir: log_dir.clone(),
    };
    let meta_json = serde_json::to_vec_pretty(&meta)
        .map_err(|e| ExecError::Io(format!("failed to serialize meta.json: {e}")))?;
    fs::write(job_dir.join("meta.json"), meta_json)
        .map_err(|e| ExecError::Io(format!("failed to write meta.json: {e}")))?;
    // Intentionally drop child handle without waiting or killing so it outlives joons-exec.
    drop(child);

    Ok(json!({
        "ok": true,
        "job_id": job_id,
        "pid": pid,
        "shell": shell_name,
        "cwd": cwd,
        "log_dir": log_dir,
        "started_at": started_at,
    }))
}

fn load_meta(job_id: &str) -> Result<(PathBuf, JobMeta)> {
    validate_job_id(job_id)?;
    let job_dir = jobs_root().join(job_id);
    let meta_path = job_dir.join("meta.json");
    let data = fs::read_to_string(&meta_path)
        .map_err(|_| ExecError::NotFound(format!("unknown job_id '{job_id}'")))?;
    let meta: JobMeta = serde_json::from_str(&data)
        .map_err(|e| ExecError::Io(format!("invalid meta.json for '{job_id}': {e}")))?;
    Ok((job_dir, meta))
}

fn read_exit_code(job_dir: &Path) -> Option<i32> {
    fs::read_to_string(job_dir.join("exit_code"))
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok())
}

fn read_finished_at(job_dir: &Path, has_exit_code: bool) -> Option<String> {
    if let Ok(text) = fs::read_to_string(job_dir.join("finished_at")) {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if has_exit_code
        && let Ok(meta) = fs::metadata(job_dir.join("exit_code"))
        && let Ok(mtime) = meta.modified()
    {
        return Some(system_time_iso_utc(mtime));
    }
    None
}

fn read_tail(path: &Path, tail_bytes: usize) -> String {
    if tail_bytes == 0 {
        return String::new();
    }
    let Ok(mut file) = File::open(path) else {
        return String::new();
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return String::new();
    };
    let start = len.saturating_sub(tail_bytes as u64);
    if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut buf = Vec::with_capacity((len - start) as usize);
    if file.take(len - start).read_to_end(&mut buf).is_err() {
        return String::new();
    }
    let slice = if start > 0 {
        // Avoid starting in the middle of a multi-byte UTF-8 sequence.
        let mut skip = 0;
        while skip < 3 && skip < buf.len() && (buf[skip] & 0b1100_0000) == 0b1000_0000 {
            skip += 1;
        }
        &buf[skip..]
    } else {
        &buf[..]
    };
    String::from_utf8_lossy(slice).into_owned()
}

#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

#[cfg(unix)]
fn is_pid_running(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        let stat_path = format!("/proc/{pid}/stat");
        if let Ok(stat) = fs::read_to_string(stat_path) {
            if let Some(after_comm) = stat.rsplit_once(") ").map(|(_, rest)| rest) {
                return !after_comm.starts_with('Z');
            }
            return true;
        }
        return false;
    }
    #[cfg(not(target_os = "linux"))]
    {
        // SAFETY: signal 0 only checks process existence without delivering a signal.
        let rc = unsafe { kill(pid as i32, 0) };
        if rc == 0 {
            true
        } else {
            // EPERM (1) means the process exists but belongs to another user.
            std::io::Error::last_os_error().raw_os_error() == Some(1)
        }
    }
}

#[cfg(windows)]
fn is_pid_running(pid: u32) -> bool {
    use std::os::windows::process::CommandExt;
    if pid == 0 {
        return false;
    }
    let filter = format!("PID eq {pid}");
    let Ok(output) = Command::new("tasklist")
        .args(["/FI", &filter, "/FO", "CSV", "/NH"])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let pid_col = format!("\"{pid}\"");
    text.lines()
        .any(|line| line.starts_with('"') && line.contains(&pid_col))
}

fn terminate_pid(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        if pid == 1 || pid > i32::MAX as u32 {
            return false;
        }
        let ipid = pid as i32;
        // SAFETY: signal the dedicated group, falling back to the job leader.
        unsafe { kill(-ipid, 15) == 0 || kill(ipid, 15) == 0 }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
}

fn job_running(job_dir: &Path, pid: u32) -> bool {
    !job_dir.join("stopped").exists()
        && !job_dir.join("finished_at").exists()
        && read_exit_code(job_dir).is_none()
        && is_pid_running(pid)
}

fn job_summary(job_dir: &Path, meta: &JobMeta) -> Value {
    // The wrapper can finish during tasklist. Read final markers after the PID check.
    let alive = job_running(job_dir, meta.pid);
    let stopped = job_dir.join("stopped").is_file();
    let mut exit_code = read_exit_code(job_dir);
    let finished_at = read_finished_at(job_dir, exit_code.is_some());
    if exit_code.is_none() && finished_at.is_some() {
        exit_code = read_exit_code(job_dir);
    }
    let status = if stopped {
        "stopped"
    } else if exit_code.is_some() {
        "exited"
    } else if alive && finished_at.is_none() {
        "running"
    } else {
        "unknown"
    };
    json!({
        "job_id": meta.job_id,
        "pid": meta.pid,
        "running": status == "running",
        "status": status,
        "stopped": stopped,
        "exit_code": exit_code,
        "started_at": meta.started_at,
        "finished_at": finished_at,
        "shell": meta.shell,
        "cwd": meta.cwd,
    })
}

pub fn status(job_id: Option<&str>, tail_bytes: Option<u64>) -> Result<Value> {
    let tail = match tail_bytes {
        None => DEFAULT_TAIL_BYTES,
        Some(n) if n <= MAX_TAIL_BYTES as u64 => n as usize,
        Some(n) => {
            return Err(ExecError::Invalid(format!(
                "tail_bytes must be between 0 and {MAX_TAIL_BYTES}, got {n}"
            )));
        }
    };

    match job_id {
        None => list_jobs_in(&jobs_root()),
        Some(id) => {
            let (job_dir, meta) = load_meta(id)?;
            let mut detail = job_summary(&job_dir, &meta);
            detail["ok"] = json!(true);
            detail["command"] = json!(
                meta.command
                    .chars()
                    .take(DEFAULT_TAIL_BYTES)
                    .collect::<String>()
            );
            detail["stdout_tail"] = json!(read_tail(&job_dir.join("stdout.log"), tail));
            detail["stderr_tail"] = json!(read_tail(&job_dir.join("stderr.log"), tail));
            detail["log_dir"] = json!(meta.log_dir);
            Ok(detail)
        }
    }
}

fn list_jobs_in(root: &Path) -> Result<Value> {
    let read_dir = match fs::read_dir(root) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(json!({
                "ok": true,
                "jobs": [],
            }));
        }
        Err(e) => {
            return Err(ExecError::Io(format!("failed to list jobs dir: {e}")));
        }
    };
    let mut entries = Vec::new();
    let mut skipped_count = 0usize;
    for item in read_dir {
        let entry = match item {
            Ok(e) => e,
            Err(_) => {
                skipped_count += 1;
                continue;
            }
        };
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Ok(data) = fs::read_to_string(path.join("meta.json")) else {
            skipped_count += 1;
            continue;
        };
        let Ok(meta) = serde_json::from_str::<JobMeta>(&data) else {
            skipped_count += 1;
            continue;
        };
        entries.push((path, meta));
    }
    if entries.is_empty() && skipped_count > 0 {
        return Err(ExecError::Io(format!(
            "all {skipped_count} job entries failed to read in {}",
            root.display()
        )));
    }
    entries.sort_by(|(_, a), (_, b)| {
        b.started_at
            .cmp(&a.started_at)
            .then_with(|| b.job_id.cmp(&a.job_id))
    });
    let jobs: Vec<Value> = entries
        .iter()
        .take(MAX_LIST_JOBS)
        .map(|(dir, meta)| job_summary(dir, meta))
        .collect();
    let mut result = json!({
        "ok": true,
        "jobs": jobs,
    });
    if skipped_count > 0 {
        result["partial"] = json!(true);
        result["skipped_count"] = json!(skipped_count);
    }
    Ok(result)
}

pub fn stop(job_id: &str) -> Result<Value> {
    let (job_dir, meta) = load_meta(job_id)?;
    let was_running = job_running(&job_dir, meta.pid);
    let stopped = if was_running {
        let signaled = terminate_pid(meta.pid);
        let mut exited = !is_pid_running(meta.pid);
        for _ in 0..20 {
            if exited {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
            exited = !is_pid_running(meta.pid);
        }
        let stopped = signaled && exited && read_exit_code(&job_dir).is_none();
        if stopped {
            fs::write(job_dir.join("stopped"), "")
                .map_err(|e| ExecError::Io(format!("failed to record stop: {e}")))?;
            if read_finished_at(&job_dir, false).is_none() {
                fs::write(job_dir.join("finished_at"), now_iso_utc())
                    .map_err(|e| ExecError::Io(format!("failed to record finish: {e}")))?;
            }
        }
        stopped
    } else {
        false
    };
    Ok(json!({
        "ok": true,
        "job_id": meta.job_id,
        "pid": meta.pid,
        "stopped": stopped,
        "was_running": was_running,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_breakaway_retries_only_access_denied() {
        for error in [None, Some(5), Some(2)] {
            let mut attempts = Vec::new();
            let result = spawn_windows(|flags| {
                attempts.push(flags);
                if attempts.len() == 1
                    && let Some(code) = error
                {
                    return Err(std::io::Error::from_raw_os_error(code));
                }
                Ok(())
            });
            if error == Some(5) {
                assert_eq!(attempts, [0x0900_0200, 0x0800_0200]);
            } else {
                assert_eq!(attempts, [0x0900_0200]);
            }
            if error == Some(2) {
                assert_eq!(result.unwrap_err().raw_os_error(), Some(2));
            } else {
                result.unwrap();
            }
        }
    }

    #[test]
    fn validate_job_id_rejects_traversal_and_invalid_chars() {
        assert!(validate_job_id("job-123_abc").is_ok());
        for bad in ["", "../etc", "a/b", "a\\b", "job id", "job;rm", "a..b"] {
            assert!(validate_job_id(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn read_tail_respects_limit_and_utf8_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stdout.log");
        let text = "가나다라마바사아자차";
        fs::write(&path, text).unwrap();
        assert_eq!(read_tail(&path, 0), "");
        assert_eq!(read_tail(&path, 1024), text);
        // Cut right inside a 3-byte UTF-8 char; leading continuation bytes are skipped cleanly.
        let tail = read_tail(&path, 5);
        assert!(tail.ends_with("차"), "{tail}");
        assert!(!tail.contains('\u{FFFD}'), "{tail}");
    }

    #[test]
    fn status_unknown_job_returns_not_found() {
        let err = status(Some("nonexistent-job-id-999999"), None).unwrap_err();
        assert!(matches!(err, ExecError::NotFound(_)), "{err:?}");
    }

    #[test]
    fn status_rejects_tail_bytes_above_max() {
        let err = status(None, Some(MAX_TAIL_BYTES as u64 + 1)).unwrap_err();
        assert!(matches!(err, ExecError::Invalid(_)), "{err:?}");
    }

    #[test]
    fn start_status_and_exit_lifecycle() {
        let (shell, cmd) = if cfg!(windows) {
            ("powershell", "Write-Output 'job-ok-stdout'; [Console]::Error.WriteLine('job-ok-stderr'); exit 7")
        } else {
            ("sh", "echo job-ok-stdout; echo job-ok-stderr >&2; exit 7")
        };
        let started = start(cmd, None, Some(shell)).unwrap();
        assert_eq!(started["ok"], true, "{started}");
        let job_id = started["job_id"].as_str().unwrap().to_string();
        let log_dir = PathBuf::from(started["log_dir"].as_str().unwrap());
        assert!(log_dir.join("meta.json").is_file());

        let mut final_status = Value::Null;
        for _ in 0..100 {
            let st = status(Some(&job_id), Some(4096)).unwrap();
            if st["running"] == false && st["exit_code"].is_number() {
                final_status = st;
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }

        let _ = fs::remove_dir_all(&log_dir);
        assert_eq!(final_status["ok"], true, "{final_status}");
        assert_eq!(final_status["exit_code"], 7, "{final_status}");
        assert_eq!(final_status["status"], "exited");
        assert_eq!(final_status["stopped"], false);
        assert_eq!(final_status["command"], cmd);
        assert_eq!(final_status["shell"], shell);
        assert_eq!(final_status.get("cwd"), Some(&Value::Null));
        assert!(final_status["finished_at"].is_string(), "{final_status}");
        assert!(
            final_status["stdout_tail"]
                .as_str()
                .unwrap()
                .contains("job-ok-stdout"),
            "{final_status}"
        );
        assert!(
            final_status["stderr_tail"]
                .as_str()
                .unwrap()
                .contains("job-ok-stderr"),
            "{final_status}"
        );
    }

    #[test]
    fn start_status_stop_lifecycle() {
        let (shell, cmd) = if cfg!(windows) {
            ("powershell", "Write-Output 'started-long'; Start-Sleep -Seconds 60")
        } else {
            ("sh", "echo started-long; sleep 60")
        };
        let started = start(cmd, None, Some(shell)).unwrap();
        assert_eq!(started["ok"], true, "{started}");
        let job_id = started["job_id"].as_str().unwrap().to_string();
        let log_dir = PathBuf::from(started["log_dir"].as_str().unwrap());

        let running = status(Some(&job_id), Some(4096)).unwrap();
        assert_eq!(running["running"], true, "{running}");

        let list = status(None, None).unwrap();
        assert_eq!(list["ok"], true, "{list}");
        assert!(
            list["jobs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|j| j["job_id"] == job_id),
            "{list}"
        );

        let stopped = stop(&job_id).unwrap();
        assert_eq!(stopped["ok"], true, "{stopped}");
        assert_eq!(stopped["was_running"], true, "{stopped}");
        assert_eq!(stopped["stopped"], true, "{stopped}");

        let after = status(Some(&job_id), Some(4096)).unwrap();
        assert_eq!(after["running"], false, "{after}");
        assert_eq!(after["status"], "stopped");
        assert_eq!(after["stopped"], true);
        assert!(after["finished_at"].is_string());

        let second_stop = stop(&job_id).unwrap();
        assert_eq!(second_stop["was_running"], false, "{second_stop}");
        assert_eq!(second_stop["stopped"], false, "{second_stop}");

        let _ = fs::remove_dir_all(&log_dir);
    }

    #[test]
    fn list_jobs_handles_not_found_and_non_dir_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("does-not-exist");
        let empty = list_jobs_in(&missing).unwrap();
        assert_eq!(empty["ok"], true);
        assert_eq!(empty["jobs"], json!([]));

        let file = tmp.path().join("not-a-dir");
        fs::write(&file, "x").unwrap();
        let err = list_jobs_in(&file).unwrap_err();
        assert!(matches!(err, ExecError::Io(_)), "{err:?}");
    }

    #[test]
    fn list_jobs_reports_partial_and_errors_when_all_fail() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        let bad_dir = root.join("job-bad");
        fs::create_dir(&bad_dir).unwrap();
        fs::write(bad_dir.join("meta.json"), "{invalid").unwrap();

        let err = list_jobs_in(root).unwrap_err();
        assert!(matches!(err, ExecError::Io(_)), "{err:?}");

        let ok_dir = root.join("job-ok");
        fs::create_dir(&ok_dir).unwrap();
        let meta = JobMeta {
            job_id: "job-ok".into(),
            pid: 999_999_999,
            shell: "sh".into(),
            cwd: None,
            command: "echo hi".into(),
            started_at: "2027-01-01T00:00:00Z".into(),
            log_dir: ok_dir.to_string_lossy().into_owned(),
        };
        fs::write(ok_dir.join("meta.json"), serde_json::to_string(&meta).unwrap()).unwrap();

        let partial = list_jobs_in(root).unwrap();
        assert_eq!(partial["ok"], true);
        assert_eq!(partial["partial"], true);
        assert_eq!(partial["skipped_count"], 1);
        assert_eq!(partial["jobs"].as_array().unwrap().len(), 1);
        assert_eq!(partial["jobs"][0]["job_id"], "job-ok");
    }
}
