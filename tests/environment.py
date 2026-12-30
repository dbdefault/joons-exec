"""Private fixture environment. Never inspect the invoking user's environment values."""
from pathlib import Path
import json
import os
import subprocess
import tempfile
from contracts import BIN, rpc

HIDDEN = "[REDACTED]"
CANARY = "synthetic-visibility-fixture-9"
MISSING = "EXAMPLE_NOT_DEFINED_12"


def run_cases():
    with tempfile.TemporaryDirectory() as tmp:
        env = dict(PATH=os.defpath, HOME=tmp, EXAMPLE_PASSWORD=CANARY, UnknownSetting=CANARY,
                   OS="Windows_NT", PROCESSOR_ARCHITECTURE="AMD64", NUMBER_OF_PROCESSORS="16")
        if os.name == "nt":
            # Windows native startup may refresh the processor count.
            # Match the machine in the fixture and check exact equality.
            env["NUMBER_OF_PROCESSORS"] = str(os.cpu_count() or 1)
            env["SystemRoot"] = os.environ["SystemRoot"]
            env["PATH"] = str(Path(env["SystemRoot"], "System32"))
            env["ComSpec"] = str(Path(env["PATH"], "cmd.exe"))
        opts = dict(cwd=tmp, env=env, text=True, encoding="utf-8", errors="strict")
        if os.name == "nt":
            # An SSH service starts with its own OEM console. Inheriting the
            # test runner's UTF-8 console would hide failures on the first call.
            opts["creationflags"] = subprocess.CREATE_NO_WINDOW
        for command in [["env"], ["env", "EXAMPLE_PASSWORD"], ["env", "UnknownSetting"]]:
            done = subprocess.run([BIN, *command], **opts, capture_output=True, timeout=8)
            assert done.returncode == 0 and CANARY not in done.stdout + done.stderr, "unsafe CLI"
        with subprocess.Popen([BIN, "serve"], **opts, stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE) as proc:
            rpc(proc, "initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": {"name": "synthetic", "version": "1"}}, 1)
            rpc(proc, "notifications/initialized", {})

            def call(tool, args, number):
                answer = rpc(proc, "tools/call", dict(name=tool, arguments=args), number)
                assert CANARY not in json.dumps(answer), "value appeared in the MCP response"
                return answer

            bulk = call("exec.env", {}, 2)["result"]["structuredContent"]
            assert bulk["redacted"] is True
            assert bulk["variables"]["EXAMPLE_PASSWORD"] == HIDDEN
            assert all(v == HIDDEN for v in bulk["variables"].values())
            for i, (name, value) in enumerate([("EXAMPLE_PASSWORD", HIDDEN), ("UnknownSetting", HIDDEN),
                                               ("OS", "Windows_NT"), ("NUMBER_OF_PROCESSORS", env["NUMBER_OF_PROCESSORS"]),
                                               ("PROCESSOR_ARCHITECTURE", "AMD64"), (MISSING, None)]):
                holder = call("exec.env", dict(name=name), 10+i)["result"]["structuredContent"]
                assert holder["value"] == value
                assert holder["present"] == (value is not None)
                assert holder["redacted"] == (value == HIDDEN)
            for i, name in enumerate([" ", "NUL\0name", "BAD=KEY", "bad\nfield"]):
                assert call("exec.env", dict(name=name), 20+i)["error"]["code"] == -32602
            if os.name == "nt":
                for i, (command, expect) in enumerate([('echo 한글 한🙂', '한글 한🙂'),
                                                        ('echo "hello world"', '"hello world"'),
                                                        ('cmd /c ver', 'Windows'),
                                                        ('echo 한글', '한글'),
                                                        ('echo "a & b"', '"a & b"')]):
                    result = call("exec.run", dict(shell="cmd", command=command), 30+i)
                    data = result["result"]["structuredContent"]
                    assert data["exit_code"] == 0
                    if command.startswith("echo "):
                        assert data["stdout"].strip() == expect
                    else:
                        assert expect in data["stdout"]
                    assert data["encoding_lossy"] is False
                err = call("exec.run", dict(shell="cmd", command="echo 한글🙂 1>&2"), 35)
                body = err["result"]["structuredContent"]
                assert body["stderr"].strip() == "한글🙂" and not body["encoding_lossy"]
            else:
                interrupted = call("exec.run", dict(shell="sh", command="printf before; kill -TERM $$"), 36)
                data = interrupted["result"]["structuredContent"]
                assert interrupted["result"]["isError"] and data["error_code"] == "PROCESS_SIGNALED"
                assert data["exit_code"] is None and not data["timed_out"]
                assert data["signal"] == 15 and data["stdout"] == "before"
                result = call("exec.run", dict(shell="sh", command="printf ready; exec sleep 1",
                                                timeout_ms=200), 33)["result"]
                assert result["isError"] is True
                data = result["structuredContent"]
                assert data["timed_out"] and data["exit_code"] is None and data["stdout"] == "ready"
                assert data["ok"] is False and data["error_code"] == "TIMEOUT"
            proc.stdin.close()
            assert proc.wait(timeout=8) == 0
            assert CANARY not in proc.stderr.read(), "unexpected logging of a value"
        assert not list(Path(tmp).iterdir())
    print("Exec environment, invalid names and platform checks passed")


if __name__ == "__main__":
    run_cases()
