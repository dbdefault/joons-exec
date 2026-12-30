# JOONS Exec: maintenance manual

This manual describes the repository source identified by [module.json](module.json)
as revision 261230. It is portable with the GitHub repository but is not
evidence of a deployed version or installed prerequisites. Check the selected
commit, live schema, target machine and authorization before acting. The
module executes locally; any `target_pc` routing is an external gateway
function and is not an input to this server.

## Safe start

1. Read [AGENTS.md](AGENTS.md), [STANDARD.md](STANDARD.md),
   [module.json](module.json), and [exec.contract.json](exec.contract.json).
   Determine which process and machine would execute requests. The module
   itself does not enforce the gateway approval boundary.
2. Confirm the intended binary, the necessary shell, and the server process's
   PATH. Do not assume an executable or toolchain is installed.
3. An MCP client starts `joons-exec serve` over stdio; protocol stdout must
   remain clear and tracing goes to stderr. Direct CLI commands are `run`,
   `which`, `env`, and `serve`. CLI wrapper success prints JSON and exits
   successfully even if the command's `exit_code` is nonzero; inspect it.
4. For an isolated contract probe, set `JOONS_CONTRACT_PROBE=1` on the server
   process and call `exec.which` with `{"name":"fixture"}`. Its structured result is
   `{"ok":true,"probe":true,"tool":"exec.which","note":"isolated contract probe; no command executed"}`.
   No PATH lookup occurs. This is not a live integration test. Probe mode
   does not intercept `exec.run` or `exec.env`; never call them without approval.
5. For a live synthetic lookup, call `exec.which` with
   `{"name":"joons-exec-no-such-program-xyz"}`; normally expect `found:false`,
   `path:null`, and `matches:[]`, unless that synthetic name actually exists.
   Returned paths for real names can disclose private information.

## Source and symbol map

| Source | Purpose |
| --- | --- |
| [src/main.rs](src/main.rs) | `Cli`, `Command`, `main`, CLI argument parsing and exit handling |
| [src/mcp.rs](src/mcp.rs) | `TOOLS`, `schema`, `annotations`, `probe_response`, `call_tool`, error mapping, stdio |
| [src/tools.rs](src/tools.rs) | `default_shell`, `shell_invocation`, `run`, `executable_candidates`, `which`, `env`, constants and inline tests |
| [src/lib.rs](src/lib.rs), [build.rs](build.rs) | Module and revision wiring |
| [Cargo.toml](Cargo.toml), [Cargo.lock](Cargo.lock) | Dependencies and locked resolution |
| [module.json](module.json), [exec.contract.json](exec.contract.json) | Module metadata and probe contracts |

Links are relative to the repository so they work at the GitHub revision
being viewed. When source, metadata and deployed behavior disagree, preserve
the distinction and investigate instead of guessing.

## Installation prerequisites and platform behavior

Targets declared in the manifest are Windows and Linux x86_64. Building needs
Cargo and a Rust toolchain supporting edition 2024 and the lockfile
dependencies (`rmcp` is pinned to 3.16.0); rustfmt and clippy are also needed
for their checks. The separate `joons-developer` checker must be available for
the README contract command. No current installation is implied.

Default shell is `powershell` on Windows and `bash` elsewhere in this source.
Explicit choices and leading arguments are `powershell` or `pwsh` with
`-NoProfile -NonInteractive -Command`, `cmd /D /S /C`, and `bash -c` or `sh -c`.
PowerShell and pwsh receive a UTF-8 (no BOM) console-encoding prefix before
the caller command; cmd is prefixed with `chcp 65001`. The caller command
remains one final argument after that prefix. There is no missing-shell
fallback. The available shells and quoting rules depend on the target.
Windows lookup also tries `PATHEXT`, defaulting to `.COM;.EXE;.BAT;.CMD`;
Linux lookup does not check execute permissions.

## MCP contract

Arguments are objects and schemas declare `additionalProperties: false`.
Read-only `exec.which` requires a string `name` for probes and live calls. Unknown keys and malformed optional strings are rejected. `exec.run` and `exec.env` are
metadata-only in the contract and annotated destructive/non-read-only for
gateway approval; `exec.which` is annotated read-only/idempotent. All are
annotated `openWorldHint:false`, which is not a network restriction.

### `exec.run`

Arguments:

| Field | Type | Rules |
| --- | --- | --- |
| `command` | string, required | Must not be whitespace-only; passed unchanged as one shell argument. It can perform arbitrary actions. |
| `cwd` | string, optional | Must be an existing directory; omitted means inherit server working directory. |
| `timeout_ms` | integer, optional | 1–600000 inclusive, default 60000; non-integer or negative rejected by dispatch. |
| `shell` | string, optional | Exactly `powershell`, `pwsh`, `cmd`, `bash`, or `sh`; default platform shell. |

Only after explicit approval, a harmless synthetic example on Linux is
`{"command":"printf joons-exec-ok","shell":"sh","timeout_ms":30000}`.
On Windows use `{"command":"Write-Output joons-exec-ok","shell":"powershell","timeout_ms":30000}`.
These are example inputs, not executed evidence.

Structured result fields: `shell` (selected name), `cwd` (supplied string or
null, not the resolved inherited directory), `exit_code` (integer or null),
`stdout`, `stderr`, `timed_out` (boolean), `timeout_ms`, `duration_ms`,
`truncated` (either stream exceeded cap), and `encoding_lossy` (true when
stdout or stderr was not valid UTF-8). The command text is not included
as a separate field, but the command or shell can itself print it. A nonzero
child exit remains a normal structured result.

Stdin is closed. Each reader keeps up to 800,001 bytes and drains excess bytes without retaining them. Output is decoded as UTF-8 with replacement, limited to 200,000 characters per stream, and `encoding_lossy` reports whether replacement occurred.
On timeout the immediate child is killed and waited for; the result has
`timed_out:true`, `exit_code:null`, `ok:false` and `error_code:TIMEOUT`. MCP sets `isError:true` and retains the structured output. The code does not guarantee descendant
termination. The deadline also covers output collection, so the returned text can be incomplete on timeout even if truncated is false. Partial
effects may persist. Do not assume a timed-out action did not happen or retry
without checking.

### `exec.which`

`name` is a runtime-required nonblank string. Example:
`{"name":"joons-exec-no-such-program-xyz"}`. Result: `name`, `found` boolean,
`path` (first matching path or null), and `matches` (all matching paths in
PATH order). With `/` or `\\` in the name it examines that path instead of
searching PATH. It checks whether candidates are files, not whether they are
actually executable; duplicates can appear. Windows also considers PATHEXT
when no extension is supplied. A found file is not proof the program can run.

### `exec.env`

Omit `name` for a sorted map of valid Unicode variable names. Bulk values
are always `[REDACTED]`. A named lookup reports `name`, `present`, `value`
and `redacted`. A missing name returns null with both flags false. A present
value is masked, including non-Unicode data, unless it is a validated
`OS`, `PROCESSOR_ARCHITECTURE` or `NUMBER_OF_PROCESSORS` diagnostic.
Names must contain non-whitespace, fit in 256 UTF-8 bytes and contain
neither control characters nor `=`. The CLI follows this policy too.
Restrict shell access separately. Approval is required for MCP lookups.
Run `python3 tests/environment.py` after the release build to exercise
the CLI and MCP in an isolated process with synthetic variables.
For an approved synthetic named example use
`{"name":"JOONS_EXEC_NO_SUCH_VAR_XYZ"}` and expect absent only if the variable
is actually unset. Never dump, log, transmit, or commit environment values.

## Security and operation

`exec.run` is arbitrary code execution under the server account and inherited
environment, with its filesystem, network and process permissions. It is not
a sandbox, remote execution service or approval engine. Direct CLI and
direct MCP calls bypass the gateway's approval gate. Gate both run and env
externally, restrict the service identity and connection, and use only
authorized targets. A harmless-looking shell command can expand variables or
invoke programs; review exact command and shell quoting before approval.
Avoid secrets in commands, output, evidence and logs. `RUST_LOG` affects
stderr tracing, whose default level is warn.

## Errors and repair

1. Capture a redacted error, target, revision, input types and chosen shell.
   Invalid inputs map to MCP invalid-params; missing shell and I/O errors map
   to internal errors. `unknown tool` is invalid-params.
2. `missing string argument 'command'` or `'name'`: supply the live required
   string. Wrong-type string arguments return `INVALID_ARGUMENTS` with
   `field` and `received`; missing arguments carry `field` and `missing:true`.
   A blank command/name is rejected. The probe succeeds without the live
   argument and therefore does not prove live validation.
3. `timeout_ms must be a non-negative integer`: pass an integer; zero and
   values above 600000 are then rejected by the run implementation. Select
   a timeout for the approved work, not a blind retry policy.
4. `cwd is not an existing directory`: confirm the directory exists and is
   accessible to the server on the actual target. A caller's local path may
   not exist on that target.
5. `shell '…' is not installed or not on PATH`: inspect the server's PATH
   without disclosing it unnecessarily; choose an approved installed shell
   or repair its installation. No implicit fallback exists.
6. For nonzero exits, inspect sanitized stdout/stderr and shell-specific exit
   semantics. Wrapper success is not command success. For timeout, inspect
   the actual immediate child, descendants and external effects before any
   retry. A larger timeout alone does not establish a cause.
7. Reproduce with a synthetic command after approval; compare the invocation
   and environment with a working path. Add a failing focused test, fix the
   root cause and re-run. After three failed fixes, reassess design per AGENTS.

## GitHub-only repair handoff

1. In the GitHub repository, select the affected commit or branch and search
   for the failing tool in [src/mcp.rs](src/mcp.rs) (`TOOLS` and `call_tool`);
   follow it to `run`, `which`, `env`, shell selection or inline tests in
   [src/tools.rs](src/tools.rs). For CLI-only failures inspect
   [src/main.rs](src/main.rs); compare [module.json](module.json) and
   [exec.contract.json](exec.contract.json) for contract mismatches.
2. With authorization, edit on an isolated branch or fork and propose the
   smallest correction in a pull request. Include `[skip ci]` in commit
   messages; do not add GitHub Actions. Inspect the complete diff for shell
   behavior, wire compatibility, approval and secret boundaries, unintended
   changes and missing tests before requesting review.
3. Inspect checks actually reported by GitHub, their logs and associated
   commit; an absent check is not a pass. Note the missing
   `tests/contracts.py` described below. GitHub-only source review cannot
   verify native shell execution or a deployed process.
4. Hand the PR commit, synthetic reproduction and expected result to an
   authorized native operator for the platform-specific checks below and an
   approved MCP call. Hand deployment or activation separately to its owner;
   a merge or green check does not activate the binary. Do not merge, publish
   or activate without the required authority.
5. If the merged change is faulty, propose a GitHub revert of the specific
   offending commit or PR after reviewing its inverse diff and dependencies;
   obtain authorization before merging. A source revert neither restores the
   deployed binary nor undoes executed commands or exposed secrets. The
   deployment owner must separately perform authorized recovery.

## Tests, upgrades and rollback

The following are instructions for future authorized work, not claims of
execution. In an isolated branch/worktree, on the required targets:

```text
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
cargo build --release --locked
joons-developer check --server target/release/joons-exec --contract exec.contract.json --module module.json
```

Append `.exe` to the server path on Windows. Review and install the separate
checker through approved procedures. Probe validation checks read-only
synthetic output and metadata for the other tools, not real execution or
environment handling. Inline tests in `src/tools.rs` execute platform shells,
including a timeout, check nonzero exits and invalid inputs, and inspect PATH
and a named environment variable. These are real process operations: run only
with appropriate authorization in a suitable isolated environment.
`AGENTS.md` also requires `python3 tests/contracts.py`, but that file is absent
from this checkout. Report the gap and request the test or maintainer
direction; do not silently claim that a substitute passed.

Review source, metadata, lockfile and contract together before upgrading.
Treat incompatible wire changes under a new schema version as AGENTS directs;
record target, revision, timings, checks, actual MCP verification and untested
scope. Only maintainers publish releases; include `[skip ci]` in commits and
do not add GitHub Actions workflows. Never commit credentials, private host
inventories or local artifacts.

Before an authorized deployment, identify and preserve the previously
verified binary, configuration and revision using the deployment owner's
approved process. Verify the new deployment separately from its build. For an
authorized rollback, restore that matching binary and configuration using the
same approved process and repeat safe health/contract checks. Reverting the
binary does not undo commands, external changes or exposed secrets; assess
those separately and use an approved recovery procedure. Do not reset or
overwrite unrelated working-tree changes.
