"""Installed entry discovery through real host sessions and a loopback model."""
import argparse
import contextlib
import http.server
import json
import os
from pathlib import Path
import re
import shutil
import sys
import tempfile
import threading

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "packages/pair/hosts/test"))
from host_sessions import (Terminal, answer_prompts, agy_session,
                           assert_disposable_home, Fixture, CLAUDE_PROMPTS,
                           CODEX_ARGS, CODEX_PROMPTS, ANSWER, FAKE_KEY,
                           real_user_home, run)


def claude_menu_entry(home, name):
    path = home / ".claude/skills" / name / "SKILL.md"
    frontmatter = re.match(r"---\n(.*?)^---[ \t]*$", path.read_text(), re.DOTALL | re.MULTILINE)
    assert frontmatter, f"{path} has no frontmatter"
    scalar = re.search(r"^description:[ \t]+(\S.*)$", frontmatter[1], re.MULTILINE)
    assert scalar, f"{path} frontmatter has no description"
    description = scalar[1].strip()
    if description.startswith('"'):
        description = json.loads(description)
    elif description.startswith("'"):
        quoted = re.fullmatch(r"'((?:[^']|'')*)'", description)
        assert quoted, f"{path} description has invalid quoting"
        description = quoted[1].replace("''", "'")
    words = description.split()[:4]
    assert words, f"{path} description is blank"
    boundary = r"\b" if re.search(r"\w$", words[-1]) else ""
    return rf"/{name}\s+" + r"\s+".join(map(re.escape, words)) + boundary


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("home")
    parser.add_argument("--no-pty", action="store_true")
    args = parser.parse_args()
    home = assert_disposable_home(args.home)
    real_home = real_user_home()
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Fixture)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    endpoint = f"http://127.0.0.1:{server.server_port}"
    env = {**{key: os.environ[key] for key in ("PATH", "GIT_CEILING_DIRECTORIES") if key in os.environ},
           "HOME": str(home),
           "TMPDIR": str(home.parent),
           "CODEX_HOME": str(home / ".codex"), "CLAUDE_CONFIG_DIR": str(home / ".claude"),
           "XDG_CONFIG_HOME": str(home / ".config"), "XDG_CACHE_HOME": str(home / ".cache"),
           "XDG_STATE_HOME": str(home / ".state"),
           "TERM": "xterm-256color", "DISABLE_AUTOUPDATER": "1",
           "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
           "AGY_CLI_DISABLE_AUTO_UPDATE": "1",
           "AGY_CLI_FORCE_FILE_TOKEN_STORAGE": "1",
           "ANTHROPIC_BASE_URL": endpoint}
    config = home / ".codex/config.toml"
    # Provider settings belong at the root, ahead of marketplace/plugin tables.
    config.write_text('model_provider = "fixture"\nmodel = "fixture"\n' + config.read_text() +
                      '\n[model_providers.fixture]\nname = "Local fixture"\n' +
                      f'base_url = "{endpoint}/v1"\nwire_api = "responses"\nrequires_openai_auth = false\n')
    try:
        verified = []
        if not args.no_pty:
            with contextlib.closing(Terminal(CODEX_ARGS, home, env)) as terminal:
                answer_prompts(terminal, CODEX_PROMPTS, "fixture default")
                terminal.command("$foreman show current status")
                terminal.expect(ANSWER)
            requests = "\n".join(body for path, body in Fixture.requests if path == "/v1/responses")
            assert "foreman/SKILL.md" in requests, "Entry skill missing from Codex request"
            assert "foreman-coordinator" not in requests, "Explicit-only coordinator is listed only when named in Codex"
            before = len(Fixture.requests)
            with contextlib.closing(Terminal(["claude"], home, {**env, "ANTHROPIC_API_KEY": FAKE_KEY})) as terminal:
                answer_prompts(terminal, CLAUDE_PROMPTS, r"for shortcuts|shift\+tab to cycle")
                terminal.send("/foreman")
                terminal.expect(claude_menu_entry(home, "foreman"))
                terminal.send("-coordinator")
                terminal.expect(claude_menu_entry(home, "foreman-coordinator"))
            assert len(Fixture.requests) == before, "Claude menu made a model request"
            verified.extend(("Claude", "Codex"))
        if shutil.which("agy", path=env["PATH"]):
            with tempfile.TemporaryDirectory(prefix="foreman-agy-workspace-", dir=home.parent) as agy_work:
                run(["git", "init", "--quiet", "-b", "main"], agy_work, env)
                agy_start = len(Fixture.requests)
                prompt = "/foreman show current status"
                agy_session(home, env, endpoint, prompt=prompt, cwd=agy_work)
                agy_bodies = [
                    body for path, body in Fixture.requests[agy_start:]
                    if path.startswith("/v1beta/models/") and ":streamGenerateContent" in path
                ]
                assert agy_bodies, "Antigravity session made no loopback request"
                entry = home / ".gemini/config/skills/foreman/SKILL.md"
                rendered = entry.read_text().split("---", 2)[-1].strip()
                assert "write_file" in rendered and "Use `agy` for `<host>`" in rendered
                assert "$foreman" not in rendered
                assert any(
                    prompt in text and str(entry) in text and rendered in text and "$foreman" not in text
                    for body in agy_bodies
                    for message in json.loads(body)["contents"] if message["role"] == "user"
                    for part in message["parts"]
                    if (text := part.get("text"))
                ), "Antigravity did not attach the rendered /foreman entry to the user request"
                agy_requests = "\n".join(agy_bodies)
                for expected in (
                    str(home / ".gemini/config/skills/foreman/SKILL.md"),
                    str(home / ".gemini/config/skills/foreman-coordinator/SKILL.md"),
                    str(home / ".agents/skills/develop-product/SKILL.md"),
                    str(home / ".gemini/config/plugins/pair/skills/config/SKILL.md"),
                ):
                    assert expected in agy_requests, f"{expected} missing from Antigravity request"
                shadowed = str(home / ".agents/skills/foreman/SKILL.md")
                assert shadowed not in agy_requests, f"User .gemini/config/skills failed to shadow {shadowed}"
                assert str(real_home) not in agy_requests.replace(f"{home.parent}/", ""), (
                    f"Antigravity request leaked operator home path {real_home}"
                )
                run(["agy", "plugin", "disable", "pair"], agy_work, env)
                try:
                    disabled_start = len(Fixture.requests)
                    agy_session(home, env, endpoint, prompt="Show current Foreman status.", cwd=agy_work)
                    disabled_bodies = [
                        body for path, body in Fixture.requests[disabled_start:]
                        if path.startswith("/v1beta/models/") and ":streamGenerateContent" in path
                    ]
                    assert disabled_bodies, "Disabled-pair Antigravity session made no loopback request"
                    disabled_requests = "\n".join(disabled_bodies)
                    assert str(home / ".gemini/config/plugins/pair/skills/config/SKILL.md") not in disabled_requests, (
                        "Disabled Pair plugin skill still appeared in Antigravity request"
                    )
                    assert str(home / ".gemini/config/skills/foreman/SKILL.md") in disabled_requests, (
                        "Foreman skill missing when Pair plugin is disabled"
                    )
                finally:
                    run(["agy", "plugin", "enable", "pair"], agy_work, env)
            verified.append("Antigravity")
        status = "Headless entry discovery checks passed" if args.no_pty else "Entry discovery and legacy spellings passed"
        hosts = f" ({', '.join(verified)})" if verified else ""
        print(f"{status}{hosts}. Loopback only; no routing judgment evaluated.")
    finally:
        server.shutdown()
        server.server_close()


if __name__ == "__main__":
    main()
