"""Exercise real host sessions against verified release copies; no real credentials.

Python 3 standard library only. `pnpm test:hosts` runs it from test/hosts/sessions.test.ts; run it directly as `python3 smoke-sessions.py <release> [<second-release>]`.
All host settings, trust decisions, and logs live in a disposable directory.
"""

import argparse
import http.server
import json
import os
from pathlib import Path
import shutil
import tempfile
import threading
from host_sessions import (AGY_PAIR_SKILLS, Fixture, agy_session,
                           assert_disposable_home, claude_session,
                           codex_session, installed_files, real_user_home, run)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("release_a", type=Path)
    parser.add_argument("release_b", type=Path, nargs="?")
    parser.add_argument("--no-pty", action="store_true")
    args = parser.parse_args()
    release_a = args.release_a.resolve()
    release_b = (args.release_b or release_a).resolve()
    verify_env = {key: os.environ[key] for key in ("PATH", "TMPDIR", "GIT_CEILING_DIRECTORIES") if key in os.environ}
    print(run(["node", str(release_a / "install.mjs"), "verify"], release_a, verify_env).strip(), flush=True)
    if release_b != release_a:
        run(["node", str(release_b / "install.mjs"), "verify"], release_b, verify_env)
    with tempfile.TemporaryDirectory(prefix="agent-plugins-sessions-") as temporary:
        lab = Path(temporary).resolve()
        copies = [lab / "release A", lab / "release B"]
        for source, copy in zip((release_a, release_b), copies):
            shutil.copytree(source, copy)
            run(["node", str(copy / "install.mjs"), "verify"], copy, verify_env)
        task_home = assert_disposable_home(lab / "home")
        agy_work = lab / "agy-workspace"
        agy_work.mkdir(parents=True)
        for path in [task_home / ".codex", task_home / ".claude"]:
            path.mkdir(parents=True)
        real_home = real_user_home()
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Fixture)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        endpoint = f"http://127.0.0.1:{server.server_port}"
        env = {
            **verify_env,
            "TMPDIR": str(lab),
            "HOME": str(task_home),
            "CODEX_HOME": str(task_home / ".codex"),
            "CLAUDE_CONFIG_DIR": str(task_home / ".claude"),
            "XDG_CONFIG_HOME": str(task_home / ".config"),
            "XDG_CACHE_HOME": str(task_home / ".cache"),
            "XDG_STATE_HOME": str(task_home / ".state"),
            "TERM": "xterm-256color", "DISABLE_AUTOUPDATER": "1",
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
            "AGY_CLI_DISABLE_AUTO_UPDATE": "1",
            "AGY_CLI_FORCE_FILE_TOKEN_STORAGE": "1",
            "ANTHROPIC_BASE_URL": endpoint,
        }
        has_agy = shutil.which("agy", path=env["PATH"]) is not None
        (task_home / ".codex/config.toml").write_text(
            'model_provider = "fixture"\nmodel = "fixture"\n'
            '[model_providers.fixture]\nname = "Local fixture"\n'
            f'base_url = "{endpoint}/v1"\nwire_api = "responses"\nrequires_openai_auth = false\n')
        try:
            for host in ["codex", "claude", *(["agy"] if has_agy else [])]:
                print(run([host, "--version"], task_home, env).strip(), flush=True)
            if has_agy:
                run(["git", "init", "--quiet", "-b", "main"], agy_work, env)
                for copy in copies:
                    validation = json.loads(
                        run(["agy", "plugin", "validate", "--strict", "--json",
                             str(copy / "agy/plugins/pair")], task_home, env)
                    )
                    assert validation["name"] == "pair", validation
                    assert validation["components"]["skills"] == len(AGY_PAIR_SKILLS), validation
                    assert not [f for f in validation.get("findings", [])
                                if f.get("severity") in ("error", "warning")], validation
            for index, copy in enumerate([copies[0], copies[1], copies[0]]):
                stage = ["install", "replacement", "rollback"][index]
                request_start = len(Fixture.requests)
                for host in ["codex", "claude"]:
                    scope = ["--scope", "user"] if host == "claude" else []
                    catalog_path = (".agents/plugins/marketplace.json" if host == "codex"
                                    else ".claude-plugin/marketplace.json")
                    catalog = json.loads((copy / host / catalog_path).read_text())
                    if index:
                        previous = copies[0] if index == 1 else copies[1]
                        old_catalog = json.loads((previous / host / catalog_path).read_text())
                        for plugin in old_catalog["plugins"]:
                            selector = f"{plugin['name']}@{old_catalog['name']}"
                            run([host, "plugin", "remove" if host == "codex" else "uninstall",
                                 selector, *scope, *(["--keep-data"] if host == "claude" else [])], task_home, env)
                        run([host, "plugin", "marketplace", "remove", "vulcancode-local", *scope], task_home, env)
                    run([host, "plugin", "marketplace", "add", str(copy / host), *scope], task_home, env)
                    for plugin in catalog["plugins"]:
                        selector = f"{plugin['name']}@{catalog['name']}"
                        run([host, "plugin", "add" if host == "codex" else "install", selector, *scope], task_home, env)
                    installed_files(host, copy, task_home)
                if has_agy:
                    if index:
                        agy_installed = task_home / ".gemini/config/plugins/pair"
                        with (agy_installed / "skills/implement/SKILL.md").open("a", encoding="utf8") as cached:
                            cached.write("\n<!-- stale cached Pair -->\n")
                        stale_skill = agy_installed / "skills/stale/SKILL.md"
                        stale_skill.parent.mkdir(parents=True, exist_ok=True)
                        stale_skill.write_text("stale\n", encoding="utf8")
                    if index == 0:
                        agy_plan = json.loads(
                            run(["node", str(copies[0] / "install.mjs"), "plan", "agy", "--json"], task_home, env)
                        )
                        agy_commands = agy_plan["install"]
                    else:
                        agy_plan = json.loads(
                            run(["node", str(copies[1] / "install.mjs"), "plan", "agy",
                                 "--previous", str(copies[0]), "--json"], task_home, env)
                        )
                        agy_commands = agy_plan["install"] if index == 1 else agy_plan["rollback"]
                    assert agy_commands == [
                        ["agy", "plugin", "install", str((copy / "agy/plugins/pair").resolve())]
                    ], agy_commands
                    for argv in agy_commands:
                        run(argv, task_home, env)
                    installed_files("agy", copy, task_home)
                    listed = json.loads(run(["agy", "plugin", "list", "--json"], task_home, env))
                    assert len(listed) == 1 and listed[0]["name"] == "pair" and listed[0]["enabled"] is True, listed
                    assert Path(listed[0]["path"]).resolve() == (task_home / ".gemini/config/plugins/pair").resolve(), listed
                    assert sorted(listed[0]["skills"]) == AGY_PAIR_SKILLS, listed
                verified = ["package bytes"]
                if not args.no_pty:
                    codex_session(task_home, env)
                    menu_start = len(Fixture.requests)
                    claude_session(task_home, env, lab, stage)
                    assert len(Fixture.requests) == menu_start, "Claude menu caused a model request"
                    assert any("vulcancode-local/pair/" in body and "config/SKILL.md" in body
                               for path, body in Fixture.requests[request_start:] if path == "/v1/responses")
                    verified.extend(("Codex turn with Pair skills", "Claude /pair:config menu"))
                if has_agy:
                    agy_start = len(Fixture.requests)
                    agy_session(task_home, env, endpoint, cwd=agy_work)
                    agy_bodies = [body for path, body in Fixture.requests[agy_start:]
                                  if path.startswith("/v1beta/models/") and ":streamGenerateContent" in path]
                    assert agy_bodies, "Antigravity session made no loopback request"
                    expected_config = str(task_home / ".gemini/config/plugins/pair/skills/config/SKILL.md")
                    expected_implement = str(task_home / ".gemini/config/plugins/pair/skills/implement/SKILL.md")
                    assert any(expected_config in body and expected_implement in body
                               for body in agy_bodies), "Installed disposable-home Pair skills missing from Antigravity request"
                    assert all(str(real_home) not in body.replace(f"{lab}/", "") for body in agy_bodies), (
                        f"Antigravity request leaked operator home path {real_home}"
                    )
                    verified.append("Antigravity (agy) turn with Pair skills")
                print(f"{stage}: {', '.join(verified)} passed", flush=True)
            status = "Headless install checks passed" if args.no_pty else "Fresh interactive sessions passed"
            print(f"{status}. Loopback model only.", flush=True)
        finally:
            server.shutdown()
            server.server_close()


if __name__ == "__main__":
    main()
