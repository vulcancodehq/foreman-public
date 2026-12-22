#!/usr/bin/env python3
"""Prepare a committed release and a private loopback host fixture."""
import sys
sys.dont_write_bytecode = True
import json
import os
from pathlib import Path
import pwd
import secrets
import shutil
import subprocess
import time

ROOT = Path(__file__).resolve().parents[4]
HARNESS = ROOT / "packages/pair/hosts/test/host_sessions.py"


def run_dir():
    value = os.environ.get("VERIFY_RUN_DIR", "")
    if not value or not Path(value).is_absolute():
        print("VERIFY_RUN_DIR must be an absolute directory", file=sys.stderr)
        raise SystemExit(2)
    return Path(value).resolve()


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n")


def home_for(directory):
    home = directory / "scratch/home"
    if home.resolve() == Path(pwd.getpwuid(os.getuid()).pw_dir).resolve():
        raise RuntimeError("Refusing the operator's real home")
    return home


def command(argv, cwd=ROOT, env=None, timeout=240):
    result = subprocess.run(argv, cwd=cwd, env=env, text=True, capture_output=True, timeout=timeout)
    if result.returncode:
        raise RuntimeError(f"{argv[0]} exited {result.returncode}: {result.stdout}{result.stderr}")
    return result.stdout.strip()


def process_identity(pid):
    result = subprocess.run(["ps", "-p", str(pid), "-o", "lstart=,command="], text=True, capture_output=True)
    return result.stdout.strip()


def record_process(directory, process):
    with (directory / "state/processes.jsonl").open("a") as log:
        log.write(json.dumps({"pid": process.pid, "identity": process_identity(process.pid)}) + "\n")


def environment(directory):
    home = home_for(directory)
    prefix = json.loads((directory / "state/path.json").read_text())
    env = {"PATH": os.pathsep.join(prefix + [os.environ.get("PATH", "")]),
           "HOME": str(home), "CODEX_HOME": str(home / ".codex"),
           "CLAUDE_CONFIG_DIR": str(home / ".claude"),
           "XDG_CONFIG_HOME": str(home / ".config"), "XDG_CACHE_HOME": str(home / ".cache"),
           "XDG_STATE_HOME": str(home / ".local/state"), "TERM": "xterm-256color",
           "DISABLE_AUTOUPDATER": "1", "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1"}
    for key in ("FOREMAN_CHECK_RUN", "TMPDIR"):
        if key in os.environ:
            env[key] = os.environ[key]
    if (directory / "state/port").exists():
        env["ANTHROPIC_BASE_URL"] = "http://127.0.0.1:" + (directory / "state/port").read_text().strip()
    return env


def main(directory):
    if directory.exists() and any(directory.iterdir()):
        raise RuntimeError("Launch requires an empty VERIFY_RUN_DIR")
    for name in ("state", "scratch", "evidence"):
        (directory / name).mkdir(parents=True, exist_ok=True)
    (directory / "state/recipe").write_text(str(ROOT))
    owner = Path(command(["git", "rev-parse", "--path-format=absolute", "--git-common-dir"])).parent
    modules = ROOT / "node_modules"
    if not modules.exists():
        if not (owner / "node_modules").is_dir() or (ROOT / "pnpm-lock.yaml").read_bytes() != (owner / "pnpm-lock.yaml").read_bytes():
            raise RuntimeError(f"Run pnpm install in {owner}; matching workspace dependencies are required")
        target = owner / "node_modules"
        write_json(directory / "state/dependency-link.json", {"path": str(modules), "target": str(target)})
        modules.symlink_to(target, target_is_directory=True)
    if not (owner / ".ci/node_modules/.bin/codex").exists() or not (owner / ".ci/node_modules/@anthropic-ai/claude-code/cli-wrapper.cjs").exists() or (ROOT / ".ci/package-lock.json").read_bytes() != (owner / ".ci/package-lock.json").read_bytes():
        raise RuntimeError(f"Run npm ci --ignore-scripts --prefix .ci in {owner}; matching pinned hosts are required")
    extra_paths = [str(owner / ".ci/bin"), str(owner / ".ci/node_modules/.bin")]
    if not shutil.which("pair"):
        for candidate in (
            ROOT / "target/release/pair",
            ROOT / "target/debug/pair",
            owner / "target/release/pair",
            owner / "target/debug/pair",
        ):
            if candidate.is_file() and os.access(candidate, os.X_OK):
                extra_paths.insert(0, str(candidate.parent))
                break
        else:
            raise RuntimeError(
                "Native `pair` binary not found on PATH or in target/{release,debug}/pair; "
                "run `cargo build --locked -p pair-cli` first."
            )
    write_json(directory / "state/path.json", extra_paths)
    release_override = os.environ.get("VERIFY_RELEASE")
    if release_override:
        if not Path(release_override).is_absolute():
            raise RuntimeError("VERIFY_RELEASE must be absolute")
        release = Path(release_override).resolve()
    else:
        release = directory / "scratch/release"
        commit = command(["git", "rev-parse", "HEAD"])
        command(["node", "scripts/distribution/generate.ts", str(release), "--commit", commit])
    command(["node", str(release / "install.mjs"), "verify"])
    (directory / "state/release").write_text(str(release))
    home = home_for(directory)
    (home / ".codex").mkdir(parents=True)
    (home / ".claude").mkdir()
    command(["git", "init", "-b", "main", str(home)], env=environment(directory))
    (directory / "state/token").write_text(secrets.token_hex(24))
    with (directory / "state/fixture.log").open("w") as log:
        process = subprocess.Popen([sys.executable, "-B", str(HARNESS), "fixture", str(directory)],
                                   env=environment(directory), stdout=log, stderr=log, start_new_session=True)
    record_process(directory, process)
    deadline = time.monotonic() + 20
    while not (directory / "state/port").exists():
        if process.poll() is not None or time.monotonic() >= deadline:
            raise RuntimeError("Loopback fixture did not become ready")
        time.sleep(0.05)
    (directory / "state/processes.jsonl").write_text("")
    record_process(directory, process)
    endpoint = environment(directory)["ANTHROPIC_BASE_URL"]
    (home / ".codex/config.toml").write_text(
        'model_provider = "fixture"\nmodel = "fixture"\napproval_policy = "never"\nsandbox_mode = "danger-full-access"\n'
        '[model_providers.fixture]\nname = "Local fixture"\n' +
        f'base_url = "{endpoint}/v1"\nwire_api = "responses"\nrequires_openai_auth = false\n')
    print(f"Ready: {endpoint}; release {release}")


if __name__ == "__main__":
    directory = run_dir()
    try:
        main(directory)
    except Exception as error:
        print(str(error), file=sys.stderr)
        raise SystemExit(1)
