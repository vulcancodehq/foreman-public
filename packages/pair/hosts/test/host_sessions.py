"""Reusable loopback fixture and real-host terminal harness."""

import contextlib
import codecs
import fcntl
import http.server
import json
import os
from pathlib import Path
import pty
import pwd
import re
import select
import signal
import struct
import subprocess
import sys
import termios
import time
import urllib.parse


ROOT = Path(__file__).resolve().parent.parent
ANSWER = "Installation fixture completed."
FAKE_KEY = "fixture-not-a-real-key"
AGY_PAIR_SKILLS = [
    "config",
    "design",
    "implement",
    "land",
    "result",
    "review",
    "status",
    "status-qa",
]


def real_user_home():
    return Path(pwd.getpwuid(os.getuid()).pw_dir).resolve()


def assert_disposable_home(home):
    resolved = Path(home).resolve()
    assert resolved != real_user_home(), f"Refusing to mutate real user home: {resolved}"
    env_home = os.environ.get("HOME")
    if env_home:
        assert resolved != Path(env_home).resolve(), f"Refusing to mutate current HOME: {resolved}"
    return resolved


class Fixture(http.server.BaseHTTPRequestHandler):
    requests = []
    log_path = None
    token = None
    pair_skill = None
    home = None

    def log_message(self, *_args):
        pass

    def do_GET(self):
        if self.log_path and self.path != "/health":
            with open(self.log_path, "a", encoding="utf8") as log:
                log.write(json.dumps({"path": self.path, "method": "GET"}) + "\n")
        if self.path != "/health":
            self.send_error(404)
            return
        data = json.dumps({"token": self.token}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        self.requests.append((self.path, body.decode()))
        if self.log_path:
            with open(self.log_path, "a", encoding="utf8") as log:
                log.write(json.dumps({"path": self.path, "body": json.loads(body)}) + "\n")
        if self.path.startswith("/v1beta/models/") and ":streamGenerateContent" in self.path:
            payload = {
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [{"text": ANSWER}],
                    },
                    "finishReason": "STOP",
                    "index": 0,
                }],
                "usageMetadata": {
                    "promptTokenCount": 100,
                    "candidatesTokenCount": 5,
                    "totalTokenCount": 105,
                },
            }
            chunk = f"data: {json.dumps(payload)}\n\n".encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(chunk)))
            self.end_headers()
            self.wfile.write(chunk)
            return
        if self.path != "/v1/responses":
            self.send_response(404)
            self.end_headers()
            return
        request = json.loads(body)
        pair_skill = self.pair_skill
        if self.home and not pair_skill:
            pair_skill = next(self.home.glob(
                ".codex/plugins/cache/vulcancode-local/pair/*/skills/config/SKILL.md"), None)
        if pair_skill and any(x.get("type") == "function_call_output" for x in request.get("input", [])):
            answer = "PAIR_CONFIG_COMPLETE"
        elif pair_skill and request.get("tools") and "Use the pair:config skill" in body.decode():
            alias = re.search(r"`([^`]+)` = `" + re.escape(str(pair_skill.parent.parent)) + "`", body.decode())
            assert alias and f"(file: {alias[1]}/config/SKILL.md)" in body.decode(), "Pair skill missing from request"
            tool = next((t for t in request.get("tools", []) if t.get("type") == "function"), None)
            assert tool, "No callable shell tool in Codex request"
            command = "pair config show --json"
            schema = tool.get("parameters", {})
            properties = schema.get("properties", {})
            key = next((key for key in ("command", "cmd") if key in properties), None)
            assert key, f"Shell command parameter missing: {schema}"
            arguments = {key: command}
            for required in schema.get("required", []):
                if required not in arguments:
                    arguments[required] = "." if required == "workdir" else ""
            item = {"type": "function_call", "id": "call_fixture", "call_id": "call_fixture",
                    "name": tool["name"], "arguments": json.dumps(arguments), "status": "completed"}
            self._stream([item], 0)
            return
        else:
            answer = ANSWER
        message = {
            "type": "message", "id": "msg_fixture", "role": "assistant",
            "status": "completed",
            "content": [{"type": "output_text", "text": answer, "annotations": []}],
        }
        events = [
            {"type": "response.created", "response": {
                "id": "resp_fixture", "status": "in_progress", "output": []}},
            {"type": "response.output_item.added", "output_index": 0,
             "item": {**message, "status": "in_progress", "content": []}},
            {"type": "response.content_part.added", "output_index": 0,
             "item_id": message["id"], "content_index": 0,
             "part": {"type": "output_text", "text": "", "annotations": []}},
            {"type": "response.output_text.delta", "output_index": 0,
             "item_id": message["id"], "content_index": 0, "delta": answer},
            {"type": "response.output_item.done", "output_index": 0, "item": message},
            {"type": "response.completed", "response": {
                "id": "resp_fixture", "status": "completed", "output": [message],
                "usage": {"input_tokens": 100, "output_tokens": 5, "total_tokens": 105}}},
        ]
        self._write_events(events)

    def _stream(self, items, output_tokens):
        events = [{"type": "response.created", "response": {
            "id": "resp_fixture", "status": "in_progress", "output": []}}]
        for index, item in enumerate(items):
            events.append({"type": "response.output_item.added", "output_index": index,
                           "item": {**item, "status": "in_progress"}})
            events.append({"type": "response.output_item.done", "output_index": index, "item": item})
        events.append({"type": "response.completed", "response": {
            "id": "resp_fixture", "status": "completed", "output": items,
            "usage": {"input_tokens": 100, "output_tokens": output_tokens,
                      "total_tokens": 100 + output_tokens}}})
        self._write_events(events)

    def _write_events(self, events):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for event in events:
            self.wfile.write((f"event: {event['type']}\ndata: {json.dumps(event)}\n\n").encode())


def run(args, cwd, env=None):
    result = subprocess.run(args, cwd=cwd, env=env, text=True,
                            capture_output=True, timeout=60)
    if result.returncode:
        raise RuntimeError(f"{args[0]} failed: {result.stdout}\n{result.stderr}")
    return result.stdout


def wait_for(predicate, label, timeout=30):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if predicate():
            return
        time.sleep(0.05)
    raise AssertionError(f"Timed out: {label}")


class Terminal:
    def __init__(self, args, cwd, env, transcript=None, on_start=None):
        self.master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
        self.process = subprocess.Popen(args, cwd=cwd, env=env, stdin=slave,
                                        stdout=slave, stderr=slave, start_new_session=True)
        if on_start:
            on_start(self.process)
        os.close(slave)
        self.output = ""
        self.full_output = ""
        self.transcript = transcript
        self.decoder = codecs.getincrementaldecoder("utf-8")(errors="replace")

    def read(self):
        if select.select([self.master], [], [], 0.1)[0]:
            try:
                data = self.decoder.decode(os.read(self.master, 65536))
            except OSError:
                data = ""
            self.output += data
            self.full_output += data

    def text(self):
        # Strip escapes over the whole buffer: terminal escape sequences can span reads.
        data = re.sub(r"\x1b\[[0-9;]+[GH]", " ", self.output)
        data = re.sub(r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)", "", data)
        return re.sub(r"\x1b\[[0-?]*[ -/]*[@-~]", "", data)

    def expect(self, pattern, timeout=30):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            self.read()
            match = re.search(pattern, re.sub(r"\s+", " ", self.text()))
            if match:
                self.output = ""
                time.sleep(0.3)
                return match.group(0)
            if self.process.poll() is not None:
                break
        raise AssertionError(f"Terminal did not show {pattern!r}: {self.text()[-4000:]}")

    def send(self, text):
        os.write(self.master, text.encode())

    def command(self, text, timeout=30):
        self.send(text)
        # Drain rendering and wait until the TUI consumes text before Enter;
        # otherwise its paste detector can interpret Enter as a pasted newline.
        # Incremental TUI redraws (e.g. Codex ratatui) can clear placeholder
        # text mid-burst and reposition the cursor before echoing the rest.
        compact = re.sub(r"\s+", "", text)
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            self.read()
            normalized = re.sub(r"\s+", " ", self.text())
            matched = text in normalized or (
                len(compact) >= 8 and compact in re.sub(r"\s+", "", normalized)
            )
            if matched:
                self.output = ""
                time.sleep(0.3)
                self.send("\r")
                return
            if self.process.poll() is not None:
                break
        raise AssertionError(f"Terminal did not echo {text!r}: {self.text()[-4000:]}")

    def close(self):
        try:
            self.send("\x03")
            self.read()
            self.send("\x03")
            deadline = time.monotonic() + 5
            while self.process.poll() is None and time.monotonic() < deadline:
                # Shutdown can render more than a PTY buffer; keep draining it.
                self.read()
        except OSError:
            pass
        finally:
            if self.process.poll() is None:
                os.killpg(self.process.pid, signal.SIGKILL)
            else:
                # The host can leave helper children in its process group.
                # The leader PID cannot be reused until wait() reaps it.
                try:
                    os.killpg(self.process.pid, signal.SIGTERM)
                except ProcessLookupError:
                    pass
            self.process.wait()
            os.close(self.master)
            if self.transcript:
                self.transcript.parent.mkdir(parents=True, exist_ok=True)
                self.transcript.write_text(self.full_output)


def _walk_regular_files(root_dir):
    files = []
    for current, dirs, names in os.walk(root_dir, followlinks=False):
        current_path = Path(current)
        for name in dirs:
            entry = current_path / name
            assert not entry.is_symlink(), f"Unexpected symlink directory: {entry}"
        for name in names:
            entry = current_path / name
            assert not entry.is_symlink(), f"Unexpected symlink file: {entry}"
            assert entry.is_file(), f"Unexpected non-regular file: {entry}"
            files.append(entry.relative_to(root_dir).as_posix())
    return sorted(files)


def installed_files(host, release, task_home):
    if host == "agy":
        receipt = json.loads((release / "release.json").read_text())
        manifest = json.loads((release / "agy/plugins/pair/plugin.json").read_text())
        assert manifest["name"] == "pair", manifest
        assert manifest["version"] == receipt["components"]["pair"]["version"], manifest
        installed = task_home / ".gemini/config/plugins/pair"
        assert installed.is_dir() and not installed.is_symlink(), installed
        assert installed.resolve() != (release / "agy/plugins/pair").resolve(), installed
        config_path = task_home / ".gemini/config/config.json"
        if config_path.exists():
            config = json.loads(config_path.read_text())
            assert config.get("plugins", {}).get("pair", {}).get("enabled") is not False, config
        prefix = "agy/plugins/pair/"
        expected = sorted(
            path[len(prefix):] for path in receipt["files"] if path.startswith(prefix)
        )
        assert expected, "Release contains no agy Pair plugin files"
        actual = _walk_regular_files(installed)
        assert actual == expected, f"Installed agy file set mismatch: {actual} != {expected}"
        for rel in expected:
            assert (installed / rel).read_bytes() == (release / prefix / rel).read_bytes(), rel
        assert not (installed / "bin").exists(), f"Unexpected legacy bin/ in {installed}"
        return
    catalog_path = (".agents/plugins/marketplace.json" if host == "codex"
                    else ".claude-plugin/marketplace.json")
    catalog = json.loads((release / host / catalog_path).read_text())
    if host == "codex":
        assert str(release / host) in (task_home / ".codex/config.toml").read_text()
    else:
        plugins = json.loads((task_home / ".claude/plugins/installed_plugins.json").read_text())
        catalogs = json.loads((task_home / ".claude/plugins/known_marketplaces.json").read_text())
        assert Path(catalogs["vulcancode-local"]["source"]["path"]).resolve() == (release / host).resolve()
    for plugin in catalog["plugins"]:
        name = plugin["name"]
        selector = f"{name}@{catalog['name']}"
        if host == "codex":
            manifest = json.loads((release / host / "plugins" / name / ".codex-plugin/plugin.json").read_text())
            installed = task_home / ".codex/plugins/cache" / catalog["name"] / name / manifest["version"]
            assert f'[plugins."{selector}"]\nenabled = true' in (task_home / ".codex/config.toml").read_text()
        else:
            installed = Path(next(p for p in plugins["plugins"][selector] if p["scope"] == "user")["installPath"])
            settings = json.loads((task_home / ".claude/settings.json").read_text())
            assert settings["enabledPlugins"][selector] is True
        prefix = f"{host}/plugins/{name}/"
        for path in json.loads((release / "release.json").read_text())["files"]:
            if path.startswith(prefix):
                assert (installed / path[len(prefix):]).read_bytes() == (release / path).read_bytes(), path


CODEX_PROMPTS = [(r"1\. Trust and continue", "\r")]
CLAUDE_PROMPTS = [
    ("Choose the text style", "\r"),
    ("Detected a custom API key", "\x1b[A\r"),
    ("Security notes", "\r"),
    ("Yes, I trust this folder", "\x1b[B\r"),
]
CODEX_ARGS = ["codex", "--no-alt-screen", "-c", "check_for_update_on_startup=false"]


def answer_prompts(terminal, prompts, ready):
    remaining = list(prompts)
    while True:
        shown = terminal.expect("|".join([pattern for pattern, _ in remaining] + [ready]))
        for index, (pattern, answer) in enumerate(remaining):
            if re.search(pattern, shown):
                terminal.send(answer)
                remaining.pop(index)
                break
        else:
            if re.search(ready, shown):
                return


@contextlib.contextmanager
def codex_terminal(task_home, env, transcript=None, on_start=None):
    with contextlib.closing(Terminal(CODEX_ARGS, task_home, env, transcript, on_start)) as terminal:
        answer_prompts(terminal, CODEX_PROMPTS, "fixture default")
        yield terminal


def codex_session(task_home, env, transcript=None, on_start=None):
    with codex_terminal(task_home, env, transcript, on_start) as terminal:
        terminal.command("Reply with the fixture message.")
        terminal.expect(re.escape(ANSWER))


def claude_session(task_home, env, lab, stage, transcript=None, on_start=None):
    debug = lab / f"claude-{stage}.log"
    launch_env = {**env, "ANTHROPIC_API_KEY": FAKE_KEY}
    with contextlib.closing(Terminal(["claude", "--debug-file", str(debug)], task_home,
                                     launch_env, transcript, on_start)) as terminal:
        answer_prompts(terminal, CLAUDE_PROMPTS, r"for shortcuts|shift\+tab to cycle")
        terminal.send("/pair:config")
        terminal.expect(r"pair:\s*config\s+\(pair\)", timeout=20)
    return debug.read_text()


def agy_session(task_home, env, endpoint, prompt="Reply with the fixture message.", model="gemini-4-neon", cwd=None):
    parsed = urllib.parse.urlparse(endpoint)
    assert parsed.scheme == "http" and parsed.hostname in ("127.0.0.1", "localhost", "::1") and parsed.port, (
        f"Refusing non-loopback Antigravity endpoint: {endpoint!r}"
    )
    launch_env = {
        **env,
        "AGY_CLI_DISABLE_AUTO_UPDATE": "1",
        "AGY_CLI_FORCE_FILE_TOKEN_STORAGE": "1",
        "HTTP_PROXY": "http://127.0.0.1:1",
        "HTTPS_PROXY": "http://127.0.0.1:1",
        "NO_PROXY": "127.0.0.1,localhost,::1",
        "GEMINI_API_KEY": FAKE_KEY,
        "GOOGLE_GEMINI_BASE_URL": endpoint,
    }
    result = subprocess.run(
        [
            "agy",
            "--input-format", "stream-json",
            "--output-format", "stream-json",
            "--model", model,
            "--settings", '{"modelProvider":"gemini","enableTerminalSandbox":false}',
        ],
        input=json.dumps({"event": "user", "message": {"content": prompt}}) + "\n",
        cwd=task_home if cwd is None else cwd,
        env=launch_env,
        text=True,
        capture_output=True,
        timeout=30,
    )
    if result.returncode != 0:
        raise RuntimeError(f"agy failed ({result.returncode}): {result.stdout}\n{result.stderr}")
    events = [json.loads(line) for line in result.stdout.splitlines() if line.strip()]
    error_events = [e for e in events if e.get("event") == "error"]
    assert not error_events, f"Unexpected agy error event(s): {error_events}"
    init_event = next((e for e in events if e.get("event") == "init"), None)
    assert init_event and isinstance(init_event.get("conversation_id"), str) and init_event["conversation_id"], events
    result_events = [e for e in events if e.get("event") == "result"]
    assert len(result_events) == 1 and isinstance(result_events[0].get("result"), dict), events
    outcome = result_events[0]["result"]
    assert outcome.get("status") == "SUCCESS" and not outcome.get("error"), outcome
    assert ANSWER in outcome.get("response", ""), outcome
    return outcome


def fixture_main():
    run_dir = Path(sys.argv[2])
    Fixture.token = (run_dir / "state/token").read_text()
    Fixture.log_path = run_dir / "state/fixture-requests.jsonl"
    Fixture.home = run_dir / "scratch/home"
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Fixture)
    (run_dir / "state/port").write_text(str(server.server_port))
    server.serve_forever()


if __name__ == "__main__" and len(sys.argv) > 2 and sys.argv[1] == "fixture":
    fixture_main()
