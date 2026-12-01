# Antigravity quota through a collector

Google's Antigravity terms (section 6, December 2026) forbid using an Antigravity sign-in
outside Google's own programs: no proxying, no pooling, no reusing its tokens. They do allow
Google's own `agy` CLI to run headless. So Fusebox does not read Antigravity quota itself. A
[usage collector](usage-imports.md#enroll-and-run-a-collector) on your own machine runs
`agy -p /quota` and `agy -p /credits`, which only print the quota and the credit balance and
start no agent turn, and sends what they print. A **watch-only** Antigravity account in
Fusebox shows it.

A watch-only account:

- has no sign-in in Fusebox. Any tokens in its file are never loaded, and linking an account
  removes them from its file;
- never serves requests, is left out of routing, pools and pace warnings, and doesn't count
  as **ready**;
- refuses everything that would reach Google (token refresh, quota and plan reads, tests,
  window starts, banked resets) with a 409;
- keeps its last good numbers when `agy` loses its sign-in or doesn't answer, also after a
  restart.

## Set it up

1. On the collector's machine, sign in to `agy` once: run `agy` and follow the link. `agy`
   keeps its sign-in under `$HOME/.gemini/antigravity-cli`; the collector never reads it.
2. Run the collector with `--antigravity-quota`:

   ```sh
   fusebox collector run --state-dir "$HOME/.local/state/fusebox-collector" --antigravity-quota
   ```

   Options: `--agy <path>` (default `agy` on the `PATH`), `--agy-home <dir>` (the `HOME` given
   to `agy`), `--quota-every <seconds>` (default 300, at least 60). Each read has 45 seconds;
   a signed-out `agy` waits for a sign-in, so it is stopped and reported as signed out. `agy`
   runs in `<state-dir>/agy` with automatic updates off and writes its log to
   `<state-dir>/agy.log`. `collector status` shows the last read. A Fusebox server older
   than this feature refuses the reading; the collector then sends its usage without it.
3. Show the reading on an account, either way:
   - **Usage → Collection**, under the collector: **Show as a new account** makes a new watch-only account
     (`antigravity-watch-<id>.json` in the auth folder), or
   - on an existing Antigravity account, **Quota source → Watch only** with the collector
     picked. This deletes the account's Google sign-in from its file. **Stop watching** turns
     the account off again until someone signs in to it.

The account then reads **Watching**, **Stale** (no reading for 20 minutes), **No reading**
(`agy` didn't answer), **agy signed out** or **Collector revoked**. The last two also appear in
the faults menu.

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
  account already watches that collector.
- Account JSON gains `watch`: `collector_id`, `collector_label`, `revoked`, `state` (null until
  a reading), `read_at`, `received_at` and `numbers_read_at` (when the numbers shown were
  read). `GET /api/usage/status` lists each collector's last `quota` read.

A credential file is watch-only when it has `"type": "antigravity"` and
`"quota_collector": "<collector uuid>"`.
