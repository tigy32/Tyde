#!/usr/bin/env python3
from __future__ import annotations

import argparse
import enum
import os
import pathlib
import queue
import signal
import subprocess
import sys
import threading


FRONTEND_READY = "webview.lifecycle event=frontend_ready label=main "
HOST_READY = "proxy router received line from host"
WEB_PROCESS_TERMINATED = "ui.diagnostic layer=native event=web_process_terminated "


class StartupEvent(enum.Enum):
    READY = enum.auto()
    WEB_PROCESS_TERMINATED = enum.auto()
    OUTPUT_ENDED = enum.auto()


def log_oom_kills(phase: str) -> None:
    if sys.platform != "linux":
        return
    try:
        with open("/proc/vmstat", encoding="ascii") as counters:
            for line in counters:
                if line.startswith("oom_kill "):
                    print(f"Linux system-wide OOM kills {phase}: {int(line.split()[1])}", flush=True)
                    return
        print("Linux vmstat has no oom_kill counter", file=sys.stderr)
    except OSError as error:
        print(f"Cannot read Linux vmstat: {error}", file=sys.stderr)


def launch(binary: pathlib.Path, log_directory: pathlib.Path, shell: str | None) -> None:
    log_directory.mkdir(parents=True, exist_ok=True)
    environment = os.environ.copy()
    environment.update(
        RUST_LOG="info", RUST_BACKTRACE="full",
        TYDE_TRACING_DIR_PATH=str(log_directory / "tracing"),
    )
    if shell is not None:
        environment["SHELL"] = shell
    output: queue.Queue[StartupEvent] = queue.Queue()
    log_oom_kills("before launch")
    with (log_directory / "startup.log").open("w", encoding="utf-8") as log:
        process = subprocess.Popen(
            [str(binary)], cwd=binary.parent, env=environment,
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT, text=True, errors="replace",
            start_new_session=True,
        )

        def read_output() -> None:
            frontend_ready = host_ready = False
            try:
                for line in process.stdout:
                    log.write(line)
                    log.flush()
                    if WEB_PROCESS_TERMINATED in line:
                        output.put(StartupEvent.WEB_PROCESS_TERMINATED)
                    elif not (frontend_ready and host_ready):
                        frontend_ready |= FRONTEND_READY in line
                        host_ready |= HOST_READY in line
                        if frontend_ready and host_ready:
                            output.put(StartupEvent.READY)
            finally:
                output.put(StartupEvent.OUTPUT_ENDED)

        reader = threading.Thread(target=read_output)
        reader.start()
        try:
            try:
                event = output.get(timeout=600)
            except queue.Empty as error:
                raise RuntimeError("Desktop startup test hung for ten minutes") from error
            phase = "before frontend and host readiness"
            if event is StartupEvent.READY:
                phase = "after readiness"
                try:
                    event = output.get(timeout=5)
                except queue.Empty as error:
                    if (status := process.poll()) is not None:
                        raise RuntimeError(f"Desktop exited after readiness (exit {status})") from error
            if event is StartupEvent.OUTPUT_ENDED:
                if (status := process.poll()) is not None:
                    raise RuntimeError(f"Desktop exited {phase} (exit {status})")
                raise RuntimeError(f"Desktop output ended {phase} with shell still running")
        finally:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            process.wait()
            reader.join()
            process.stdout.close()
        # A termination already in the pipe at the survival deadline precedes EOF.
        if event is StartupEvent.READY:
            event = output.get_nowait()
        if event is StartupEvent.WEB_PROCESS_TERMINATED:
            log_oom_kills("after web process termination")
            raise RuntimeError(f"WebKit web process terminated {phase}")
    print(f"PASS desktop frontend and local host startup ({shell or sys.platform})")


def main() -> int:
    parser = argparse.ArgumentParser(description="Launch the real release desktop and await readiness.")
    parser.add_argument("--binary", type=pathlib.Path, required=True)
    parser.add_argument("--expected-version", required=True)
    parser.add_argument("--log-directory", type=pathlib.Path, required=True)
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    logs = args.log_directory.resolve()
    if sys.platform == "win32":
        return subprocess.run([
            "pwsh", "-NoProfile", "-File",
            str(pathlib.Path(__file__).with_name("smoke_windows_release.ps1")),
            "-Binary", str(binary), "-ExpectedVersion", args.expected_version,
            "-LogDirectory", str(logs),
        ], check=False).returncode
    try:
        actual = subprocess.run(
            [str(binary), "--version"], check=True, capture_output=True, text=True,
        ).stdout.strip()
        if actual != args.expected_version.removeprefix("v"):
            raise RuntimeError(f"Desktop version mismatch: {actual}")
        shells = ["/bin/zsh", "/bin/bash"] if sys.platform == "darwin" else [None]
        for shell in shells:
            launch(binary, logs / pathlib.Path(shell or sys.platform).name, shell)
    except (OSError, RuntimeError, subprocess.CalledProcessError) as error:
        print(f"FAIL {error}", file=sys.stderr)
        for path in logs.glob("*/startup.log"):
            print(f"--- {path} ---\n{path.read_text(encoding='utf-8')}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
