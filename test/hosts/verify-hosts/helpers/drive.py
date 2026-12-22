#!/usr/bin/env python3
"""Drive installed Pair through pinned host commands and real sessions."""
import sys
sys.dont_write_bytecode = True
import json
from pathlib import Path
import shutil
from launch import ROOT, command, environment, home_for, record_process, run_dir, write_json
sys.path.insert(0, str(ROOT / "packages/pair/hosts/test"))
from host_sessions import (claude_session, codex_session, codex_terminal, installed_files)


def install(directory, home, release, env):
    actions = {}
    for host in ("codex", "claude"):
        plan = json.loads(command(["node", str(release / "install.mjs"), "plan", host, "--json"], home, env))
        actions[host] = []
        for argv in plan["install"]:
            actions[host].append({"argv": argv, "output": command(argv, home, env, timeout=60)})
        installed_files(host, release, home)
    write_json(directory / "evidence/install.json", actions)
    write_json(directory / "state/installed.json", {"release": str(release)})


def main(directory, check):
    home = home_for(directory)
    env = environment(directory)
    release = Path((directory / "state/release").read_text())
    evidence = directory / "evidence"
    if not (directory / "state/installed.json").exists():
        install(directory, home, release, env)
    on_start = lambda process: record_process(directory, process)
    if check in ("enable", "pair-command"):
        codex_log = evidence / "codex-session.txt"
        if check == "enable":
            codex_session(home, env, codex_log, on_start)
        else:
            with codex_terminal(home, env, codex_log, on_start) as terminal:
                terminal.command("Use the pair:config skill to show configuration.")
                terminal.expect("PAIR_CONFIG_COMPLETE")
        before = (directory / "state/fixture-requests.jsonl").read_bytes()
        claude_session(home, env, directory / "scratch", check, evidence / "claude-session.txt", on_start)
        assert (directory / "state/fixture-requests.jsonl").read_bytes() == before, "Claude menu made a model request"
        requests = [json.loads(line) for line in before.decode().splitlines()]
        assert any("config/SKILL.md" in json.dumps(item) and "vulcancode-local/pair/" in json.dumps(item)
                   for item in requests), "Installed Pair skill missing from Codex request"
        shutil.copyfile(directory / "state/fixture-requests.jsonl", evidence / "requests.jsonl")
    if check == "pair-command":
        global_path = home / ".config/pair/config.json"
        global_path.parent.mkdir(parents=True, exist_ok=True)
        write_json(global_path, {"auto_merge": "off"})
        repo_path = home / ".pair.json"
        write_json(repo_path, {"auto_merge": "off"})
        configs = {}
        for host in ("codex", "claude"):
            if host == "codex":
                plugin_root = next(home.glob(".codex/plugins/cache/vulcancode-local/pair/*"))
                entry = plugin_root / "skills/config/SKILL.md"
            else:
                plugins = json.loads((home / ".claude/plugins/installed_plugins.json").read_text())
                plugin = next(p for p in plugins["plugins"]["pair@vulcancode-local"] if p["scope"] == "user")
                plugin_root = Path(plugin["installPath"])
                entry = plugin_root / "commands/config.md"
            assert not (plugin_root / "bin").exists(), f"Unexpected legacy bin/ in {plugin_root}"
            assert "pair config show" in entry.read_text(), f"Missing native pair config in {entry}"
            config = json.loads(command(["pair", "config", "show", "--json"], home, env))
            assert config["path"] == str(global_path), config
            assert config["repo_path"] == str(repo_path), config
            configs[host] = config
        write_json(evidence / "pair-command.json", configs)
    print(f"{check}: installed bytes and requested host behaviour passed")


if __name__ == "__main__":
    directory = run_dir()
    if len(sys.argv) != 2 or sys.argv[1] not in ("install", "enable", "pair-command"):
        raise SystemExit(2)
    try:
        main(directory, sys.argv[1])
    except Exception as error:
        print(str(error), file=sys.stderr)
        raise SystemExit(1)
