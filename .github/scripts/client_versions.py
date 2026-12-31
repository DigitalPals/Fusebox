#!/usr/bin/env python3
"""Report client releases daily; maintain one compatibility review issue weekly.

`version` is the bundled identity, while `reviewed` is the latest upstream release
whose compatibility was checked. The two move independently: `reviewed` may be
ahead of or behind `version`, and the review queue covers every release through
max(latest, version). A version difference alone does not mean Fusebox needs a
release. The default and --dry-run never write to GitHub. --update-issues
requires GITHUB_TOKEN and GITHUB_REPOSITORY, and updates the issue without comments
or repeated release notifications. Any failed release check prevents issue changes.

--targets prints, as JSON, the release each client with an `artifact` has to be reviewed
through; the workflow runs exactly those with scripts/client-compat.py and hands the
reports back with --native-results. A report counts only for the release it names, and a
pass is evidence for the review: nothing here ever advances `reviewed`.
"""

import argparse
import json
import os
import re
import sys
import time
import urllib.error
import urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
LABEL = "client-compatibility"
LEGACY_LABEL = "client-version"
MARKER = "<!-- client-compatibility-review -->"
TITLE = "Review upstream client compatibility"
API = "https://api.github.com"


def http(url, method="GET", body=None, token=None):
    headers = {"User-Agent": "fusebox-client-versions", "Accept": "application/json"}
    if token and url.startswith(API):
        headers["Authorization"] = f"Bearer {token}"
        headers["Accept"] = "application/vnd.github+json"
    data = json.dumps(body).encode() if body is not None else None
    if data:
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, method=method, headers=headers)
    with urllib.request.urlopen(req, timeout=20) as resp:
        return resp.read().decode()


def fetch(url, token=None):
    """One retry: a release channel hiccup shouldn't fail the run."""
    try:
        return http(url, token=token)
    except (urllib.error.URLError, TimeoutError):
        time.sleep(5)
        return http(url, token=token)


def latest(source, token):
    kind = source["kind"]
    if kind == "npm":
        tags = json.loads(fetch(f"https://registry.npmjs.org/-/package/{source['package']}/dist-tags"))
        version = tags["latest"]
    elif kind == "github-release":
        release = json.loads(fetch(f"{API}/repos/{source['repo']}/releases/latest", token))
        version = release["tag_name"].removeprefix(source.get("strip", ""))
    elif kind == "text":
        version = fetch(source["url"]).strip().splitlines()[0]
    elif kind == "json":
        value = json.loads(fetch(source["url"]))
        for key in source["path"].split("."):
            value = value[key]
        version = str(value)
    elif kind == "yaml-line":
        prefix = source["key"] + ":"
        line = next(l for l in fetch(source["url"]).splitlines() if l.startswith(prefix))
        version = line[len(prefix):].strip().strip("'\"")
    else:
        raise ValueError(f"unknown source kind {kind}")
    if source.get("cut"):
        version = version.split(source["cut"])[0]
    return version.strip().removeprefix("v")


def parse(version):
    """`0.161.0` -> (0, 161, 0); pre-releases (`0.162.0-alpha.2`) are not releases."""
    if not isinstance(version, str) or not re.fullmatch(r"\d+(\.\d+)*", version):
        return None
    return tuple(int(p) for p in version.split("."))


IDENTITIES = {
    "claude-code": "Learns newer identities from real Claude Code requests; also accepts client-identities.",
    "codex": "Learns newer identities from real Codex requests; also accepts client-identities.",
    "antigravity": "Fetches its current release from the update manifest every 3 hours and reads a new release's build number from the release itself; the bundled release and CHANGELISTS are the fallback.",
    "grok-build": "Uses the bundled identity unless client-identities sets a newer version.",
    "devin-cli": "Uses the bundled identity unless client-identities sets a newer version.",
    "muse-code": "Uses a bundled version AND build hash; a version override alone cannot update this identity.",
}


def load_clients():
    with open(os.path.join(ROOT, ".github", "client-versions.json")) as f:
        clients = json.load(f)["clients"]
    ids = set()
    for client in clients:
        name = client["id"]
        if name not in IDENTITIES or name in ids:
            raise ValueError(f"unknown or duplicate client {name}")
        ids.add(name)
        for key in ("version", "reviewed"):
            if parse(client[key]) is None:
                raise ValueError(f"{name}: invalid {key} version")
    if ids != IDENTITIES.keys():
        raise ValueError("the client list must cover every supported client identity")
    return clients


def review_target(client, newest):
    """Highest release that must be reviewed: max(newest, bundled)."""
    return newest if parse(newest) >= parse(client["version"]) else client["version"]


def needs_review(client, newest):
    return parse(review_target(client, newest)) > parse(client["reviewed"])


def load_native_results(folder):
    """The reports scripts/client-compat.py wrote, by client. One that can't be read counts as none."""
    results = {}
    for root, _, files in os.walk(folder):
        for name in files:
            if not name.endswith(".json"):
                continue
            try:
                with open(os.path.join(root, name)) as f:
                    report = json.load(f)
                # These end up in an issue: names only, whatever wrote the report.
                named = [s["name"] for s in report["scenarios"]] + report.get("dropped_headers", [])
                if not all(re.fullmatch(r"[\w ().-]{1,80}", n) for n in named):
                    raise ValueError("unexpected name")
                results[report["client"]] = {
                    "version": report["version"], "status": report["status"], "only": report.get("only"),
                    "scenarios": [(s["name"], s["passed"] is True) for s in report["scenarios"]],
                    "dropped_headers": report.get("dropped_headers", [])}
            except (OSError, ValueError, KeyError, TypeError) as error:
                print(f"::warning::{name} is not a client-compat report: {error!r}")
    return results


def native_run(client, newest, results):
    """(short status, sentence for the review issue) of the native run of the release under
    review, or None for a client that has none. Only that release's own complete run counts."""
    if not client.get("artifact"):
        return None
    target, result = review_target(client, newest), results.get(client["id"])
    if not result or result["version"] != target or result["only"] or result["status"] not in ("passed", "failed") or not result["scenarios"]:
        return "not run", f"**{target}** has not been run through Fusebox; nothing is known about how it behaves."
    failed = [name for name, passed in result["scenarios"] if not passed]
    if failed or result["status"] != "passed":
        return "failed", f"**{target}** ran through Fusebox and **failed**: {', '.join(failed) or 'see the workflow run'}."
    return "passed", (f"**{target}** itself ran through Fusebox and passed all {len(result['scenarios'])} scenarios. "
                      "That covers these scenarios only; the review is still to be done.")


def review_summary_line(client, newest):
    reviewed, bundled = client["reviewed"], client["version"]
    target = review_target(client, newest)
    if parse(bundled) <= parse(reviewed):
        return f"Reviewed **{reviewed}** → latest **{newest}**. Bundled identity: **{bundled}**."
    if parse(newest) < parse(bundled):
        return (
            f"Reviewed **{reviewed}** → review through **{target}** "
            f"(bundled identity **{bundled}**; release channel currently reports **{newest}**)."
        )
    if parse(newest) == parse(bundled):
        return (
            f"Reviewed **{reviewed}** → review through **{target}** "
            f"(latest and bundled identity **{bundled}** are unreviewed)."
        )
    return (
        f"Reviewed **{reviewed}** → review through **{target}** "
        f"(latest **{newest}**; bundled identity **{bundled}** is also unreviewed)."
    )


def review_status(client, newest):
    if not needs_review(client, newest):
        return "reviewed"
    if parse(client["version"]) > parse(client["reviewed"]):
        if parse(newest) < parse(client["version"]):
            return f"review pending (through bundled {client['version']})"
        return "review pending (bundled unreviewed)"
    return "review pending"


def issue_body(pending, results=None):
    lines = [
        MARKER,
        "Upstream or bundled client releases need a compatibility review. A newer release does not by itself mean Fusebox is incompatible or needs an update.",
        "",
        "This weekly review collects all clients in one issue. Daily checks stay in the Actions summary; later releases update this issue without comments.",
    ]
    for client, newest in pending:
        target = review_target(client, newest)
        lines += [
            "",
            f"### {client['name']}",
            "",
            review_summary_line(client, newest),
            "",
            IDENTITIES[client["id"]],
            "",
            f"- Where to check: {client['where']}",
        ]
        if native := native_run(client, newest, results or {}):
            lines.append(f"- Native run: {native[1]}")
            dropped = (results or {}).get(client["id"], {}).get("dropped_headers")
            if dropped and native[0] != "not run":
                lines.append(f"- Headers it sends that Fusebox does not pass on: {', '.join(f'`{h}`' for h in dropped)}")
        if client.get("notes"):
            lines.append(f"- Release notes: {client['notes']}")
        if client.get("compare"):
            url = client["compare"].format(**{"from": client["reviewed"], "to": target})
            lines.append(f"- Changes since the last review: {url}")
        source = client["source"]
        if source.get("url"):
            lines.append(f"- Release channel: {source['url']}")
    lines += [
        "",
        "Review every intervening release's authentication, headers, request bodies and WebSocket messages. "
        "Fix protocol differences and add regression coverage when needed. Then advance `reviewed` in "
        "`.github/client-versions.json` and record the evidence in `docs/client-compatibility.md`. "
        "A review with no required code change still advances `reviewed`.",
        "",
        "Only change `version` and its matching Rust constants when updating the bundled identity; "
        "automatic runtime identities can already be newer, and `reviewed` may lag `version` until those releases are inspected. "
        "Do not blindly change `version` or `reviewed` to claim compatibility. "
        "The issue closes after all queued releases have been reviewed.",
    ]
    return "\n".join(lines)


class IssuesOff(Exception):
    pass


class Issues:
    def __init__(self, repo, token):
        self.repo, self.token = repo, token
        if not json.loads(self.call(f"/repos/{repo}")).get("has_issues"):
            raise IssuesOff(repo)
        self.reviews = [issue for issue in self.list_open(LABEL) if MARKER in (issue.get("body") or "")]
        self.legacy = []
        for issue in self.list_open(LEGACY_LABEL):
            match = re.search(rf"<!-- {LEGACY_LABEL}: ([\w-]+) -->", issue.get("body") or "")
            if match and match[1] in IDENTITIES:
                self.legacy.append((issue, match[1]))

    def call(self, path, method="GET", body=None):
        return http(API + path, method, body, self.token)

    def list_open(self, label):
        found = []
        for page in range(1, 11):
            batch = json.loads(self.call(f"/repos/{self.repo}/issues?labels={label}&state=open&per_page=100&page={page}"))
            found.extend(issue for issue in batch if "pull_request" not in issue)
            if len(batch) < 100:
                return found
        raise ValueError(f"too many {label} issues to reconcile safely")

    def ensure_label(self):
        try:
            self.call(f"/repos/{self.repo}/labels/{LABEL}")
        except urllib.error.HTTPError as e:
            if e.code != 404:
                raise
            self.call(f"/repos/{self.repo}/labels", "POST",
                      {"name": LABEL, "color": "d4a72c", "description": "Weekly review of upstream client compatibility"})

    def close(self, issue, reason, note=None):
        body = {"state": "closed", "state_reason": reason}
        if note:
            body["body"] = (issue.get("body") or "") + "\n\n" + note
        self.call(f"/repos/{self.repo}/issues/{issue['number']}", "PATCH", body)

    def sync(self, pending, results=None):
        reviews = sorted(self.reviews, key=lambda issue: issue["number"])
        review = reviews[0] if reviews else None
        if pending:
            body = issue_body(pending, results)
            if review:
                if review["title"] != TITLE or review.get("body") != body:
                    self.call(f"/repos/{self.repo}/issues/{review['number']}", "PATCH", {"title": TITLE, "body": body})
                action = f"review issue #{review['number']} is current"
            else:
                self.ensure_label()
                review = json.loads(self.call(f"/repos/{self.repo}/issues", "POST",
                                              {"title": TITLE, "body": body, "labels": [LABEL]}))
                action = f"opened review issue #{review['number']}"
            for duplicate in reviews[1:]:
                self.close(duplicate, "not_planned", f"Consolidated into #{review['number']}.")
        else:
            for issue in reviews:
                self.close(issue, "completed")
            action = "all queued releases have been reviewed"
        # Retire only automation-owned version alerts, after the new review is saved.
        # No comments: legacy alerts and later releases must not keep sending mail.
        pending_ids = {client["id"] for client, _ in pending}
        for issue, client in self.legacy:
            reason = "not_planned" if client in pending_ids else "completed"
            self.close(issue, reason, "Superseded by the weekly Client compatibility review. "
                       "Bundled version drift alone does not imply an incompatibility. "
                       "See docs/development.md → Client compatibility.")
        return action + (f"; retired {len(self.legacy)} legacy version alerts" if self.legacy else "")


def print_targets(clients, token):
    """The release of each native client to run. One channel's failure leaves out that client
    only: the report, which checks the channels again, is what fails over it."""
    targets = []
    for client in clients:
        if not client.get("artifact"):
            continue
        try:
            newest = latest(client["source"], token)
            if parse(newest) is None:
                raise ValueError(f"unexpected version {newest!r}")
        except Exception as e:  # noqa: BLE001 - the other clients still have a release to run
            print(f"::warning::{client['name']}: no release to run, its channel could not be checked: {e}", file=sys.stderr)
            continue
        targets.append({"client": client["id"], "version": review_target(client, newest)})
    print(json.dumps(targets))
    return 0


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--update-issues", action="store_true", help="Reconcile the weekly compatibility review and retire legacy alerts")
    parser.add_argument("--dry-run", action="store_true", help="Report only, even with --update-issues and GitHub credentials")
    parser.add_argument("--targets", action="store_true", help="Print the releases to run through Fusebox as JSON, and nothing else")
    parser.add_argument("--native-results", metavar="FOLDER", help="Reports of scripts/client-compat.py to include")
    args = parser.parse_args(argv)
    token, repo = os.environ.get("GITHUB_TOKEN"), os.environ.get("GITHUB_REPOSITORY")
    update = args.update_issues and not args.dry_run
    if update and not (token and repo):
        print("::error::--update-issues requires GITHUB_TOKEN and GITHUB_REPOSITORY")
        return 1
    try:
        clients = load_clients()
    except (OSError, ValueError, KeyError, TypeError) as error:
        print(f"::error::Invalid client manifest: {error}")
        return 1
    if args.targets:
        return print_targets(clients, token)
    results = load_native_results(args.native_results) if args.native_results else {}
    rows, pending, notes, failed = [], [], [], False
    for client in clients:
        try:
            newest = latest(client["source"], token)
            if parse(newest) is None:
                raise ValueError(f"unexpected version {newest!r}")
        except Exception as e:  # noqa: BLE001 - report every broken channel, then fail
            failed = True
            rows.append((client["name"], client["version"], client["reviewed"], "?", f"could not check: {e}", "–"))
            print(f"::error::{client['name']}: release channel could not be checked: {e}")
            continue
        if needs_review(client, newest):
            pending.append((client, newest))
        native = native_run(client, newest, results)
        rows.append((client["name"], client["version"], client["reviewed"], newest, review_status(client, newest),
                     f"{native[0]} ({review_target(client, newest)})" if native else "–"))
        if native:
            notes += ["", f"{client['name']}: {native[1]}"]
    table = ["| Client | Bundled identity | Reviewed | Latest | Status | Native run |", "|---|---|---|---|---|---|"]
    table += [f"| {' | '.join(row)} |" for row in rows]
    table += notes
    table += ["", "Version drift is informational; runtime identities may already be newer. "
              "Compatibility reviews are tracked separately from bundled versions."]
    if update and not failed:
        try:
            action = Issues(repo, token).sync(pending, results)
            table += ["", action]
        except IssuesOff:
            failed = True
            table += ["", f"::error::Issues are turned off for {repo}; the compatibility review could not be updated."]
        except (OSError, ValueError, KeyError, TypeError) as error:
            failed = True
            table += ["", f"::error::Compatibility issue update failed: {error}"]
    elif failed:
        table += ["", "Issues left unchanged because a release check failed."]
    else:
        table += ["", "Report only. The weekly run (or --update-issues) reconciles the review issue."]
    print("\n".join(table))
    if os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as f:
            f.write("\n".join(table) + "\n")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
