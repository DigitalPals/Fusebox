"""The synthetic Anthropic and ChatGPT that scripts/client-compat.py puts behind Fusebox.

It answers on TLS as api.anthropic.com and chatgpt.com, inside a network namespace where
those names are this machine. Accounts, tokens, conversations and answers are invented.
It keeps the rules a real provider refuses a request over (empty text, unanswered tool
calls, another account's identity, a leaked client key), so a client release that sends
something Fusebox passes on wrongly fails here.
"""
import base64
import hashlib
import http.server
import json
import re
import select
import socket
import ssl
import struct
import sys
import threading
import time
import uuid

HOSTS = ("api.anthropic.com", "chatgpt.com")
STEP = re.compile(r"\[\[step:([a-z0-9-]+)\]\]")
WAIT = 30
SIGNED = "synthetic-signature-"
SEALED = "synthetic-reasoning-"


class Account:
    """A subscription that does not exist."""

    def __init__(self, provider, name, room="room"):
        self.provider, self.name = provider, name
        self.token = f"synthetic-{provider}-{room}-{name}"
        self.id = str(uuid.uuid5(uuid.NAMESPACE_DNS, f"{self.token}.example.test"))

    def auth_file(self, expires):
        owner = "account_uuid" if self.provider == "claude" else "account_id"
        return {"type": self.provider, "email": f"{self.name}@example.test", "access_token": self.token,
                "refresh_token": f"synthetic-refresh-{self.name}", "expired": expires, owner: self.id}


class Answer:
    """What the provider says: blocks of ("thinking", text), ("text", text) or
    ("tool", name, input[, namespace]). `gate` holds the answer after its first piece until the client
    has shown it; `hang` never finishes; `cut` drops the connection there."""

    def __init__(self, *blocks, gate=None, hang=False, cut=False):
        self.blocks, self.gate, self.hang, self.cut = blocks, gate, hang, cut


class Refusal:
    def __init__(self, status, body, headers=None):
        self.status, self.body, self.headers = status, body, headers or {}


class Hangup(Exception):
    """The connection ends here."""


class Call:
    """One inference request as the provider received it."""

    def __init__(self, provider, transport, path, headers, body, account):
        self.provider, self.transport, self.path = provider, transport, path
        self.headers, self.body, self.account = headers, body, account
        self.started = threading.Event()
        self.released = threading.Event()
        self.problems = []
        self.answered = None
        steps = STEP.findall("\n".join(user_texts(provider, body)))
        self.step = steps[-1] if steps else None
        # Titles, topics and other side questions go without tools.
        self.main = bool(self.step and offered(body)) and not path.split("?")[0].endswith("/count_tokens")

    def results(self):
        """Tool results since the last thing the person said."""
        return tool_results(self.provider, self.body)


# ------------------------------------------------------------------ reading requests

def blocks_of(content):
    if isinstance(content, str):
        return [{"type": "text", "text": content}]
    return [b for b in content or [] if isinstance(b, dict)]


def offered(body):
    """The tools a request offers, by name, each with the namespace it is in. Newer Codex
    releases put them in the input, grouped."""
    found = {}
    groups = [body.get("tools") or []]
    groups += [i.get("tools") or [] for i in body.get("input") or [] if isinstance(i, dict) and i.get("type") == "additional_tools"]
    for tool in (t for group in groups for t in group):
        space = tool.get("name") if tool.get("type") == "namespace" else None
        for one in tool.get("tools") or [] if space else [tool]:
            found.setdefault(one.get("name") or one.get("type"), {**one, "namespace": space})
    return found


def user_texts(provider, body):
    items = body.get("messages" if provider == "claude" else "input") or []
    if isinstance(items, str):
        return [items]
    return [b.get("text") or "" for item in items if isinstance(item, dict) and item.get("role") == "user"
            for b in blocks_of(item.get("content")) if b.get("type") in ("text", "input_text")]


def text_of(value):
    if isinstance(value, str):
        return value
    if isinstance(value, list):
        return "\n".join(text_of(v) for v in value)
    if isinstance(value, dict):
        return text_of(value.get("text", value.get("content", "")))
    return ""


def tool_results(provider, body):
    found = []
    for item in reversed(body.get("messages" if provider == "claude" else "input") or []):
        if provider == "claude":
            blocks = blocks_of(item.get("content"))
            results = [text_of(b.get("content")) for b in blocks if b.get("type") == "tool_result"]
            if item.get("role") == "user" and not results and STEP.search(text_of(blocks)):
                break
            found[:0] = results
        elif str(item.get("type", "")).endswith("_call_output"):
            found.insert(0, text_of(item.get("output")))
        elif item.get("role") == "user" and STEP.search(text_of(item.get("content"))):
            break
    return found


def claude_problems(body, count_tokens=False):
    """What api.anthropic.com would refuse in this body."""
    problems, open_calls = [], []
    messages = body.get("messages")
    if not isinstance(messages, list) or not messages:
        return ["messages: at least one message is required"]
    system = body.get("system") or []
    markers = sum("cache_control" in b for b in blocks_of(system))
    problems += ["system: text content blocks must be non-empty" for b in blocks_of(system) if b.get("text") == ""]
    if messages[0].get("role") != "user":
        problems.append("messages.0: the first message must be the user's")
    for i, message in enumerate(messages):
        content, last = message.get("content"), i == len(messages) - 1
        if content in ("", [], None) and not (last and message.get("role") == "assistant"):
            problems.append(f"messages.{i}: all messages must have non-empty content")
        blocks = blocks_of(content)
        markers += sum("cache_control" in b for b in blocks)
        answered = [b.get("tool_use_id") for b in blocks if b.get("type") == "tool_result"]
        if open_calls and message.get("role") != "system":
            missing = [c for c in open_calls if c not in answered]
            if missing:
                problems.append(f"messages.{i}: tool_use without a tool_result right after: {missing}")
        for extra in [a for a in answered if a not in open_calls]:
            problems.append(f"messages.{i}: tool_result for an unknown tool_use {extra}")
        if message.get("role") != "system":
            open_calls = [b.get("id") for b in blocks if b.get("type") == "tool_use"]
        for j, block in enumerate(blocks):
            if block.get("type") == "text" and block.get("text") == "" and content != "":
                problems.append(f"messages.{i}.content.{j}: text content blocks must be non-empty")
            if block.get("type") == "thinking" and block.get("signature") != sign(block.get("thinking", "")):
                problems.append(f"messages.{i}.content.{j}: invalid signature in thinking block")
    if open_calls:
        problems.append(f"the last tool_use has no tool_result: {open_calls}")
    if markers > 4:
        problems.append(f"a maximum of 4 blocks with cache_control may be provided, found {markers}")
    if count_tokens:
        problems += [f"{key}: Extra inputs are not permitted" for key in ("metadata", "max_tokens", "stream") if key in body]
    elif not isinstance(body.get("max_tokens"), int):
        problems.append("max_tokens: Field required")
    return problems


def codex_problems(body, websocket=False):
    """What ChatGPT's Codex backend would refuse. A continuation comes with what it continues."""
    problems, calls = [], {}
    items = body.get("input")
    if not isinstance(items, list):
        return ["input: must be a list"]
    if body.get("previous_response_id") is not None:
        problems.append(f"previous_response_id {body['previous_response_id']!r} is not known on this connection")
    if body.get("store") is not False:
        problems.append("store must be set to false")
    if not websocket and body.get("stream") is not True:
        problems.append("stream must be set to true")
    if "max_output_tokens" in body:
        problems.append("unsupported parameter: max_output_tokens")
    for i, item in enumerate(items):
        kind = str(item.get("type", "message"))
        if kind in ("function_call", "custom_tool_call"):
            calls[item.get("call_id")] = i
        elif kind in ("function_call_output", "custom_tool_call_output"):
            if calls.pop(item.get("call_id"), None) is None:
                problems.append(f"input.{i}: no tool call found for output {item.get('call_id')}")
        elif kind == "reasoning" and not str(item.get("encrypted_content") or "").startswith(SEALED):
            problems.append(f"input.{i}: the encrypted reasoning could not be verified")
    problems += [f"input.{i}: no tool output found for call {call}" for call, i in calls.items()]
    return problems


def identity_problems(call, secrets):
    """The request must be the chosen account's, and carry nothing of the client's own access."""
    account, headers, problems = call.account, call.headers, []
    whole = json.dumps([headers, call.body])
    problems += ["the client's Fusebox key reached the provider" for secret in secrets if secret in whole]
    if call.provider == "claude":
        if "oauth-2025-04-20" not in headers.get("anthropic-beta", ""):
            problems.append("a subscription request without the OAuth beta")
        if not call.path.split("?")[0].endswith("/count_tokens"):
            try:
                user = json.loads(call.body["metadata"]["user_id"])
            except (KeyError, TypeError, ValueError):
                user = {}
            if user.get("account_uuid") != account.id:
                problems.append(f"metadata.user_id names account {user.get('account_uuid')}, not the one signed in")
            if user.get("session_id") != headers.get("x-claude-code-session-id"):
                problems.append("the session in metadata.user_id differs from the session header")
    elif headers.get("chatgpt-account-id") != account.id:
        problems.append(f"chatgpt-account-id is {headers.get('chatgpt-account-id')}, not the one signed in")
    return problems


def sign(text):
    return SIGNED + hashlib.sha256(text.encode()).hexdigest()[:24]


# ------------------------------------------------------------------ writing answers

def pieces(text, count=4):
    size = max(1, -(-len(text) // count))
    return [text[i:i + size] for i in range(0, len(text), size)]


def claude_events(answer, model):
    """(event, first piece of text?) in the order Anthropic streams them."""
    usage = {"input_tokens": 12, "output_tokens": 1, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0,
             "cache_creation": {"ephemeral_5m_input_tokens": 0, "ephemeral_1h_input_tokens": 0}}
    message = {"id": f"msg_{uuid.uuid4().hex}", "type": "message", "role": "assistant", "model": model, "content": [],
               "stop_reason": None, "stop_sequence": None, "usage": usage}
    yield {"type": "message_start", "message": message}, False
    yield {"type": "ping"}, False
    for index, (kind, *rest) in enumerate(answer.blocks):
        if kind == "tool":
            start = {"type": "tool_use", "id": f"toolu_{uuid.uuid4().hex[:24]}", "name": rest[0], "input": {}}
            deltas = [{"type": "input_json_delta", "partial_json": p} for p in ["", *pieces(json.dumps(rest[1]))]]
        elif kind == "thinking":
            start = {"type": "thinking", "thinking": "", "signature": ""}
            deltas = [{"type": "thinking_delta", "thinking": p} for p in pieces(rest[0])]
            deltas.append({"type": "signature_delta", "signature": sign(rest[0])})
        else:
            start = {"type": "text", "text": ""}
            deltas = [{"type": "text_delta", "text": p} for p in pieces(rest[0])]
        yield {"type": "content_block_start", "index": index, "content_block": start}, False
        for n, delta in enumerate(deltas):
            yield {"type": "content_block_delta", "index": index, "delta": delta}, kind == "text" and n == 0
        yield {"type": "content_block_stop", "index": index}, False
    stop = "tool_use" if any(b[0] == "tool" for b in answer.blocks) else "end_turn"
    yield {"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": None}, "usage": {"output_tokens": 9}}, False
    yield {"type": "message_stop"}, False


def claude_message(answer, model):
    """The same answer to a request that did not ask for a stream."""
    content = []
    for kind, *rest in answer.blocks:
        if kind == "tool":
            content.append({"type": "tool_use", "id": f"toolu_{uuid.uuid4().hex[:24]}", "name": rest[0], "input": rest[1]})
        elif kind == "thinking":
            content.append({"type": "thinking", "thinking": rest[0], "signature": sign(rest[0])})
        else:
            content.append({"type": "text", "text": rest[0]})
    stop = "tool_use" if any(b[0] == "tool" for b in answer.blocks) else "end_turn"
    return {"id": f"msg_{uuid.uuid4().hex}", "type": "message", "role": "assistant", "model": model, "content": content,
            "stop_reason": stop, "stop_sequence": None, "usage": {"input_tokens": 12, "output_tokens": 9}}


def codex_events(answer, model):
    response = {"id": f"resp_{uuid.uuid4().hex}", "object": "response", "created_at": int(time.time()), "model": model,
                "status": "in_progress", "output": []}
    yield {"type": "response.created", "response": response}, False
    output = []
    for index, (kind, *rest) in enumerate(answer.blocks):
        at = {"output_index": index}
        if kind == "tool":
            item = {"id": f"fc_{uuid.uuid4().hex}", "call_id": f"call_{uuid.uuid4().hex[:24]}", "name": rest[0], "status": "completed"}
            if rest[2:] and rest[2]:
                item["namespace"] = rest[2]
            custom = isinstance(rest[1], str)
            payload = rest[1] if custom else json.dumps(rest[1])
            field, name = ("input", "custom_tool_call_input") if custom else ("arguments", "function_call_arguments")
            item = {"type": "custom_tool_call" if custom else "function_call", **item, field: payload}
            at["item_id"] = item["id"]
            yield {"type": "response.output_item.added", **at, "item": {**item, "status": "in_progress", field: ""}}, False
            for piece in pieces(payload):
                yield {"type": f"response.{name}.delta", **at, "delta": piece}, False
            yield {"type": f"response.{name}.done", **at, field: payload}, False
        elif kind == "thinking":
            item = {"type": "reasoning", "id": f"rs_{uuid.uuid4().hex}", "summary": [{"type": "summary_text", "text": rest[0]}],
                    "encrypted_content": SEALED + uuid.uuid4().hex}
            at.update(item_id=item["id"], summary_index=0)
            yield {"type": "response.output_item.added", "output_index": index, "item": {**item, "summary": []}}, False
            yield {"type": "response.reasoning_summary_part.added", **at, "part": {"type": "summary_text", "text": ""}}, False
            for piece in pieces(rest[0]):
                yield {"type": "response.reasoning_summary_text.delta", **at, "delta": piece}, False
            yield {"type": "response.reasoning_summary_text.done", **at, "text": rest[0]}, False
        else:
            part = {"type": "output_text", "text": rest[0], "annotations": []}
            item = {"type": "message", "id": f"msg_{uuid.uuid4().hex}", "role": "assistant", "status": "completed", "content": [part]}
            at.update(item_id=item["id"], content_index=0)
            yield {"type": "response.output_item.added", "output_index": index, "item": {**item, "status": "in_progress", "content": []}}, False
            yield {"type": "response.content_part.added", **at, "part": {**part, "text": ""}}, False
            for n, piece in enumerate(pieces(rest[0])):
                yield {"type": "response.output_text.delta", **at, "delta": piece}, n == 0
            yield {"type": "response.output_text.done", **at, "text": rest[0]}, False
            yield {"type": "response.content_part.done", **at, "part": part}, False
        output.append(item)
        yield {"type": "response.output_item.done", "output_index": index, "item": item}, False
    usage = {"input_tokens": 12, "input_tokens_details": {"cached_tokens": 0}, "output_tokens": 9,
             "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": 21}
    yield {"type": "response.completed", "response": {**response, "status": "completed", "output": output, "usage": usage}}, False


# ------------------------------------------------------------------ the server

class Desk:
    """What one scenario's accounts see. `script(call)` answers each main request."""

    def __init__(self, accounts, secrets, script):
        self.accounts, self.secrets, self.script = accounts, tuple(secrets), script
        self.lock, self.calls = threading.Lock(), []

    def main(self, step=None):
        with self.lock:
            return [c for c in self.calls if c.main and step in (None, c.step)]

    def problems(self):
        with self.lock:
            return [f"{c.step or c.path}: {p}" for c in self.calls for p in c.problems]

    def receive(self, call):
        """Checks and records one request; returns what to answer."""
        count = call.path.split("?")[0].endswith("/count_tokens")
        call.problems = identity_problems(call, self.secrets) + (
            claude_problems(call.body, count) if call.provider == "claude"
            else codex_problems(call.body, call.transport == "websocket"))
        with self.lock:
            self.calls.append(call)
        if call.problems:
            message = "; ".join(call.problems)
            return Refusal(400, {"type": "error", "error": {"type": "invalid_request_error", "message": message}})
        if call.main:
            answer = self.script(call)
        elif (call.body.get("output_config") or {}).get("format"):
            answer = Answer(("text", '{"title":"Synthetic check"}'))
        else:
            answer = Answer(("text", "ok"))
        call.answered = "refused" if isinstance(answer, Refusal) else "answered"
        return answer


class Provider:
    """The server. A token leads to its account, and that to the desk that has it now."""

    def __init__(self, certificate, key, address=("127.0.0.1", 443)):
        self.tls = ssl.create_default_context(ssl.Purpose.CLIENT_AUTH)
        self.tls.load_cert_chain(certificate, key)
        self.tls.set_alpn_protocols(["http/1.1"])
        self.desks = {}
        self.server = Server(address, type("BoundHandler", (Handler,), {"provider": self}), bind_and_activate=False)
        self.server.server_bind()
        self.server.server_activate()
        threading.Thread(target=self.server.serve_forever, args=(0.05,), daemon=True).start()

    def open(self, accounts, secrets, script):
        desk = Desk(accounts, secrets, script)
        self.desks.update({account.token: (desk, account) for account in accounts})
        return desk

    def close(self):
        self.server.shutdown()
        self.server.server_close()


class Server(http.server.ThreadingHTTPServer):
    daemon_threads = True
    request_queue_size = 128
    allow_reuse_address = True

    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        self.errors = []

    def handle_error(self, request, client_address):
        # A connection that ends early is part of the check; anything else is a fault in it.
        error = sys.exc_info()[1]
        if not isinstance(error, OSError):
            self.errors.append(repr(error))


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    provider = None

    def setup(self):
        self.request.settimeout(WAIT)
        self.request.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self.request = self.provider.tls.wrap_socket(self.request, server_side=True)
        super().setup()

    def handle(self):
        try:
            super().handle()
        except (OSError, Hangup):
            self.close_connection = True

    def finish(self):
        try:
            super().finish()
            self.request.close()
        except OSError:
            pass

    def log_message(self, *_):
        pass

    def lower_headers(self):
        return {name.lower(): value for name, value in self.headers.items()}

    def reply(self, status, body, headers=None):
        data = json.dumps(body).encode()
        self.send_response(status)
        for name, value in {"content-type": "application/json", "content-length": str(len(data)), **(headers or {})}.items():
            self.send_header(name, str(value))
        self.end_headers()
        self.wfile.write(data)

    def signed_in(self, provider):
        """The desk and account the request's token belongs to."""
        token = (self.headers.get("authorization") or "").removeprefix("Bearer ").strip()
        desk, account = self.provider.desks.get(token, (None, None))
        if account and account.provider == provider:
            return desk, account
        self.reply(401, {"error": {"type": "authentication_error", "message": "not one of this check's accounts"}})
        return None, None

    def do_GET(self):
        path = self.path.split("?")[0]
        if path == "/backend-api/codex/responses" and (self.headers.get("upgrade") or "").lower() == "websocket":
            self.websocket()
        else:
            # Quota, profile and model reads: no opinion.
            self.reply(404, {"error": {"message": "not part of this check"}})

    def do_POST(self):
        length = int(self.headers.get("content-length") or 0)
        raw = self.rfile.read(length)
        path = self.path.split("?")[0]
        provider = {"/v1/messages": "claude", "/v1/messages/count_tokens": "claude", "/backend-api/codex/responses": "codex"}.get(path)
        if provider is None:
            return self.reply(404, {"error": {"message": "not part of this check"}})
        desk, account = self.signed_in(provider)
        if not desk:
            return None
        call = Call(provider, "http", self.path, self.lower_headers(), json.loads(raw), account)
        answer = desk.receive(call)
        if isinstance(answer, Refusal):
            return self.reply(answer.status, answer.body, answer.headers)
        if path.endswith("/count_tokens"):
            return self.reply(200, {"input_tokens": 12})
        model = call.body.get("model")
        if not call.body.get("stream"):
            return self.reply(200, claude_message(answer, model))
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("transfer-encoding", "chunked")
        self.end_headers()

        def send(event):
            data = f"event: {event['type']}\ndata: {json.dumps(event)}\n\n".encode()
            self.wfile.write(f"{len(data):x}\r\n".encode() + data + b"\r\n")
            self.wfile.flush()

        events = claude_events if provider == "claude" else codex_events
        self.play(call, answer, events(answer, model), send)
        self.wfile.write(b"0\r\n\r\n")

    def play(self, call, answer, events, send):
        for event, shown in events:
            try:
                send(event)
            except OSError:
                call.released.set()
                raise
            if not shown:
                continue
            call.started.set()
            if answer.cut:
                raise Hangup
            if answer.hang:
                self.until_gone(call)
            if answer.gate and not answer.gate.wait(WAIT):
                call.problems.append("the client had not shown the first piece of a streamed answer")
                raise Hangup

    def until_gone(self, call):
        """Holds an unfinished answer until the other side lets go of it."""
        deadline = time.monotonic() + WAIT
        while time.monotonic() < deadline:
            if self.request.pending() or select.select([self.request], [], [], 0.05)[0]:
                try:
                    gone = not self.request.recv(1) if call.transport == "http" else self.read_frame() is None
                except (OSError, Hangup):
                    gone = True
                if gone:
                    call.released.set()
                    raise Hangup
        raise Hangup

    # ---------------------------------------------------------------- WebSocket

    def websocket(self):
        desk, account = self.signed_in("codex")
        if not desk:
            return
        key = self.headers["sec-websocket-key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
        self.send_response(101)
        self.send_header("upgrade", "websocket")
        self.send_header("connection", "Upgrade")
        self.send_header("sec-websocket-accept", base64.b64encode(hashlib.sha1(key.encode()).digest()).decode())
        self.end_headers()
        self.close_connection = True
        self.request.settimeout(None)
        # What each answer on this socket followed from, so a turn can send only what is new.
        headers, known = self.lower_headers(), {}
        while (text := self.read_frame()) is not None:
            body = json.loads(text)
            if body.pop("type", None) != "response.create":
                continue
            if body.get("previous_response_id") in known:
                body["input"] = known[body.pop("previous_response_id")] + body["input"]
            call = Call("codex", "websocket", self.path, headers, body, account)
            if body.get("generate") is False:
                # Codex opens a turn's socket ahead of time; that asks for no answer.
                call.main, answer = False, Answer()
            else:
                answer = desk.receive(call)
            if isinstance(answer, Refusal):
                self.write_frame(json.dumps({"type": "error", "status": answer.status, "status_code": answer.status,
                                             "error": answer.body["error"], "headers": answer.headers}))
                continue

            def send(event):
                if event["type"] == "response.completed":
                    known[event["response"]["id"]] = body["input"] + event["response"]["output"]
                self.write_frame(json.dumps(event))

            self.play(call, answer, codex_events(answer, body.get("model")), send)

    def exactly(self, count):
        data = self.rfile.read(count)
        if len(data) < count:
            raise Hangup
        return data

    def read_frame(self):
        """The next text message, or None when the socket closes."""
        message = b""
        while True:
            first, second = self.exactly(2)
            size = second & 0x7F
            if size == 126:
                size = struct.unpack(">H", self.exactly(2))[0]
            elif size == 127:
                size = struct.unpack(">Q", self.exactly(8))[0]
            mask = self.exactly(4) if second & 0x80 else b"\0\0\0\0"
            data = self.exactly(size)
            if any(mask):
                data = (int.from_bytes(data, "big") ^ int.from_bytes((mask * (size // 4 + 1))[:size], "big")).to_bytes(size, "big")
            opcode = first & 0x0F
            if opcode == 8:
                return None
            if opcode == 9:
                self.write_frame(data, 0x8A)
            elif opcode in (0, 1, 2):
                message += data
                if first & 0x80:
                    return message.decode()

    def write_frame(self, data, head=0x81):
        data = data.encode() if isinstance(data, str) else data
        size = len(data)
        length = bytes([size]) if size < 126 else b"\x7e" + struct.pack(">H", size) if size < 65536 else b"\x7f" + struct.pack(">Q", size)
        self.wfile.write(bytes([head]) + length + data)
        self.wfile.flush()
