"""Release monitoring must be quiet, idempotent and fail without losing reviews."""

import contextlib
import copy
import importlib.util
import io
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest import mock
from urllib.error import HTTPError
from urllib.parse import parse_qs, urlparse


SCRIPT = Path(__file__).resolve().parents[1] / ".github/scripts/client_versions.py"
SPEC = importlib.util.spec_from_file_location("client_versions", SCRIPT)
versions = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(versions)


class GitHub:
    def __init__(self):
        self.issues = []
        self.calls = []
        self.has_issues = True
        self.create_fails = False

    def issue(self, number, body, label=None):
        issue = {"number": number, "title": versions.TITLE, "body": body,
                 "labels": [label or versions.LABEL], "state": "open"}
        self.issues.append(issue)
        return issue

    def __call__(self, url, method="GET", body=None, token=None):
        path = urlparse(url).path
        self.calls.append((path, method, copy.deepcopy(body)))
        if method == "GET":
            if path == "/repos/test/fusebox":
                return json.dumps({"has_issues": self.has_issues})
            if "/labels/" in path:
                return "{}"
            label = parse_qs(urlparse(url).query)["labels"][0]
            return json.dumps([i for i in self.issues if i["state"] == "open" and label in i["labels"]])
        if method == "POST":
            if self.create_fails:
                raise HTTPError(url, 403, "Forbidden", {}, None)
            number = max((i["number"] for i in self.issues), default=0) + 1
            issue = self.issue(number, body["body"])
            issue.update(body)
            return json.dumps(issue)
        if method == "PATCH":
            issue = next(i for i in self.issues if i["number"] == int(path.rsplit("/", 1)[1]))
            issue.update(body)
            return json.dumps(issue)
        raise AssertionError((path, method))

    def mutations(self):
        return [call for call in self.calls if call[1] != "GET"]


class ClientVersionsTests(unittest.TestCase):
    def setUp(self):
        self.clients = versions.load_clients()
        # Simulate full review unless the test sets up an explicit backlog.
        self.mark_all_reviewed()
        self.github = GitHub()
        self.http = mock.patch.object(versions, "http", self.github)
        self.http.start()
        self.addCleanup(self.http.stop)

    def run_main(self, args=(), newest=None, env=None):
        output = io.StringIO()
        with mock.patch.dict(os.environ, env or {"GITHUB_TOKEN": "test", "GITHUB_REPOSITORY": "test/fusebox"}, clear=True), \
                mock.patch.object(versions, "load_clients", return_value=self.clients), \
                mock.patch.object(versions, "latest", side_effect=newest or [c["reviewed"] for c in self.clients]), \
                contextlib.redirect_stdout(output):
            status = versions.main(list(args))
        return status, output.getvalue()

    def pending(self):
        return [(c, versions.review_target(c, c["reviewed"]) + ".1") for c in self.clients]

    def mark_all_reviewed(self):
        for client in self.clients:
            client["reviewed"] = versions.review_target(client, client["reviewed"])

    def test_daily_and_dry_runs_never_touch_issues_even_with_credentials(self):
        for args in [(), ("--dry-run",), ("--update-issues", "--dry-run")]:
            status, output = self.run_main(args, [v for _, v in self.pending()])
            self.assertEqual(status, 0)
            self.assertIn("review pending", output)
            self.assertEqual(self.github.calls, [])

    def test_review_baseline_is_independent_of_bundled_identity(self):
        self.clients[0].update(version="1.0.0", reviewed="1.1.0")
        status, output = self.run_main()
        self.assertEqual(status, 0)
        self.assertNotIn("review pending", output)
        self.assertIn("| 1.0.0 |", output)

    def test_failed_or_invalid_release_check_preserves_all_issues(self):
        for failure in [OSError("channel unavailable"), "0.165.0-alpha.1", ""]:
            self.github.issues.clear()
            self.github.calls.clear()
            existing = self.github.issue(9, versions.MARKER + "\nexisting")
            newest = [c["reviewed"] for c in self.clients]
            newest[1] = failure
            status, output = self.run_main(("--update-issues",), newest)
            self.assertEqual(status, 1)
            self.assertIn("Issues left unchanged", output)
            self.assertIn(self.clients[-1]["name"], output)
            self.assertEqual(existing["state"], "open")
            self.assertEqual(existing["body"], versions.MARKER + "\nexisting")
            self.assertEqual(self.github.calls, [])

    def test_issue_updates_require_explicit_credentials(self):
        status, output = self.run_main(("--update-issues",), env={"GITHUB_REPOSITORY": "test/fusebox"})
        self.assertEqual(status, 1)
        self.assertIn("requires GITHUB_TOKEN", output)
        self.assertEqual(self.github.calls, [])

    def test_all_pending_clients_share_one_issue_and_no_comments(self):
        status, _ = self.run_main(("--update-issues",), [v for _, v in self.pending()])
        self.assertEqual(status, 0)
        self.assertEqual(len(self.github.issues), 1)
        body = self.github.issues[0]["body"]
        for client in self.clients:
            self.assertIn("### " + client["name"], body)
        self.assertIn("Learns newer identities", body)
        self.assertIn("every 3 hours", body)
        self.assertIn("version AND build hash", body)
        self.assertEqual(len(self.github.mutations()), 1)

    def test_later_releases_edit_the_same_issue_without_notifications(self):
        issues = versions.Issues("test/fusebox", "test")
        issues.sync(self.pending())
        self.github.calls.clear()
        pending = self.pending()
        pending[1] = (pending[1][0], "0.200.0")
        issues = versions.Issues("test/fusebox", "test")
        issues.sync(pending)
        self.assertEqual(len(self.github.issues), 1)
        mutations = self.github.mutations()
        self.assertEqual(len(mutations), 1)
        self.assertEqual(mutations[0][1], "PATCH")
        self.assertIn("0.200.0", mutations[0][2]["body"])
        self.github.calls.clear()
        versions.Issues("test/fusebox", "test").sync(pending)
        self.assertEqual(self.github.mutations(), [])

    def test_review_completion_closes_digest_without_comments(self):
        issue = self.github.issue(1, versions.MARKER)
        versions.Issues("test/fusebox", "test").sync([])
        self.assertEqual(issue["state"], "closed")
        self.assertEqual(issue["state_reason"], "completed")
        self.assertEqual(len(self.github.mutations()), 1)

    def test_only_owned_legacy_alerts_and_duplicate_digests_are_retired(self):
        legacy = self.github.issue(2, "<!-- client-version: codex -->", versions.LEGACY_LABEL)
        human = self.github.issue(3, "A real compatibility bug", versions.LEGACY_LABEL)
        primary = self.github.issue(4, versions.MARKER)
        duplicate = self.github.issue(5, versions.MARKER)
        pull_request = self.github.issue(6, versions.MARKER)
        pull_request["pull_request"] = {}
        versions.Issues("test/fusebox", "test").sync(self.pending())
        self.assertEqual(primary["state"], "open")
        self.assertEqual(duplicate["state"], "closed")
        self.assertEqual(legacy["state_reason"], "not_planned")
        self.assertEqual(human["state"], "open")
        self.assertEqual(pull_request["state"], "open")
        self.assertFalse(any("/comments" in path for path, _, _ in self.github.calls))

    def test_failed_digest_creation_does_not_retire_legacy_alerts(self):
        legacy = self.github.issue(2, "<!-- client-version: codex -->", versions.LEGACY_LABEL)
        self.github.create_fails = True
        status, output = self.run_main(("--update-issues",), [v for _, v in self.pending()])
        self.assertEqual(status, 1)
        self.assertIn("issue update failed", output)
        self.assertEqual(legacy["state"], "open")

    def test_reviewed_legacy_alerts_close_as_completed(self):
        self.mark_all_reviewed()
        legacy = self.github.issue(2, "<!-- client-version: codex -->", versions.LEGACY_LABEL)
        status, output = self.run_main(("--update-issues",))
        self.assertEqual(status, 0)
        self.assertEqual(legacy["state_reason"], "completed")
        self.assertIn("retired 1 legacy version alerts", output)

    def test_issues_disabled_is_a_visible_failure(self):
        self.github.has_issues = False
        status, output = self.run_main(("--update-issues",))
        self.assertEqual(status, 1)
        self.assertIn("Issues are turned off", output)

    def test_compare_link_covers_every_release_since_the_last_review(self):
        codex = copy.deepcopy(next(c for c in self.clients if c["id"] == "codex"))
        codex.update(version="0.160.0", reviewed="0.164.0")
        body = versions.issue_body([(codex, "0.166.0")])
        self.assertIn("rust-v0.164.0...rust-v0.166.0", body)
        self.assertNotIn("rust-v0.160.0...", body)

    def test_manifest_allows_reviewed_older_than_bundled_identity(self):
        clients = copy.deepcopy(self.clients)
        clients[0].update(version="2.1.351", reviewed="0.0.1")
        with mock.patch("builtins.open", mock.mock_open(read_data=json.dumps({"clients": clients}))):
            loaded = versions.load_clients()
        self.assertEqual(loaded[0]["reviewed"], "0.0.1")
        self.assertEqual(loaded[0]["version"], "2.1.351")

    def test_bundled_newer_than_reviewed_queues_through_max_even_on_rollback(self):
        codex = copy.deepcopy(next(c for c in self.clients if c["id"] == "codex"))
        codex.update(version="0.177.1", reviewed="0.170.0")

        # Channel newer than bundled: queue through newest, compare from reviewed.
        self.assertEqual(versions.review_target(codex, "0.179.0"), "0.179.0")
        self.assertTrue(versions.needs_review(codex, "0.179.0"))
        body_newer = versions.issue_body([(codex, "0.179.0")])
        self.assertIn("Reviewed **0.170.0** → review through **0.179.0**", body_newer)
        self.assertIn("bundled identity **0.177.1** is also unreviewed", body_newer)
        self.assertIn("rust-v0.170.0...rust-v0.179.0", body_newer)

        # Channel equals bundled: still queued through bundled.
        self.assertEqual(versions.review_target(codex, "0.177.1"), "0.177.1")
        self.assertTrue(versions.needs_review(codex, "0.177.1"))
        body_equal = versions.issue_body([(codex, "0.177.1")])
        self.assertIn("Reviewed **0.170.0** → review through **0.177.1**", body_equal)
        self.assertIn("latest and bundled identity **0.177.1** are unreviewed", body_equal)
        self.assertIn("rust-v0.170.0...rust-v0.177.1", body_equal)

        # Channel rolls back between reviewed and bundled, or at/below reviewed:
        # still queues through bundled 0.177.1 with accurate compare URL from reviewed.
        for rolled_back in ("0.175.0", "0.170.0", "0.169.0"):
            self.assertEqual(versions.review_target(codex, rolled_back), "0.177.1")
            self.assertTrue(versions.needs_review(codex, rolled_back))
            body_rollback = versions.issue_body([(codex, rolled_back)])
            self.assertIn("Reviewed **0.170.0** → review through **0.177.1**", body_rollback)
            self.assertIn(f"release channel currently reports **{rolled_back}**", body_rollback)
            self.assertIn("rust-v0.170.0...rust-v0.177.1", body_rollback)
            self.assertNotIn(f"...rust-v{rolled_back}", body_rollback)

    def test_channel_rollback_keeps_unreviewed_bundled_issue_open(self):
        self.clients[0].update(version="2.1.351", reviewed="2.1.318")
        issue = self.github.issue(1, versions.MARKER + "\nold")
        newest = [c["reviewed"] for c in self.clients]
        newest[0] = "2.1.310"  # Rolled back below Claude Code reviewed (2.1.318) and bundled (2.1.351).
        status, output = self.run_main(("--update-issues",), newest)
        self.assertEqual(status, 0)
        self.assertEqual(issue["state"], "open")
        self.assertIn("review pending (through bundled 2.1.351)", output)
        self.assertIn("Reviewed **2.1.318** → review through **2.1.351**", issue["body"])
        self.assertIn("release channel currently reports **2.1.310**", issue["body"])
        self.assertFalse(any("/comments" in path for path, _, _ in self.github.calls))

    def test_successful_closure_after_bundled_and_channel_releases_are_reviewed(self):
        self.clients[0].update(version="2.1.351", reviewed="2.1.318")
        # Issue remains open while Claude Code reviewed (2.1.318) lags bundled (2.1.351).
        issue = self.github.issue(1, versions.MARKER + "\nold")
        newest = [c["version"] for c in self.clients]
        status, output = self.run_main(("--update-issues",), newest)
        self.assertEqual(status, 0)
        self.assertEqual(issue["state"], "open")
        self.assertIn("review pending (bundled unreviewed)", output)

        # Once reviewed catches up to 2.1.351, the issue closes cleanly (even on channel rollback).
        self.mark_all_reviewed()
        for claude_channel in ("2.1.351", "2.1.340"):
            self.github.issues.clear()
            self.github.calls.clear()
            open_issue = self.github.issue(7, versions.MARKER + "\npending")
            channel_versions = [c["reviewed"] for c in self.clients]
            channel_versions[0] = claude_channel
            status, output = self.run_main(("--update-issues",), channel_versions)
            self.assertEqual(status, 0)
            self.assertEqual(open_issue["state"], "closed")
            self.assertEqual(open_issue["state_reason"], "completed")
            self.assertNotIn("review pending", output)
            self.assertIn("all queued releases have been reviewed", output)
            self.assertFalse(any("/comments" in path for path, _, _ in self.github.calls))

        # Reviewed ahead of bundled also closes cleanly when channel matches reviewed.
        self.github.issues.clear()
        self.github.calls.clear()
        self.clients[0]["version"] = "2.1.318"
        self.clients[0]["reviewed"] = "2.1.351"
        open_issue = self.github.issue(8, versions.MARKER + "\npending")
        status, output = self.run_main(("--update-issues",), [c["reviewed"] for c in self.clients])
        self.assertEqual(status, 0)
        self.assertEqual(open_issue["state"], "closed")
        self.assertEqual(open_issue["state_reason"], "completed")

    def native_folder(self, **changes):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        report = {"client": "codex", "version": "0.200.0", "status": "passed", "dropped_headers": ["x-codex-new"],
                  "scenarios": [{"name": "streaming (http)", "passed": True}, {"name": "tool-calls (http)", "passed": True}], **changes}
        Path(folder.name, "codex.json").write_text(json.dumps(report))
        return folder.name

    def test_a_passing_native_run_is_reported_but_reviews_nothing(self):
        manifest = Path(versions.ROOT, ".github/client-versions.json")
        before = manifest.read_bytes()
        newest = [c["reviewed"] for c in self.clients]
        newest[1] = "0.200.0"
        status, output = self.run_main(("--update-issues", "--native-results", self.native_folder()), newest)
        self.assertEqual(status, 0)
        self.assertIn("| 0.200.0 | review pending | passed (0.200.0) |", output)
        body = self.github.issues[0]["body"]
        self.assertIn("### Codex CLI", body)
        self.assertIn("**0.200.0** itself ran through Fusebox and passed all 2 scenarios", body)
        self.assertIn("the review is still to be done", body)
        self.assertIn("does not pass on: `x-codex-new`", body)
        self.assertEqual(self.github.issues[0]["state"], "open")
        self.assertEqual(manifest.read_bytes(), before)

    def test_only_a_whole_run_of_the_release_under_review_counts(self):
        newest = [c["reviewed"] for c in self.clients]
        newest[1] = "0.200.0"
        failed = [{"name": "streaming (http)", "passed": True}, {"name": "tool-calls (http)", "passed": False}]
        for changes, wanted in [
                ({"version": "0.199.0"}, "not run"), ({"only": "streaming"}, "not run"), ({"status": "not_run"}, "not run"),
                ({"scenarios": []}, "not run"), ({"client": "claude-code"}, "not run"), ({"version": None}, "not run"),
                ({"scenarios": [{"name": "@everyone <b>", "passed": True}]}, "not run"), ({"dropped_headers": ["x\ny"]}, "not run"),
                ({"scenarios": failed}, "failed"), ({"scenarios": failed, "status": "failed"}, "failed")]:
            status, output = self.run_main(("--native-results", self.native_folder(**changes)), newest)
            self.assertEqual(status, 0, changes)
            self.assertIn(f"| 0.200.0 | review pending | {wanted} (0.200.0) |", output, changes)
            self.assertEqual("**failed**: tool-calls (http)." in output, wanted == "failed")
        # Without any results, too: discovering a release says nothing about it.
        status, output = self.run_main(("--native-results", "/nonexistent"), newest)
        self.assertIn("**0.200.0** has not been run through Fusebox", output)

    def test_targets_are_the_releases_under_review_of_clients_that_can_run(self):
        self.clients[1].update(version="0.177.1", reviewed="0.170.0")
        native = [c for c in self.clients if c.get("artifact")]
        self.assertEqual([c["id"] for c in native], ["claude-code", "codex"])
        # A rolled back channel leaves the bundled release to review, so that is what runs.
        status, output = self.run_main(("--targets",), ["2.1.999", "0.175.0"])
        self.assertEqual((status, json.loads(output)), (0, [
            {"client": "claude-code", "version": "2.1.999"}, {"client": "codex", "version": "0.177.1"}]))
        with contextlib.redirect_stderr(io.StringIO()) as warned:
            status, output = self.run_main(("--targets",), [OSError("down"), "0.200.0"])
        self.assertEqual((status, json.loads(output)), (0, [{"client": "codex", "version": "0.200.0"}]))
        self.assertIn("Claude Code", warned.getvalue())
        self.assertEqual(self.github.calls, [])

    def test_manifest_requires_complete_unique_clients_and_valid_versions(self):
        for mutate in [
                lambda clients: clients.pop(),
                lambda clients: clients.append(clients[0]),
                lambda clients: clients[0].update(id="unknown-client"),
                lambda clients: clients[0].update(reviewed="invalid"),
                lambda clients: clients[0].update(reviewed="2.1.318-alpha.1"),
                lambda clients: clients[0].update(reviewed=""),
                lambda clients: clients[0].update(reviewed=None),
                lambda clients: clients[0].update(version="invalid"),
                lambda clients: clients[0].update(version="2.1.351-rc.1"),
                lambda clients: clients[0].update(version=""),
                lambda clients: clients[0].update(version=123)]:
            clients = copy.deepcopy(self.clients)
            mutate(clients)
            with mock.patch("builtins.open", mock.mock_open(read_data=json.dumps({"clients": clients}))):
                with self.assertRaises(ValueError):
                    versions.load_clients()


if __name__ == "__main__":
    unittest.main()
