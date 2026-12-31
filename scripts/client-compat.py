#!/usr/bin/env python3
"""Run a real release of Claude Code or the Codex CLI through Fusebox, against a synthetic provider.

    python3 scripts/client-compat.py --client codex --version 0.180.0 --fusebox target/debug/fusebox

The release named is downloaded from npm (its checksum verified) and has to say that it is that
version, both itself and in every request the provider gets. Everything else is invented: accounts,
keys, conversations and answers. The run happens in a network namespace without a way out, where
api.anthropic.com and chatgpt.com are scripts/client_compat_provider.py, so nothing is sent to a
provider and nothing is paid for. Linux x64 only.

A pass says these scenarios work with this release. It is evidence for a compatibility review, not
the review: this script never touches `reviewed` in .github/client-versions.json.

Exit status: 0 every scenario passed, 1 one failed, 2 the run could not be made.
"""
import argparse
import atexit
import base64
import concurrent.futures
import contextlib
import ctypes
import datetime
import fcntl
import hashlib
import http.client
import io
import json
import os
from pathlib import Path
import queue
import re
import signal
import socket
import struct
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import traceback
import urllib.request

sys.path.insert(0, str(Path(__file__).resolve().parent))
from client_compat_provider import HOSTS, Account, Answer, Provider, Refusal, offered  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent
REGISTRY = "https://registry.npmjs.org"
CLIENT_KEY = "fbx_synthetic_client_key"
# What the dashboard's "Limits in Claude Code" puts before the key (src/server.rs: GATEWAY_KEY_PREFIX).
GATEWAY_KEY = "eyJhbGciOiJub25lIiwidHlwIjoiSldUIn0.eyJhdWQiOiJjbGF1ZGUtZ2F0ZXdheSJ9."
# How long a client may take over one step, and how many scenarios run side by side.
TURN = 45
TOGETHER = 6


class Failed(Exception):
    """A scenario's expectation did not hold."""


class CannotRun(Exception):
    """The run could not be made: nothing is known about the release."""


def check(condition, message):
    if not condition:
        raise Failed(message)


# ------------------------------------------------------------------ the release under review

def manifest():
    clients = json.loads((ROOT / ".github/client-versions.json").read_text())["clients"]
    return {c["id"]: c for c in clients if c.get("artifact")}


def verify(data, integrity):
    """npm's `sha512-<base64>`; anything weaker is not a check."""
    kind, _, expected = (integrity or "").partition("-")
    if kind != "sha512" or base64.b64encode(hashlib.sha512(data).digest()).decode() != expected:
        raise CannotRun("the download does not match npm's sha512 checksum")


def unpack(data, folders, into):
    """The regular files under `folders` of an npm package, and nothing outside `into`."""
    with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as package:
        for member in package:
            name = member.name
            if not member.isfile() or ".." in name.split("/") or not any(name == f or name.startswith(f + "/") for f in folders):
                continue
            target = into / name
            target.parent.mkdir(parents=True, exist_ok=True)
            with target.open("wb") as out, package.extractfile(member) as source:
                while chunk := source.read(1 << 20):
                    out.write(chunk)
            target.chmod(0o755 if member.mode & 0o100 else 0o644)


def install(client, version, into):
    artifact = client["artifact"]
    name, tag = artifact["package"], artifact["version"].format(version=version)
    try:
        with urllib.request.urlopen(f"{REGISTRY}/{name}/{tag}", timeout=60) as reply:
            dist = json.load(reply)["dist"]
        if not dist["tarball"].startswith(REGISTRY + "/"):
            raise CannotRun(f"npm names a download outside its registry: {dist['tarball']}")
        with urllib.request.urlopen(dist["tarball"], timeout=600) as reply:
            data = reply.read()
    except (OSError, KeyError, ValueError) as error:
        raise CannotRun(f"{name} {tag} could not be downloaded: {error}") from error
    verify(data, dist.get("integrity"))
    unpack(data, artifact["files"], into)
    return into / artifact["binary"]


def said_version(binary, home):
    run = subprocess.run([binary, "--version"], env=plain_env(home), cwd=home, capture_output=True, text=True, timeout=60)
    found = re.search(r"\d+(\.\d+)+\S*", run.stdout)
    return found[0] if found else None


# ------------------------------------------------------------------ the closed room

def plain_env(home, **extra):
    """Nothing of the caller's environment: a key or a setting there must not reach a client."""
    return {"HOME": str(home), "PATH": "/usr/local/bin:/usr/bin:/bin", "LANG": "C.UTF-8", "TERM": "dumb",
            "TMPDIR": str(home / "tmp"), **extra}


def certificates(folder):
    """A throwaway CA, and a certificate of its own for the providers' names."""
    folder.mkdir()
    names = ",".join(f"DNS:{h}" for h in HOSTS)
    (folder / "leaf.ext").write_text(f"subjectAltName={names}\nbasicConstraints=critical,CA:FALSE\n"
                                     "keyUsage=critical,digitalSignature\nextendedKeyUsage=serverAuth\n")
    key = ["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes"]
    for command in (
        ["req", "-x509", *key, "-keyout", "ca.key", "-out", "ca.pem", "-days", "2", "-subj", "/CN=synthetic CA",
         "-addext", "keyUsage=critical,keyCertSign,cRLSign"],
        ["req", *key, "-keyout", "leaf.key", "-out", "leaf.csr", "-subj", "/CN=synthetic provider"],
        ["x509", "-req", "-in", "leaf.csr", "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial", "-out", "leaf.pem",
         "-days", "2", "-extfile", "leaf.ext"],
    ):
        subprocess.run(["openssl", *command], cwd=folder, check=True, capture_output=True)


def namespace():
    """The command that starts another without a network: as this user, or else through sudo."""
    for prefix in (["unshare", "--user", "--map-root-user", "--net", "--mount"], ["sudo", "-n", "unshare", "--net", "--mount"]):
        with contextlib.suppress(OSError):
            if subprocess.run([*prefix, "true"], capture_output=True).returncode == 0:
                return prefix
    raise CannotRun("no network namespace can be made here, and this never runs with a way out")


def close_room(work):
    """In the namespace: loopback up, the providers' names on it, no managed client settings."""
    with socket.socket(type=socket.SOCK_DGRAM) as probe:
        fcntl.ioctl(probe, 0x8914, struct.pack("16sh14x", b"lo", 0x1 | 0x40))  # SIOCSIFFLAGS: up, running
        # Sends nothing: it only asks for a route, to an address set aside for documentation.
        if probe.connect_ex(("192.0.2.1", 9)) == 0:
            raise CannotRun("this network namespace has a way out")
    libc = ctypes.CDLL(None, use_errno=True)

    def bind(source, target):
        if libc.mount(str(source).encode(), str(target).encode(), None, 4096, None):  # MS_BIND
            raise CannotRun(f"{target} could not be covered: {os.strerror(ctypes.get_errno())}")

    hosts, nothing = work / "hosts", work / "nothing"
    hosts.write_text("127.0.0.1 localhost\n" + "".join(f"127.0.0.1 {h}\n" for h in HOSTS))
    nothing.mkdir()
    bind(hosts, "/etc/hosts")
    # Clients leave sockets in /tmp, and look there for other sessions of this machine.
    for folder in ("/tmp", "/etc/claude-code", "/etc/codex"):
        if os.path.isdir(folder):
            bind(nothing, folder)
    for host in HOSTS:
        if socket.gethostbyname(host) != "127.0.0.1":
            raise CannotRun(f"{host} is not this machine in here")


class Process:
    """A child in a group of its own, its output read line by line."""

    def __init__(self, command, env, cwd, log, stdin=False):
        self.log = log.open("ab")
        self.child = subprocess.Popen([str(c) for c in command], env=env, cwd=cwd, stderr=self.log, stdout=subprocess.PIPE,
                                      stdin=subprocess.PIPE if stdin else subprocess.DEVNULL, start_new_session=True)
        self.lines, self.events = queue.Queue(), []
        self.reader = threading.Thread(target=self.read, daemon=True)
        self.reader.start()

    def read(self):
        for line in self.child.stdout:
            self.lines.put(line)
        self.lines.put(None)

    def send(self, value):
        self.child.stdin.write(json.dumps(value).encode() + b"\n")
        self.child.stdin.flush()

    def until(self, wanted, what, timeout=TURN):
        """Reads events until one is wanted. The end of the output comes as None."""
        deadline = time.monotonic() + timeout
        while True:
            try:
                line = self.lines.get(timeout=max(0, deadline - time.monotonic()))
            except queue.Empty:
                raise Failed(f"no {what} within {timeout} s; last events: {self.tail()}") from None
            event = None
            if line is not None:
                try:
                    event = json.loads(line)
                except ValueError:
                    continue
                self.events.append(event)
            if wanted(event):
                return event
            if event is None:
                raise Failed(f"the client ended without {what}; last events: {self.tail()}")

    def rest(self, timeout=TURN):
        self.until(lambda event: event is None, "end of the client's output", timeout)
        try:
            return self.child.wait(timeout=15)
        except subprocess.TimeoutExpired:
            raise Failed("the client closed its output but did not exit") from None

    def tail(self):
        return json.dumps([e for e in self.events if e.get("type") != "stream_event"][-4:])[:1500]

    def signal(self, number):
        with contextlib.suppress(ProcessLookupError):
            os.killpg(self.child.pid, number)

    def stop(self):
        self.signal(signal.SIGKILL)
        self.child.wait()
        self.log.close()


class Room:
    """One scenario: a Fusebox with two accounts of the client's provider, and a client's home."""

    def __init__(self, name, client, options, work, provider):
        self.client, self.version, self.binary = client, options["version"], options["binary"]
        self.provider, self.folder = provider, work / name
        self.home, self.project = self.folder / "home", self.folder / "project"
        for folder in (self.home / "tmp", self.project):
            folder.mkdir(parents=True)
        self.fusebox, self.options, self.running, self.desks = None, options, [], []
        kind = "claude" if client == "claude-code" else "codex"
        self.accounts = [Account(kind, owner, name) for owner in ("ada", "ben")]
        self.desk = None

    def start(self, script, restart=False):
        """A Fusebox that knows nothing yet or, for a restart, what the last one saved: which
        account a session is on, and which accounts are spent."""
        if self.fusebox:
            self.fusebox.signal(signal.SIGTERM)
            self.fusebox.rest()
        self.stop_fusebox()
        if not restart:
            self.auth = Path(tempfile.mkdtemp(prefix="auth-", dir=self.folder))
        expires = (datetime.datetime.now(datetime.timezone.utc) + datetime.timedelta(days=5)).strftime("%Y-%m-%dT%H:%M:%SZ")
        for account in self.accounts:
            path = self.auth / f"{account.provider}-{account.name}@example.test.json"
            path.write_text(json.dumps(account.auth_file(expires)))
            path.chmod(0o600)
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 0))
            self.port = probe.getsockname()[1]
        config = self.folder / "config.json"
        config.write_text(json.dumps({
            "host": "127.0.0.1", "port": self.port, "auth-dir": str(self.auth), "api-keys": [CLIENT_KEY],
            "usage": {"enabled": False},
            # The provider here can't read zstd; Rust tests cover compressed bodies.
            "codex-request-compression": False}))
        self.desk = self.provider.open(self.accounts, [CLIENT_KEY], script)
        self.desks.append(self.desk)
        home = self.folder / "fusebox-home"
        home.mkdir(exist_ok=True)
        env = plain_env(home, SSL_CERT_FILE=str(self.options["certificates"] / "ca.pem"))
        self.fusebox = Process([self.options["fusebox"], "--config", config], env, home, self.folder / "fusebox.log")
        for _ in range(200):
            if self.fusebox.child.poll() is not None:
                raise CannotRun(f"Fusebox did not start: {(self.folder / 'fusebox.log').read_text()[-1500:]}")
            with contextlib.suppress(OSError, http.client.HTTPException):
                if self.ask("GET", "/healthz")[0] == 200:
                    return
            time.sleep(0.05)
        raise CannotRun("Fusebox was not ready in time")

    def ask(self, method, path, body=None, headers=None):
        connection = http.client.HTTPConnection("127.0.0.1", self.port, timeout=30)
        try:
            connection.request(method, path, None if body is None else json.dumps(body), headers or {})
            reply = connection.getresponse()
            return reply.status, reply.read()
        finally:
            connection.close()

    def dropped_headers(self):
        """The names of headers this release sent that Fusebox does not pass on."""
        status, body = self.ask("GET", "/api/client-identities")
        return sorted({n for names in json.loads(body).get("dropped_headers", {}).values() for n in names}) if status == 200 else []

    def stop_fusebox(self):
        if self.fusebox:
            self.fusebox.stop()
            self.fusebox = None

    def close(self):
        """Leaves what the provider got and the client said beside the logs, for --keep."""
        for process in self.running:
            process.stop()
        self.stop_fusebox()
        (self.folder / "requests.json").write_text(json.dumps(self.record(), indent=1))
        (self.folder / "events.json").write_text(json.dumps([p.events for p in self.running], indent=1))

    def record(self):
        return [{"step": c.step, "main": c.main, "account": c.account.name, "transport": c.transport, "path": c.path, "answered": c.answered,
                 "problems": c.problems, "headers": c.headers, "body": c.body} for desk in self.desks for c in desk.calls]

    def run(self, command, env, stdin=False):
        process = Process([self.binary, *command], env, self.project, self.folder / "client.log", stdin)
        self.running.append(process)
        return process

    def calls(self, step, count=None):
        calls = self.desk.main(step)
        check(calls, f"no request of step {step} reached the provider")
        check(count in (None, len(calls)), f"step {step} took {len(calls)} provider requests, not {count}")
        return calls

    def problems(self):
        return [problem for desk in self.desks for problem in desk.problems()]

    def check_requests(self, transport):
        """Check each run of Fusebox, including the requests before a restart."""
        product = "claude-cli" if self.client == "claude-code" else "codex_exec"
        check(self.desks, "no provider saw this scenario")
        for desk in self.desks:
            calls = desk.main()
            agents = {c.headers.get("user-agent", "") for c in calls}
            wrong = [a for a in agents if not a.startswith(f"{product}/{self.version} ")]
            check(agents and not wrong, f"requests came as {sorted(agents)}, not as {product} {self.version}")
            # A refused socket turn may subsequently continue over HTTP.
            check(calls[0].transport == transport, f"the first request did not go over {transport}")
        check(not self.problems(), "provider rejected a request")


def said(call):
    return json.dumps(call.body.get("messages", call.body.get("input")))


def released(call, timeout=15):
    check(call.released.wait(timeout), "the provider's answer stayed open after the client had stopped")


def spent_after(limit, spent):
    """A script that refuses the first `limit` accounts a step reaches as out of quota."""
    seen = []

    def script(call):
        if call.account not in seen:
            seen.append(call.account)
        return spent(call) if seen.index(call.account) < limit else Answer(("text", "Moved on without a hitch."))
    return script


# ------------------------------------------------------------------ Claude Code

class ClaudeCode:
    client = "claude-code"
    transports = ("http",)

    def __init__(self, room, transport):
        self.room = room

    def env(self, gateway=False):
        room = self.room
        return plain_env(room.home, ANTHROPIC_BASE_URL=f"http://127.0.0.1:{room.port}",
                         ANTHROPIC_AUTH_TOKEN=(GATEWAY_KEY if gateway else "") + CLIENT_KEY,
                         CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1", DISABLE_AUTOUPDATER="1", CLAUDE_CODE_MAX_RETRIES="2")

    def begin(self, resume=None, gateway=False):
        command = ["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose",
                   "--include-partial-messages", "--model", "claude-sonnet-5-5", "--allowedTools", "Read,Bash(cat:*)"]
        return self.room.run(command + (["--resume", resume] if resume else []), self.env(gateway), stdin=True)

    def prompt(self, process, text):
        process.send({"type": "user", "message": {"role": "user", "content": [{"type": "text", "text": text}]}})

    def shown(self, process):
        """Waits until the client passes on the first piece of the answer's text."""
        process.until(lambda e: e and e.get("type") == "stream_event" and
                      e["event"].get("delta", {}).get("type") == "text_delta", "streamed text")

    def result(self, process):
        return process.until(lambda e: e and e.get("type") == "result", "result")

    def finish(self, process):
        process.child.stdin.close()
        return process.rest()

    def ask(self, text, want, resume=None):
        """One whole run of the client; returns its session."""
        process = self.begin(resume)
        self.prompt(process, text)
        result = self.result(process)
        check(not result.get("is_error") and want in (result.get("result") or ""), f"the client reported {json.dumps(result)[:600]}")
        check(self.finish(process) == 0, "the client exited with an error")
        return result["session_id"]

    def stream(self, text, want, gate):
        process = self.begin()
        self.prompt(process, text)
        self.shown(process)
        gate.set()
        check(self.result(process).get("result") == want, "the streamed answer arrived changed")
        self.finish(process)

    def interrupt(self, text):
        """Stops a turn as the SDK does, and says something else in the same process."""
        process = self.begin()
        self.prompt(process, text)
        self.shown(process)
        process.send({"type": "control_request", "request_id": "stop-1", "request": {"subtype": "interrupt"}})
        session = self.result(process)["session_id"]
        self.prompt(process, "[[step:after-interrupt]] Never mind that. Carry on.")
        result = self.result(process)
        check(not result.get("is_error"), f"the turn after the interruption failed: {json.dumps(result)[:600]}")
        self.finish(process)
        return session

    def kill(self, text):
        """The client dies mid-answer."""
        process = self.begin()
        self.prompt(process, text)
        session = process.until(lambda e: e and e.get("type") == "system" and e.get("session_id"), "session")["session_id"]
        self.shown(process)
        time.sleep(1)  # A session is written to disk in batches; a crash seldom beats the first.
        process.stop()
        return session

    def tools(self, call):
        return Answer(("thinking", "Both files matter."), ("text", "Reading both."),
                      ("tool", "Read", {"file_path": str(self.room.project / "first.txt")}),
                      ("tool", "Bash", {"command": "cat second.txt", "description": "Show the second file"}))

    @staticmethod
    def spent(call):
        reset = int(time.time()) + 7200
        prefix = "anthropic-ratelimit-unified"
        return Refusal(429, {"type": "error", "error": {"type": "rate_limit_error", "message": "This request would exceed your account's rate limit."}}, {
            f"{prefix}-status": "rejected", f"{prefix}-representative-claim": "five_hour", f"{prefix}-reset": reset,
            f"{prefix}-5h-status": "rejected", f"{prefix}-5h-utilization": "1.0", f"{prefix}-5h-reset": reset,
            f"{prefix}-7d-status": "allowed", f"{prefix}-7d-utilization": "0.4", f"{prefix}-7d-reset": reset + 86400,
            "retry-after": 7200})

    def refused(self, text):
        """No account is left: the client must say which limit it hit, not just fail."""
        process = self.begin(gateway=True)
        self.prompt(process, text)
        result = self.result(process)
        check(result.get("is_error") and "limit" in (result.get("result") or "").lower(),
              f"the client did not report a spent limit: {json.dumps(result)[:600]}")
        self.finish(process)
        return result["session_id"]


def claude_empty_text(cli, room):
    """An answer without a word leaves an empty text block in the history. Anthropic refuses
    those, so Fusebox takes them out: from what the client resends, and from this release's own
    request with such a history put in, streamed, whole and when counting tokens."""
    room.start(lambda call: Answer(("text", "")) if call.step == "wordless" else Answer(("text", "Here is an answer.")))
    process = cli.begin()
    cli.prompt(process, "[[step:wordless]] Say nothing at all.")
    session = cli.result(process)["session_id"]
    cli.finish(process)
    cli.ask("[[step:worded]] Now say something.", "Here is an answer.", resume=session)
    sent = room.calls("worded")[-1]
    headers = {k: v for k, v in sent.headers.items() if k in ("user-agent", "anthropic-beta", "anthropic-version", "x-app", "content-type")
               or k.startswith("x-stainless-")}
    headers["authorization"] = f"Bearer {CLIENT_KEY}"
    tool = {"type": "tool_use", "id": "toolu_synthetic", "name": "Read", "input": {"file_path": "", "text": ""}}
    history = [
        {"role": "user", "content": "[[step:history]] Hello."},
        {"role": "assistant", "content": [{"type": "text", "text": ""}]},
        {"role": "user", "content": [{"type": "text", "text": ""}, {"type": "text", "text": " \n"}, {"type": "text", "text": "Look."}]},
        {"role": "assistant", "content": [{"type": "text", "text": ""}, tool]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": tool["id"], "content": "done"}]},
    ]
    cleaned = [history[0], {"role": "user", "content": history[2]["content"][1:]}, {"role": "assistant", "content": [tool]}, history[4]]
    whole = {**sent.body, "messages": history}
    whole.pop("metadata", None)
    counted = {k: whole[k] for k in ("model", "messages", "tools", "system") if k in whole}
    for path, body in (("/v1/messages?beta=true", {**whole, "stream": True}), ("/v1/messages?beta=true", {**whole, "stream": False}),
                       ("/v1/messages/count_tokens?beta=true", counted)):
        before = len(room.desk.calls)
        status, reply = room.ask("POST", path, body, headers)
        check(status == 200, f"{path} with an empty text block in its history: {status} {reply[:300]!r}")
        got = [c.body["messages"] for c in room.desk.calls[before:] if c.step == "history"]
        check(got == [cleaned], f"{path}: the provider got {json.dumps(got)[:800]}")


# ------------------------------------------------------------------ Codex

class Codex:
    client = "codex"
    transports = ("http", "websocket")

    def __init__(self, room, transport):
        self.room, self.transport = room, transport

    def begin(self, text, resume=None):
        room, home = self.room, self.room.home / ".codex"
        home.mkdir(exist_ok=True)
        # As the dashboard sets it up, with the WebSocket transport for half the runs.
        (home / "config.toml").write_text(f'''model = "gpt-6.1-sol"
model_provider = "fusebox"
check_for_update_on_startup = false

[model_providers.fusebox]
name = "Fusebox"
base_url = "http://127.0.0.1:{room.port}/v1"
wire_api = "responses"
env_key = "FUSEBOX_KEY"
supports_websockets = {str(self.transport == "websocket").lower()}
request_max_retries = 1
stream_max_retries = 1

[analytics]
enabled = false
''')
        # The namespace is the sandbox: no network, and only commands the synthetic provider asks for.
        options = ["--json", "--skip-git-repo-check", "--dangerously-bypass-approvals-and-sandbox"]
        command = ["exec", *(["resume", *options, resume] if resume else options), text]
        return room.run(command, plain_env(room.home, FUSEBOX_KEY=CLIENT_KEY, CODEX_HOME=str(home)))

    def session(self, process):
        return process.until(lambda e: e and e.get("type") == "thread.started", "thread")["thread_id"]

    def said(self, process):
        return [e["item"].get("text", "") for e in process.events if e.get("type") == "item.completed" and e["item"].get("type") == "agent_message"]

    def ask(self, text, want, resume=None):
        process = self.begin(text, resume)
        session = self.session(process)
        status = process.rest()
        check(status == 0 and want in "\n".join(self.said(process)), f"the client ended with {status} after {process.tail()}")
        return session

    def stream(self, text, want, gate):
        """`codex exec` prints whole messages only, so the provider can't wait for a shown piece."""
        gate.set()
        process = self.begin(text)
        check(process.rest() == 0 and self.said(process) == [want], f"the streamed answer arrived changed: {process.tail()}")

    def stopped(self, text, number):
        process = self.begin(text)
        session = self.session(process)
        deadline = time.monotonic() + TURN
        while not any(c.started.is_set() for c in self.room.desk.main()):
            check(time.monotonic() < deadline, f"the turn never reached the provider: {process.tail()}")
            time.sleep(0.05)
        time.sleep(0.5)  # The piece sent is still on its way through.
        process.signal(number)
        process.rest()
        return session

    def interrupt(self, text):
        session = self.stopped(text, signal.SIGINT)
        self.ask("[[step:after-interrupt]] Never mind that. Carry on.", "Carrying on.", resume=session)
        return session

    def kill(self, text):
        return self.stopped(text, signal.SIGKILL)

    def tools(self, call):
        """Asks through whichever command tool this release offers for the model."""
        tools = offered(call.body)
        for name, build in (("exec_command", lambda c: {"cmd": c}), ("shell_command", lambda c: {"command": c}),
                            ("shell", lambda c: {"command": ["bash", "-lc", c]})):
            if name in tools:
                space = tools[name]["namespace"]
                return Answer(("thinking", "Both files matter."), ("text", "Reading both."),
                              ("tool", name, build("cat first.txt"), space), ("tool", name, build("cat second.txt"), space))
        if tools.get("exec", {}).get("type") == "custom":
            code = 'for (const f of ["first.txt", "second.txt"]) { text(await tools.exec_command({ cmd: `cat ${f}` })); }'
            return Answer(("thinking", "Both files matter."), ("text", "Reading both."), ("tool", "exec", code, tools["exec"]["namespace"]))
        raise Failed(f"this release offers no command tool this check knows: {sorted(map(str, tools))}")

    @staticmethod
    def spent(call):
        reset = int(time.time()) + 7200
        return Refusal(429, {"error": {"type": "usage_limit_reached", "message": "The usage limit has been reached", "plan_type": "plus",
                                       "resets_at": reset, "resets_in_seconds": 7200}},
                       {"x-codex-primary-used-percent": "100", "x-codex-primary-window-minutes": "300", "x-codex-primary-reset-at": reset})

    def refused(self, text):
        process = self.begin(text)
        session = self.session(process)
        status = process.rest()
        errors = " ".join(json.dumps(e) for e in process.events if e.get("type") in ("error", "turn.failed"))
        check(status != 0 and "usage limit" in errors.lower(), f"the client did not report a spent limit: {status} {process.tail()}")
        return session


# ------------------------------------------------------------------ scenarios for both

def streaming(cli, room):
    """An answer reaches the client piece by piece and whole."""
    gate, want = threading.Event(), "The quick brown fox — jumps over the lazy dog. ✓"
    room.start(lambda call: Answer(("thinking", "A pangram will do."), ("text", want), gate=gate))
    cli.stream("[[step:stream]] Say a pangram.", want, gate)
    room.calls("stream", 1)


def tool_calls(cli, room):
    """Tools run on the client, and their results go back with the calls they answer."""
    for name in ("first", "second"):
        (room.project / f"{name}.txt").write_text(f"synthetic contents of the {name} file\n")

    def script(call):
        return Answer(("text", "Both files are read.")) if call.results() else cli.tools(call)
    room.start(script)
    session = cli.ask("[[step:tools]] Read first.txt and second.txt.", "Both files are read.")
    results = "\n".join(room.calls("tools", 2)[-1].results())
    for name in ("first", "second"):
        check(f"synthetic contents of the {name} file" in results, f"the {name} file's contents did not come back: {results[:400]}")
    cli.ask("[[step:tools-again]] Read them once more.", "Both files are read.", resume=session)
    check("synthetic contents of the first file" in said(room.calls("tools-again", 2)[0]), "the resumed session lost its tool results")


def interruption(cli, room):
    """Stopping a turn lets go of the provider, and the session goes on after it."""
    room.start(lambda call: Answer(("text", "This is going to be a very long story."), hang=True) if call.step == "long" else Answer(("text", "Carrying on.")))
    cli.interrupt("[[step:long]] Tell me a long story.")
    released(room.calls("long", 1)[0])
    check("[[step:long]]" in said(room.calls("after-interrupt", 1)[0]), "the interrupted turn is missing from the history")


def resumption(cli, room):
    """A session whose client died mid-answer goes on in a new process, through a restarted Fusebox."""
    def script(call):
        return Answer(("text", "Half an answ…"), hang=True) if call.step == "dies" else Answer(("thinking", "Recalling."), ("text", "Still here."))
    room.start(script)
    session = cli.kill("[[step:dies]] Start something.")
    released(room.calls("dies", 1)[0])
    cli.ask("[[step:back]] Are you there?", "Still here.", resume=session)
    account = room.calls("back", 1)[0].account
    cli.ask("[[step:again]] And now?", "Still here.", resume=session)
    call = room.calls("again", 1)[0]
    check(call.account is account, "the resumed session changed account without a reason")
    check(all(f"[[step:{step}]]" in said(call) for step in ("dies", "back")), "the resumed session lost its history")
    room.start(script, restart=True)
    cli.ask("[[step:restarted]] Still there?", "Still here.", resume=session)
    call = room.calls("restarted", 1)[0]
    check("[[step:back]]" in said(call), "the session lost its history with the restart")
    check(call.account is account, "the session changed account with the restart")


def account_switch(cli, room):
    """An account runs out during a session: the turn moves to the other, which keeps the session."""
    room.start(lambda call: Answer(("thinking", "Easy."), ("text", "All good.")))
    session = cli.ask("[[step:before]] Hello.", "All good.")
    first = room.calls("before", 1)[0].account
    room.desk.script = spent_after(1, cli.spent)
    cli.ask("[[step:switch]] Go on.", "Moved on without a hitch.", resume=session)
    refused, answered = room.calls("switch", 2)
    check(refused.account is first and answered.account is not first, "the turn did not go from the spent account to the other")
    check("[[step:before]]" in said(answered), "the new account did not get the conversation")
    cli.ask("[[step:stays]] Once more.", "Moved on without a hitch.", resume=session)
    check(room.calls("stays", 1)[0].account is answered.account, "the session did not stay on the account it moved to")


def quota_exhausted(cli, room):
    """No account has quota left: each is asked once, the client says so, and the session
    goes on when there is quota again."""
    room.start(spent_after(2, cli.spent))
    session = cli.refused("[[step:dry]] Hello?")
    accounts = [c.account.name for c in room.calls("dry")]
    check(sorted(accounts) == ["ada", "ben"], f"spent accounts were asked again: {accounts}")
    room.start(lambda call: Answer(("text", "Quota is back.")))
    cli.ask("[[step:refilled]] And now?", "Quota is back.", resume=session)


SHARED = (streaming, tool_calls, interruption, resumption, account_switch, quota_exhausted)
CLIENTS = {ClaudeCode.client: (ClaudeCode, (*SHARED, claude_empty_text)), Codex.client: (Codex, SHARED)}


def attempt(kind, scenario, transport, name, options, work, provider):
    """One scenario, with a Fusebox and a client's home of its own."""
    room, started, error, dropped = Room(re.sub(r"\W+", "-", name).strip("-"), kind.client, options, work, provider), time.monotonic(), None, []
    try:
        scenario(kind(room, transport), room)
        room.check_requests(transport)
        dropped = room.dropped_headers()
    except Failed as failure:
        error = "; ".join(filter(None, [str(failure), *room.problems()]))
    except Exception:  # noqa: BLE001 - a fault in one scenario must not hide the others
        error = traceback.format_exc(limit=-3)
    finally:
        room.close()
    print(f"{'FAIL' if error else 'pass'}  {name}" + (f"\n      {error}" if error else ""), flush=True)
    return {"name": name, "passed": error is None, "seconds": round(time.monotonic() - started, 1), **({"error": error} if error else {})}, dropped


def inside(work):
    """In the namespace: every scenario, a few at a time."""
    if "SUDO_UID" in os.environ:  # Whoever asked has to be able to clean up after this.
        atexit.register(subprocess.run, ["chown", "-R", f"{os.environ['SUDO_UID']}:{os.environ['SUDO_GID']}", str(work)])
    options = json.loads((work / "options.json").read_text())
    options["certificates"] = work / "certificates"
    close_room(work)
    # Even --version executes the new release. Keep it in the same isolated
    # environment as the scenarios and reject a mismatch before starting any.
    found = said_version(options["binary"], work / "client")
    if found != options["version"]:
        error = f"the binary under test says it is {found}, not {options['version']}"
        (work / "results.json").write_text(json.dumps({"error": error}))
        return
    run_scenarios(work, options)


def run_scenarios(work, options):
    provider = Provider(options["certificates"] / "leaf.pem", options["certificates"] / "leaf.key")
    kind, scenarios = CLIENTS[options["client"]]
    with concurrent.futures.ThreadPoolExecutor(TOGETHER) as pool:
        running = []
        for transport in kind.transports:
            for scenario in scenarios:
                name = scenario.__name__.removeprefix("claude_").replace("_", "-") + (f" ({transport})" if len(kind.transports) > 1 else "")
                if (options["only"] or "") in name:
                    running.append(pool.submit(attempt, kind, scenario, transport, name, options, work / "rooms", provider))
        done = [r.result() for r in running]
    provider.close()
    if provider.server.errors:
        raise CannotRun(f"the synthetic provider had a fault: {provider.server.errors}")
    (work / "results.json").write_text(json.dumps({"scenarios": [result for result, _ in done],
                                                   "dropped_headers": sorted({n for _, names in done for n in names})}))


def review(client, version, args):
    """Runs one release; the report says what is known about it, which may be nothing."""
    report = {"client": client["id"], "version": version, "status": "not_run", "scenarios": [], "dropped_headers": [],
              **({"only": args.only} if args.only else {})}
    # /tmp is covered during the run, so nothing it needs can be in there.
    base = Path(tempfile.gettempdir()).resolve()
    try:
        with tempfile.TemporaryDirectory(prefix="client-compat-", dir="/var/tmp" if base.is_relative_to("/tmp") else base) as directory:
            work = (args.keep / client["id"] if args.keep else Path(directory)).resolve()
            (work / "client/tmp").mkdir(parents=True)
            fusebox = args.fusebox.resolve()
            if not fusebox.is_file():
                raise CannotRun(f"no Fusebox binary at {fusebox}")
            room = namespace()
            binary = args.binary.resolve() if args.binary else install(client, version, work / "client")
            if any(path.is_relative_to("/tmp") for path in (work, fusebox, binary)):
                raise CannotRun("the binaries and --keep must be outside /tmp, which is covered during the run")
            certificates(work / "certificates")
            (work / "options.json").write_text(json.dumps({"client": client["id"], "version": version, "binary": str(binary),
                                                           "fusebox": str(fusebox), "only": args.only}))
            print(f"{client['name']} {version} through {fusebox}", flush=True)
            run = subprocess.run([*room, sys.executable, "-I", __file__, "--inside", str(work)], env=plain_env(work / "client"), timeout=600)
            if run.returncode or not (work / "results.json").exists():
                raise CannotRun("the run stopped before its end; see the output above")
            report.update(json.loads((work / "results.json").read_text()))
            if not report["scenarios"]:
                raise CannotRun(report.get("error", "no scenario ran"))
            # A cleanup problem prevents a pass, but cannot undo a failure we saw.
            if any(not s["passed"] for s in report["scenarios"]):
                report["status"] = "failed"
        if report["status"] != "failed":
            report["status"] = "passed"
    except (CannotRun, OSError, subprocess.SubprocessError) as error:
        report["error"] = str(error)
        what = "cleanup failed" if report["scenarios"] else "could not be run"
        print(f"{client['name']} {version} {what}: {error}", flush=True)
    passed = sum(s["passed"] for s in report["scenarios"])
    print(f"{client['name']} {version}: {report['status'].replace('_', ' ')}, {passed} of {len(report['scenarios'])} scenarios")
    if report["dropped_headers"]:
        print("headers it sends that Fusebox does not pass on: " + ", ".join(report["dropped_headers"]))
    return report


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    which = parser.add_mutually_exclusive_group(required=True)
    which.add_argument("--client", choices=sorted(CLIENTS))
    which.add_argument("--targets", help="what client_versions.py --targets printed: every release under review")
    which.add_argument("--inside", type=Path, help=argparse.SUPPRESS)
    parser.add_argument("--version", help="with --client, the release to run; the bundled identity's when left out")
    parser.add_argument("--fusebox", type=Path, default=ROOT / "target/debug/fusebox", help="the Fusebox binary to run it through")
    parser.add_argument("--binary", type=Path, help="with --client, use this client binary instead of downloading the release")
    parser.add_argument("--only", help="run only the scenarios whose name contains this")
    parser.add_argument("--report", type=Path, help="write a report per client in this folder, for client_versions.py --native-results")
    parser.add_argument("--keep", type=Path, help="keep each run in this folder: logs, sessions, and the requests the provider got")
    args = parser.parse_args(argv)
    if args.inside:
        inside(args.inside)
        return 0
    if args.targets is not None and (args.version or args.binary):
        parser.error("--version and --binary go with --client")
    clients = manifest()
    try:
        targets = json.loads(args.targets) if args.targets is not None else [{"client": args.client, "version": args.version or clients[args.client]["version"]}]
        targets = [(clients[t["client"]], t["version"]) for t in targets]
    except (ValueError, KeyError, TypeError) as error:
        parser.error(f"--targets can't be read: {error!r}")
    if not targets:
        print("no release to run")
        return 2
    for _, version in targets:
        if not re.fullmatch(r"\d+(\.\d+)+", version):
            parser.error(f"not a release: {version}")
    reports = [review(client, version, args) for client, version in targets]
    if args.report:
        args.report.mkdir(parents=True, exist_ok=True)
        for report in reports:
            (args.report / f"{report['client']}.json").write_text(json.dumps(report, indent=2) + "\n")
    statuses = {report["status"] for report in reports}
    return 1 if "failed" in statuses else 0 if statuses == {"passed"} else 2


if __name__ == "__main__":
    sys.exit(main())
