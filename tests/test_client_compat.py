"""What makes a native run evidence: the right release, nothing real, and a provider that is strict.
The scenarios themselves need the clients: scripts/client-compat.py runs those."""

import base64
import contextlib
import hashlib
import importlib.util
import io
import json
from pathlib import Path
import re
import sys
import tarfile
import tempfile
import unittest
from unittest import mock


ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("client_compat", ROOT / "scripts/client-compat.py")
compat = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(compat)
provider = sys.modules["client_compat_provider"]
TOOL = {"type": "tool_use", "id": "t1", "name": "Read", "input": {"text": ""}}
RESULT = {"type": "tool_result", "tool_use_id": "t1", "content": "ok"}


def text(value):
    return {"type": "text", "text": value}


def claude(*messages, **fields):
    turns = [{"role": role, "content": content} for role, content in messages]
    return provider.claude_problems({"max_tokens": 1, "messages": turns, **fields})


def codex(*items, websocket=False, **fields):
    return provider.codex_problems({"store": False, "stream": True, "input": list(items), **fields}, websocket)


class ReleaseUnderReview(unittest.TestCase):
    def run_main(self, *args, says="1.2.3 (Claude Code)", results=None, version="1.2.3"):
        """Fake the namespace and scenarios. Check the real order and version gate."""
        with tempfile.TemporaryDirectory(dir=ROOT) as folder:
            folder = Path(folder)
            client = folder / "claude"
            client.write_text(f"#!/bin/sh\necho '{says}'\n")
            client.chmod(0o755)

            real = compat.subprocess.run

            closed = mock.Mock()

            def run(command, **kwargs):
                if "--inside" not in command:
                    self.assertTrue(closed.called, "the release must not run outside the isolated environment")
                    return real(command, **kwargs)
                with mock.patch.object(compat, "close_room", closed), mock.patch.object(compat, "run_scenarios", scenarios):
                    compat.inside(Path(command[-1]))
                return mock.Mock(returncode=0)

            def scenarios(work, options):
                if results is not None:
                    (work / "results.json").write_text(json.dumps(results))

            with mock.patch.object(compat, "namespace", return_value=[]), mock.patch.object(compat, "certificates"), \
                    mock.patch.object(compat.subprocess, "run", run), \
                    mock.patch.object(compat.tempfile, "gettempdir", return_value=str(folder)), \
                    contextlib.redirect_stdout(io.StringIO()):
                status = compat.main(["--client", "claude-code", "--version", version, "--binary", str(client),
                                      "--fusebox", str(client), "--report", str(folder / "out"), *args])
            return status, json.loads((folder / "out/claude-code.json").read_text())

    def test_a_restart_does_not_hide_earlier_request_problems(self):
        with tempfile.TemporaryDirectory() as folder:
            room = compat.Room("restart", "codex", {"version": "1.2.3", "binary": "codex"}, Path(folder), None)
            for _ in range(2):
                desk = provider.Desk([], [], None)
                desk.calls.append(mock.Mock(main=True, step="turn", headers={"user-agent": "codex_exec/1.2.3 cli"},
                                            transport="websocket", problems=[]))
                room.desks.append(desk)
            room.desk = room.desks[-1]
            room.check_requests("websocket")
            early = room.desks[0].calls[0]
            early.problems = ["unexpected header"]
            with self.assertRaisesRegex(compat.Failed, "provider rejected"):
                room.check_requests("websocket")
            early.problems = []
            early.transport = "http"
            with self.assertRaisesRegex(compat.Failed, "websocket"):
                room.check_requests("websocket")
            early.transport = "websocket"
            early.headers["user-agent"] = "codex_exec/1.2.2 cli"
            with self.assertRaisesRegex(compat.Failed, "1.2.2"):
                room.check_requests("websocket")

    def test_another_release_than_the_one_named_is_never_reported_on(self):
        status, report = self.run_main(says="1.2.4 (Claude Code)", results={"scenarios": [{"name": "a", "passed": True}]})
        self.assertEqual((status, report["status"], report["scenarios"]), (2, "not_run", []))
        self.assertIn("says it is 1.2.4, not 1.2.3", report["error"])

    def test_a_run_passes_only_when_every_scenario_did(self):
        good, bad = {"name": "a", "passed": True}, {"name": "b", "passed": False, "error": "x"}
        for scenarios, wanted in [([good], (0, "passed")), ([good, bad], (1, "failed")), ([], (2, "not_run"))]:
            status, report = self.run_main(results={"scenarios": scenarios, "dropped_headers": ["x-new"]})
            self.assertEqual((status, report["status"]), wanted)
            self.assertEqual(report["version"], "1.2.3")
        # A run that ended without results says nothing about the release.
        self.assertEqual(self.run_main()[1]["status"], "not_run")
        # And a partial one says that it was.
        self.assertEqual(self.run_main("--only", "a", results={"scenarios": [good]})[1]["only"], "a")

    def test_cleanup_failure_does_not_count_as_a_pass(self):
        cleanup = tempfile.TemporaryDirectory.__exit__

        def fail(directory, *args):
            cleanup(directory, *args)
            if Path(directory.name).name.startswith("client-compat-"):
                raise PermissionError("could not clean up")

        good = {"name": "a", "passed": True}
        bad = {"name": "b", "passed": False, "error": "lost session"}
        with mock.patch.object(tempfile.TemporaryDirectory, "__exit__", fail):
            for scenarios, expected in [([good], (2, "not_run")), ([good, bad], (1, "failed"))]:
                status, report = self.run_main(results={"scenarios": scenarios})
                self.assertEqual((status, report["status"]), expected)
                self.assertEqual(report["scenarios"], scenarios)
                self.assertIn("clean up", report["error"])

    def test_only_releases_of_known_clients_are_run(self):
        for targets in ('[{"client":"codex","version":"1.0.0-alpha.1"}]', '[{"client":"grok-build","version":"1.0.0"}]', "{", '[{"client":"codex"}]'):
            with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
                compat.main(["--targets", targets])
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(compat.main(["--targets", "[]"]), 2)

    def test_every_client_it_can_run_has_an_artifact_and_the_other_way_round(self):
        clients = compat.manifest()
        self.assertEqual(clients.keys(), compat.CLIENTS.keys())
        for client in clients.values():
            artifact = client["artifact"]
            self.assertIn("9.8.7", artifact["version"].format(version="9.8.7"))
            self.assertTrue(any(artifact["binary"].startswith(f) for f in artifact["files"]))

    def test_downloads_are_checked_and_unpacked_in_their_own_folder(self):
        digest = base64.b64encode(hashlib.sha512(b"data").digest()).decode()
        compat.verify(b"data", f"sha512-{digest}")
        for integrity in (f"sha512-{digest[:-4]}AAA=", f"sha256-{digest}", "", None):
            with self.assertRaises(compat.CannotRun):
                compat.verify(b"data", integrity)
        archive = io.BytesIO()
        with tarfile.open(fileobj=archive, mode="w:gz") as package:
            for name, kind in [("package/bin/tool", tarfile.REGTYPE), ("package/bin/../../escaped", tarfile.REGTYPE),
                               ("package/binary", tarfile.REGTYPE), ("package/bin/link", tarfile.SYMTYPE), ("/package/bin/root", tarfile.REGTYPE)]:
                member = tarfile.TarInfo(name)
                member.type, member.linkname, member.mode, member.size = kind, "/etc/passwd", 0o755, 0 if kind == tarfile.SYMTYPE else 2
                package.addfile(member, io.BytesIO(b"ok"))
        with tempfile.TemporaryDirectory() as folder:
            into = Path(folder) / "into"
            compat.unpack(archive.getvalue(), ["package/bin"], into)
            self.assertEqual([str(p.relative_to(folder)) for p in Path(folder).rglob("*") if not p.is_dir()], ["into/package/bin/tool"])
            self.assertTrue((into / "package/bin/tool").stat().st_mode & 0o100)

    def test_clients_get_nothing_of_the_callers_environment(self):
        with mock.patch.dict("os.environ", {"ANTHROPIC_API_KEY": "real", "GITHUB_TOKEN": "real", "HTTPS_PROXY": "real"}):
            self.assertNotIn("real", compat.plain_env(Path("/home/none"), A="b").values())

    def test_the_gateway_key_is_the_one_fusebox_reads(self):
        source = (ROOT / "src/server.rs").read_text()
        self.assertEqual(re.search(r'GATEWAY_KEY_PREFIX: &str = "([^"]+)"', source)[1], compat.GATEWAY_KEY)


class StrictProvider(unittest.TestCase):
    def test_histories_anthropic_takes(self):
        thinking = {"type": "thinking", "thinking": "plan", "signature": provider.sign("plan")}
        self.assertEqual(claude(("user", "hi"), ("system", "note"), ("assistant", [thinking, text(" "), TOOL]), ("user", [RESULT])), [])
        self.assertEqual(claude(("user", "hi"), ("user", [text("again")])), [])

    def test_histories_anthropic_refuses(self):
        marked = {**text("x"), "cache_control": {"type": "ephemeral"}}
        for problems, wanted in [
                (claude(("user", "hi"), ("assistant", [text("")]), ("user", "x")), "messages.1.content.0: text content blocks must be non-empty"),
                (claude(("user", "hi"), system=[text("")]), "system: text"),
                (claude(("user", [])), "non-empty content"),
                (claude(("assistant", "hi")), "first message"),
                (claude(("user", "hi"), ("assistant", [TOOL]), ("user", "x")), "without a tool_result"),
                (claude(("user", "hi"), ("assistant", [TOOL])), "has no tool_result"),
                (claude(("user", [RESULT])), "unknown tool_use"),
                (claude(("user", "hi"), ("assistant", [{"type": "thinking", "thinking": "edited", "signature": provider.sign("plan")}])), "invalid signature"),
                (claude(("user", [marked] * 5)), "maximum of 4"),
                (provider.claude_problems({"messages": [{"role": "user", "content": "x"}], "metadata": {}}, True), "metadata"),
                (provider.claude_problems({"messages": []}), "at least one message")]:
            self.assertEqual(len(problems), 1, problems)
            self.assertIn(wanted, problems[0])

    def test_histories_codex_takes_and_refuses(self):
        call, output = {"type": "function_call", "call_id": "c1"}, {"type": "function_call_output", "call_id": "c1"}
        sealed = {"type": "reasoning", "encrypted_content": provider.SEALED + "1"}
        self.assertEqual(codex(sealed, call, output), [])
        self.assertEqual(codex(call, output, websocket=True, stream=False), [])
        for problems, wanted in [
                (codex(call), "no tool output"), (codex(output), "no tool call"),
                (codex({"type": "reasoning", "encrypted_content": "other"}), "could not be verified"),
                (codex(previous_response_id="resp_other"), "is not known"),
                (codex(store=True), "store"), (codex(stream=False), "stream"), (codex(max_output_tokens=1), "max_output_tokens")]:
            self.assertEqual(len(problems), 1, problems)
            self.assertIn(wanted, problems[0])

    def test_requests_must_be_the_chosen_accounts_without_the_clients_key(self):
        ada, ben = provider.Account("claude", "ada"), provider.Account("claude", "ben")

        def problems(owner, session="s", **headers):
            body = {"messages": [], "metadata": {"user_id": json.dumps({"account_uuid": owner.id, "session_id": session})}}
            headers = {"anthropic-beta": "oauth-2025-04-20", "x-claude-code-session-id": "s", **headers}
            return provider.identity_problems(provider.Call("claude", "http", "/v1/messages", headers, body, ada), ["fbx_key"])
        self.assertEqual(problems(ada), [])
        self.assertIn(ben.id, problems(ben)[0])
        self.assertIn("session", problems(ada, session="other")[0])
        self.assertIn("Fusebox key", problems(ada, **{"x-api-key": "fbx_key"})[0])
        self.assertIn("OAuth beta", problems(ada, **{"anthropic-beta": ""})[0])
        account = provider.Account("codex", "ada")
        call = provider.Call("codex", "http", "/", {"chatgpt-account-id": "other"}, {}, account)
        self.assertIn("other", provider.identity_problems(call, [])[0])

    def test_steps_tools_and_results_are_found_in_both_formats(self):
        step = "[[step:read]] Read it."
        body = {"tools": [{"name": "Read"}], "messages": [
            {"role": "user", "content": step}, {"role": "assistant", "content": [TOOL]}, {"role": "user", "content": [RESULT]}]}
        call = provider.Call("claude", "http", "/v1/messages", {}, body, None)
        self.assertEqual((call.step, call.main, call.results()), ("read", True, ["ok"]))
        self.assertFalse(provider.Call("claude", "http", "/v1/messages/count_tokens?beta=true", {}, body, None).main)
        self.assertFalse(provider.Call("claude", "http", "/v1/messages", {}, {**body, "tools": []}, None).main)
        grouped = {"type": "additional_tools", "tools": [{"type": "namespace", "name": "functions", "tools": [{"type": "custom", "name": "exec"}]}]}
        body = {"input": [grouped, {"role": "user", "content": [{"type": "input_text", "text": step}]},
                          {"type": "custom_tool_call", "call_id": "c"}, {"type": "custom_tool_call_output", "call_id": "c", "output": [{"type": "input_text", "text": "ok"}]}]}
        call = provider.Call("codex", "http", "/", {}, body, None)
        self.assertEqual((call.step, call.main, call.results()), ("read", True, ["ok"]))
        self.assertEqual(provider.offered(body)["exec"]["namespace"], "functions")

    def test_streams_carry_the_whole_answer(self):
        want = "a longer answer — ✓"
        answer = provider.Answer(("thinking", "plan"), ("text", want), ("tool", "Read", {"a": 1}))
        events = [e for e, _ in provider.claude_events(answer, "m")]
        self.assertEqual("".join(e["delta"].get("text", "") for e in events if e["type"] == "content_block_delta"), want)
        self.assertEqual("".join(e["delta"].get("partial_json", "") for e in events if e["type"] == "content_block_delta"), '{"a": 1}')
        self.assertEqual(sum(shown for _, shown in provider.claude_events(answer, "m")), 1)
        self.assertEqual([b["type"] for b in provider.claude_message(answer, "m")["content"]], ["thinking", "text", "tool_use"])
        events = [e for e, _ in provider.codex_events(answer, "m")]
        self.assertEqual("".join(e["delta"] for e in events if e["type"] == "response.output_text.delta"), want)
        self.assertEqual([i["type"] for i in events[-1]["response"]["output"]], ["reasoning", "message", "function_call"])


if __name__ == "__main__":
    unittest.main()
