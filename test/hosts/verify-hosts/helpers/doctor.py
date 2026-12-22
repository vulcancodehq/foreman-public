#!/usr/bin/env python3
"""Read-only ownership, release and pinned-host readiness checks."""
import sys
sys.dont_write_bytecode = True
import json
import urllib.request
from launch import ROOT, HARNESS, command, environment, home_for, process_identity, run_dir


def main(directory):
    home_for(directory)
    env = environment(directory)
    pins = json.loads((ROOT / ".ci/package.json").read_text())["devDependencies"]
    for host, package in (("codex", "@openai/codex"), ("claude", "@anthropic-ai/claude-code")):
        version = command([host, "--version"], env=env, timeout=20)
        if pins[package] not in version:
            raise RuntimeError(f"Expected {host} {pins[package]}, got {version}")
    processes = [json.loads(line) for line in (directory / "state/processes.jsonl").read_text().splitlines()]
    fixture = processes[0]
    if str(HARNESS) not in fixture["identity"] or process_identity(fixture["pid"]) != fixture["identity"]:
        raise RuntimeError(f"This run's fixture is not alive: expected {fixture}, observed {process_identity(fixture['pid'])}")
    with urllib.request.urlopen(env["ANTHROPIC_BASE_URL"] + "/health", timeout=5) as response:
        if json.load(response)["token"] != (directory / "state/token").read_text():
            raise RuntimeError("The fixture port belongs to another run")
    release = (directory / "state/release").read_text()
    command(["node", release + "/install.mjs", "verify"], env=env, timeout=20)
    print("Pinned hosts, verified release and owned loopback fixture are ready")


if __name__ == "__main__":
    directory = run_dir()
    try:
        main(directory)
    except Exception as error:
        print(str(error), file=sys.stderr)
        raise SystemExit(1)
