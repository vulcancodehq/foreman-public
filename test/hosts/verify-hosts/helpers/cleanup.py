#!/usr/bin/env python3
"""Remove only this run's dependency link, processes and disposable state."""
import sys
sys.dont_write_bytecode = True
import json
import os
from pathlib import Path
import shutil
import signal
import time
from launch import ROOT, process_identity, run_dir


def main(directory):
    if not directory.exists():
        return
    owner = directory / "state/recipe"
    if not owner.exists():
        return
    if owner.read_text() != str(ROOT):
        raise RuntimeError("Cleanup directory belongs to another recipe checkout")
    link_record = directory / "state/dependency-link.json"
    if link_record.exists():
        record = json.loads(link_record.read_text())
        link = Path(record["path"])
        if link.is_symlink() and os.readlink(link) == record["target"]:
            link.unlink()
    processes = directory / "state/processes.jsonl"
    if processes.exists():
        for line in reversed(processes.read_text().splitlines()):
            record = json.loads(line)
            pid = record["pid"]
            if not record["identity"] or process_identity(pid) != record["identity"]:
                continue
            try:
                os.killpg(pid, signal.SIGTERM)
                deadline = time.monotonic() + 3
                while process_identity(pid) == record["identity"] and time.monotonic() < deadline:
                    time.sleep(0.05)
                if process_identity(pid) == record["identity"]:
                    os.killpg(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
    for name in ("scratch", "state"):
        if (directory / name).exists():
            shutil.rmtree(directory / name)
    (directory / "evidence").mkdir(exist_ok=True)
    (directory / "evidence/cleanup.log").write_text("Removed dependency link, stopped recorded processes, removed scratch and state.\n")


if __name__ == "__main__":
    directory = run_dir()
    try:
        main(directory)
    except Exception as error:
        print(str(error), file=sys.stderr)
        raise SystemExit(1)
