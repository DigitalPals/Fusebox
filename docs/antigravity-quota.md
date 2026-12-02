# Antigravity quota through a collector

Google's Antigravity terms (section 6, December 2026) forbid using an Antigravity sign-in
outside Google's own programs: no proxying, no pooling, no reusing its tokens. They do allow
Google's own `agy` CLI to run headless. So Fusebox does not read Antigravity quota itself. A
[usage collector](usage-imports.md#enroll-and-run-a-collector) on your own machine runs
`agy -p /quota` and `agy -p /credits`, which only print the quota and the credit balance and
start no agent turn, and sends what they print. A **watch-only** Antigravity account in
Fusebox shows it.

The collector reads **only when someone asks**: when you press **Refresh** on the account, or
link or create it. It never reads on a timer. Each `agy -p /quota` run refreshes the quota
from Google's servers, and Google's maintainers ask that it not be polled unattended
(there is no published safe interval); running it when someone clicks Refresh is the use they
call reasonable.

A watch-only account:

- has no sign-in in Fusebox. Any tokens in its file are never loaded, and linking an account
  removes them from its file;
- never serves requests, is left out of routing, pools and pace warnings, and doesn't count
  as **ready** (nor in `/readyz`, `/v1/fusebox/status` or the overview's account counts);
- refuses a new sign-in, which Google would ban when used through Fusebox. To let Fusebox use
  the account again, press **Stop watching** first, then sign in;
- refuses everything that would reach Google (token refresh, quota and plan reads, tests,
  window starts, banked resets) with a 409;
- keeps its last good numbers when `agy` loses its sign-in or doesn't answer, also after a
  restart. The numbers are as old as the last read; the account says when that was.

## Set it up

1. On the collector's machine, sign in to `agy` once: run `agy` and follow the link. `agy`
   keeps its sign-in under `$HOME/.gemini/antigravity-cli`; the collector never reads it.
2. Run the collector with `--antigravity-quota`:

   ```sh
   fusebox collector run --state-dir "$HOME/.local/state/fusebox-collector" --antigravity-quota
   ```

   Options: `--agy <path>` (default `agy` on the `PATH`; give the full path in a systemd
   unit, whose `PATH` often lacks `~/.local/bin`) and `--agy-home <dir>` (the `HOME` given to
   `agy`). The collector tells the server with each batch (every 30 seconds) that it reads
   on request, and the server's answer says when a read was asked for. It then runs `agy`
   once and sends the reading at once. Reads are at least a minute apart and one at a time.
   Each read has 45 seconds; a signed-out `agy` waits for a sign-in, so it is stopped and
   reported as signed out. `agy` runs in `<state-dir>/agy` with automatic updates off and
   writes its log to `<state-dir>/agy.log`. `collector status` shows the last read. A
   Fusebox server that predates reads on request never asks, so the collector never runs
   `agy` for it.
3. Show the reading on an account, either way:
   - **Usage → Collection**, under the collector: **Show as a new account** makes a new watch-only account
     (`antigravity-watch-<id>.json` in the auth folder), or
   - on an existing Antigravity account, **Quota source → Watch only** with the collector
     picked. This deletes the account's Google sign-in from its file. **Stop watching** turns
     the account off again until someone signs in to it.

Press **Refresh** on the account to read. The reading usually arrives within a minute; until
then the account reads **Reading…**. Refresh is off while a read is asked, and when the
collector can't read now (it is offline, or runs without `--antigravity-quota`). A reading
that arrived in the last minute counts as fresh, so Refresh then asks nothing. A request that
isn't answered in 5 minutes lapses.

The account reads **Watching**, **Not read yet**, **Reading…**, **No reading** (`agy` didn't
answer), **agy signed out** or **Collector revoked**. The last two also appear in the faults
menu. The iOS and Android apps show the numbers but have no Refresh for these accounts yet.

## What is sent

At most one quota report per batch: `source` (`antigravity`), `state` (`ok`, `signed_out`,
`unavailable`), `read_at_ms`, up to 8 groups of up to 8 buckets (`id`, `window`, `remaining`
from 0 to 1, `resets_at_ms`), and `credits`. Names are at most 64 characters, resets at most
400 days ahead. No sign-in, email, project or prompt is sent. The server keeps the newest
report and the last good one per collector, and ignores reports older than what it has.

## API

- `POST /api/accounts/{id}/watch` with `{"collector_id": "<uuid>"}` links an Antigravity
  account kept in the auth folder; `{"collector_id": null}` unlinks it. 404 for an unknown
  collector, 409 for a revoked one, 503 when usage analytics are off.
- `POST /api/usage/collectors/{id}/watch-account` makes a new watch-only account; 409 when an
  account already watches that collector. Linking and creating ask for a first read.
- `POST /api/accounts/{id}/watch/read` asks the account's collector for one read and answers
  with the account. 400 for an account that watches no collector, 409 when the collector is
  revoked or can't read now (it hasn't sent a batch saying it reads on request in the last 2
  minutes).
- Account JSON gains `watch`: `collector_id`, `collector_label`, `revoked`, `state` (null until
  a reading), `read_at`, `received_at`, `numbers_read_at` (when the numbers shown were
  read), `can_read` (the collector reads on request now) and `requested_at` (a read asked
  and not answered yet). `GET /api/usage/status` lists each collector's last `quota` read and
  `reads_quota`.
- The collector sends `x-fusebox-quota-reads: on-request` with each batch to
  `/api/usage-ingest`; the answer carries `read_quota` (a number) while a read is asked of it.
  A batch that brings a reading answers the request.

A credential file is watch-only when it has `"type": "antigravity"` and
`"quota_collector": "<collector uuid>"`.
