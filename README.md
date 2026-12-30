# JOONS Exec 261230

## Maintainer quick start

Read the [standalone maintenance manual](MAINTENANCE.md) for exact MCP
fields, output, shell behavior, safe probes, troubleshooting, tests, upgrades
and rollback; read [AGENTS.md](AGENTS.md) before changes. With an authorized
build, `joons-exec which joons-exec-no-such-program-xyz` is a synthetic
read-only lookup. Never use `env` to diagnose by dumping secrets. Approval
for command execution and environment reads belongs to the gateway, not
this standalone executable.

JOONS 3.0 command execution module. The local shell does the
work; this Rust module only starts it with explicit arguments and
reports the exit code and bounded stdout and stderr. No command
rewriting, filtering, ranking or judging of results.

This module always executes on the machine it runs on. Remote
routing (`target_pc`) is injected by the JOONS 3.0 gateway, not
handled here. It replaces the JOONS 2.0 `exec.run` / `aside.repl`
path once the gateway routes to it.

## Tools

| Tool | Shell / program | Notes |
| --- | --- | --- |
| `exec.run` | powershell / pwsh / cmd / bash / sh | Approval required. Default shell: powershell on Windows, bash on Linux |
| `exec.which` | PATH lookup (PATHEXT on Windows) | Read-only. Every match, in PATH order |
| `exec.env` | module process environment | Approval required. Values are masked by default |

`exec.run` arguments: `command` (required, passed to the shell
unchanged as one argument), `cwd` (must be an existing
directory), `timeout_ms` (default 60000, max 600000; on timeout
the child is killed and partial output returns with
`timed_out: true` and `exit_code: null`), `shell` (one of
`powershell`, `pwsh`, `cmd`, `bash`, `sh`). A missing shell is an
explicit error naming it, never a silent substitute. PowerShell
and pwsh run with UTF-8 console encoding (no BOM). On Windows the
worker selects UTF-8 on the attached console before starting cmd
so the first redirected built-in also uses UTF-8. The child runs
`chcp 65001` for descendants. The caller's command text is passed as one
shell argument after that encoding setup. Stdin is closed;
stdout/stderr are capped at 200000 characters each with a
`truncated` flag. Output is decoded as UTF-8; `encoding_lossy` is
true when either stream contained invalid UTF-8 and replacement
characters were inserted. The result carries `shell`, `cwd`,
`exit_code`, `stdout`, `stderr`, `timed_out`, `timeout_ms`,
`duration_ms`, `truncated` and `encoding_lossy`. The deadline
includes output collection. On timeout, output can be partial even
when `truncated` is false. The command itself is omitted from the result.

If a Unix signal terminates a command, MCP reports `PROCESS_SIGNALED`
with the signal number, a null exit code and partial output. A normal
nonzero exit still carries its original exit code.

On timeout MCP returns an error result with `ok: false` and
`error_code: TIMEOUT`. Inspect any partial output and effects before retrying.

`exec.env` with no arguments lists variable names with masked values.
A named lookup returns `present`, `value` and `redacted`. Absent values
are null. Only explicitly requested, validated `OS`, `PROCESSOR_ARCHITECTURE`
and `NUMBER_OF_PROCESSORS` diagnostics are available in clear text.
The same rules apply to the CLI. Restrict shell access separately.

## Run

```text
joons-exec serve                       # MCP over stdio
joons-exec run "echo hello"
joons-exec run "git status" --cwd C:\AI_work --timeout-ms 30000 --shell powershell
joons-exec which git
joons-exec env EXAMPLE_NOT_DEFINED_12
```

## Develop

Rust edition 2024, MIT, English documentation. See
[STANDARD.md](STANDARD.md) and [AGENTS.md](AGENTS.md).

```text
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
cargo build --release --locked
```

## Mixed tool contracts

State-changing tools (`exec.run`, `exec.env`) are declared
`metadata_only` in `module.json` with their exact `input_schema`;
live annotations set readOnlyHint false and destructiveHint true,
and probes never invoke them. The read-only tool answers
`JOONS_CONTRACT_PROBE=1` with an isolated probe response and
executes nothing. Run `joons-developer check --server
target/release/joons-exec --contract exec.contract.json --module
module.json` (append `.exe` on Windows).
