"""Observe the Linux release smoke without exporting traces, cores or kernel logs."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time

from smoke_desktop_release import FRONTEND_READY, HOST_READY, WEB_PROCESS_TERMINATED


def renderer_exits(trace: Path, kernel: str) -> list[dict]:
    # strace -f reports every thread. Only getpid's result identifies its
    # process leader. The smoke harness deliberately kills the group on cleanup.
    renderers = set()
    exits = []
    cleanup = False
    with trace.open(errors="replace") as stream:
        for line in stream:
            if match := re.search(r"getpid(?:\(\)| resumed>)\s+= (\d+)<WebKitWebProces>", line):
                renderers.add(match[1])
            if re.match(r"\d+<python[0-9.]*>\s+kill\(-\d+, SIGKILL", line):
                cleanup = True
            match = re.match(r"(\d+)<[^>]+>\s+\+\+\+ (?:killed by (SIG[A-Z0-9]+)|exited with (\d+))", line)
            if not match or match[1] not in renderers:
                continue
            pid = match[1]
            faults = [msg for msg in kernel.splitlines() if f"WebKitWebProces[{pid}]" in msg]
            modules = sorted({lib for msg in faults for lib in
                              ("libjavascriptcoregtk", "libwebkit2gtk", "libc.so", "libGL", "libLLVM")
                              if lib in msg})
            exits.append({
                "after_group_cleanup_started": cleanup,
                "signal": match[2], "exit": int(match[3]) if match[3] else None,
                "core_dumped": "(core dumped)" in line,
                "kernel_oom_victim": f"Killed process {pid} (WebKitWebProces)" in kernel,
                "kernel_fault": bool(faults), "fault_modules": modules,
            })
    return exits


def oom_kills() -> int:
    with open("/proc/vmstat", encoding="ascii") as counters:
        return int(dict(line.split() for line in counters)["oom_kill"])


def verify_launch(mode, evidence):
    if (evidence["status"] != 0 or not evidence["frontend_ready"] or not evidence["host_ready"]
            or evidence["web_process_terminated"]):
        raise RuntimeError(f"Linux desktop startup failed ({mode})")
    if evidence["kernel_query_status"] != 0:
        raise RuntimeError("Could not read the runner kernel journal")
    if evidence["kernel_webkit_oom_records"] or evidence["kernel_webkit_fault_records"]:
        raise RuntimeError("Kernel reported a renderer failure")
    if mode == "traced" and (not evidence["renderers"] or any(
        not item["after_group_cleanup_started"] or item["signal"] != "SIGKILL"
        or item["exit"] is not None or item["kernel_oom_victim"] or item["kernel_fault"]
        or item["core_dumped"] for item in evidence["renderers"]
    )):
        raise RuntimeError("Missing renderer evidence or unexpected web process exit")


def verify_startup(report, source, controller):
    if report["source"] != source or report["controller"] != controller:
        raise RuntimeError("Startup evidence does not match source and controller")
    for mode in ("traced", "native"):
        verify_launch(mode, report[mode])


def observe(binary: Path, tag: str, output: Path) -> None:
    output.mkdir()
    report = {"binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
              "source": os.environ["SOURCE_SHA"], "controller": os.environ["GITHUB_SHA"],
              "webkit": subprocess.check_output(["pkg-config", "--modversion", "webkit2gtk-4.1"],
                                                text=True).strip()}
    for mode in ("traced", "native"):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            trace = root / "signals"
            cmd = [sys.executable, str(Path(__file__).with_name("smoke_desktop_release.py")),
                   "--binary", str(binary), "--expected-version", tag, "--log-directory", scratch]
            if mode == "traced":
                cmd = ["strace", "-f", "-Y", "-e", "trace=kill,getpid", "-o", str(trace), *cmd]
            start = int(time.time())
            before = oom_kills()
            # The child may print sensitive data on failure. Only known
            # lifecycle markers and kernel classifications enter the receipt.
            run = subprocess.run(cmd, env=dict(os.environ, HOME=scratch), capture_output=True)
            log = root / "linux/startup.log"
            text = log.read_text() if log.exists() else ""
            evidence = report[mode] = {
                "status": run.returncode, "startup_log": log.exists(),
                "frontend_ready": FRONTEND_READY in text, "host_ready": HOST_READY in text,
                "web_process_terminated": WEB_PROCESS_TERMINATED in text,
                "oom_kills_system_wide": oom_kills() - before,
            }
            journal = subprocess.run(["sudo", "-n", "journalctl", "-q", "-k", "--no-pager",
                                      "-o", "cat", "--since", f"@{start}"],
                                     capture_output=True, text=True, errors="replace")
            evidence["kernel_query_status"] = journal.returncode
            evidence["kernel_webkit_oom_records"] = len(re.findall(
                r"Killed process \d+ \(WebKitWebProces\)", journal.stdout))
            evidence["kernel_webkit_fault_records"] = len(re.findall(
                r"WebKitWebProces\[\d+\]", journal.stdout))
            if mode == "traced":
                evidence["renderers"] = renderer_exits(trace, journal.stdout)
            (output / "renderer.json").write_text(json.dumps(report, indent=2) + "\n")
            print(mode, json.dumps(evidence), flush=True)
            verify_launch(mode, evidence)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    observe(args.binary.resolve(strict=True), args.tag, args.output)
