# Antigravity quota through a collector

Google's Antigravity terms (section 6, December 2026) forbid using an Antigravity sign-in
outside Google's own programs: no proxying, no pooling, no reusing its tokens. They do allow
Google's own `agy` CLI to run headless. So Fusebox does not read Antigravity quota itself. A
[usage collector](usage-imports.md#enroll-and-run-a-collector) on your own machine runs
Google's dedicated read-only **`agy usage --json`** subcommand (Antigravity CLI 1.5.22+),
which starts no conversation and spends no quota, and sends what it prints. A **watch-only**
Antigravity account in Fusebox shows it.

The collector reads **automatically** every 5 minutes by default (`--quota-every`, at least
60 seconds; each `agy` launch unpacks about 1 GB). Because reads happen on a schedule,
watch-only accounts have no **Refresh** button.

The account's **plan** (Google AI Ultra, Pro, ...) is not in `agy usage --json`. Google's
own `agy acp` server, the interface T3 Code uses, names it when a session opens
(`_meta.antigravity.tier`). So about once a day per account, after a good quota read has
gone out, the collector starts `agy acp`, opens one session without sending a prompt (no
quota spent), reads the plan, and ends it; an `agy` that doesn't say it names the plan is
asked to open nothing. agy saves that session as an empty conversation, so the collector
deletes it again with agy's own `agy conversations clean --yes <id>` (which, as for any
conversation, leaves the session's empty folders under `brain/`; the collector deletes
nothing in agy's home itself). It asks for one account per round, the one waiting longest,
so a slow `agy` holds the next quota read up by one read at most. The plan rides the
account's next readings. It belongs to the Google email agy's log names: an account whose
log names none gets no plan, and a read during which the home signed in to another account
counts for neither. When the home signs in to another account, its readings carry no plan
until it is read for that one (10 minutes after the last read at the soonest). A read agy
doesn't answer is tried again after an hour, and a plan agy hasn't named for three days is no
longer shown. The last plan read per account is kept in the collector's own database, so
restarts don't read it again. A failed reading that names another Google account than the
last good one hides the plan on the server too. The dashboard and the apps
show it as **Antigravity · Ultra**.

## Set it up

1. On the collector's machine, install Antigravity CLI **1.5.22 or newer** and sign in once:
   run `agy` and follow the link. `agy` keeps its sign-in under `$HOME/.gemini/antigravity-cli`;
   the collector never reads it.
2. Run the collector with `--antigravity-quota`:

   ```sh
   fusebox collector run --state-dir "$HOME/.local/state/fusebox-collector" --antigravity-quota
   ```

   To also stream live activity (in-flight runs, active sessions, finished turns, timings, and
   token counts) from T3 Code's local `statev2.sqlite` onto the Overview, Requests, and
   watch-only account views, add `--t3-db`:

   ```sh
   fusebox collector run \
     --state-dir "$HOME/.local/state/fusebox-collector" \
     --antigravity-quota \
     --t3-db "$HOME/.t3/userdata/statev2.sqlite"
   ```

   `--t3-db` opens T3 Code's database read-only (`query_only = ON`) and never reads prompts,
   tool payloads, titles, or secrets. By default it watches `antigravity` only (`--t3-providers`)
   so Claude or Codex calls already going through Fusebox are not counted twice. Persistent
   `t3_code` token usage is sent to the Usage ledger automatically for any watched provider
   without an enabled native history root, or always when `--t3-usage` is set. Live poll
   interval defaults to 3 seconds (`--t3-every`, at least 2), and server-side in-flight counts
   expire automatically after 60 seconds without a fresh report.

   Options: `--agy <path>` (default `agy` on the `PATH`; give the full path in a systemd
   unit, whose `PATH` often lacks `~/.local/bin`), `--agy-home <dir>` (the `HOME` given to
   `agy`), `--t3-dir <dir>` (T3 Code's userdata folder, e.g. `/data/agent-state/t3/userdata`:
   discovers every enabled Antigravity instance, `statev2.sqlite`, and `providers/antigravity`
   history automatically), and `--quota-every <seconds>` (default 300, at least 60).

   When `--t3-dir` is set and an instance's `antigravity-acp` folder exists, the collector runs
   `agy acp --gemini-dir <profile> --app-data-dir antigravity-acp` (Antigravity CLI 1.5.31+) —
   the same profile and sign-in T3 Code uses — and calls ACP's built-in `/usage` command only
   after the server advertises `usage` in `available_commands_update` (no prompt is sent to a
   model and no quota is spent). It reuses one empty probe session per account (saved in the
   collector's own database), reads the plan from `_meta.antigravity.tier` in the same call,
   and reads the signed-in Google email from a temporary `--log-file` under
   `<state-dir>/agy-logs` that is removed right after. If `antigravity-acp` is absent or an
   older `agy` does not advertise `/usage`, it falls back to `usage-home` with
   `agy usage --json`.

   Each read has 45 seconds; a signed-out `agy` exits immediately (or returns ACP
   `Authentication required`) and is reported as signed out. `agy` runs in `<state-dir>/agy`
   with automatic updates off (`AGY_CLI_DISABLE_AUTO_UPDATE=true`), reads the signed-in Google
   email from `agy`'s own log (never from any token file), and sends fresh readings right away
   without waiting for the next 30-second sync tick. `collector status` shows the last read. A
   Fusebox server older than this feature refuses the reading; the collector then sends its
   usage without it. A server that takes readings but predates plans gets them without the
   plan.
3. Show the reading on an account, either way:
   - **Settings, Advanced, Usage history**, under the collector: **Show as a new account** makes a new watch-only account
     (`antigravity-watch-<id>.json` in the auth folder), or
   - on an existing Antigravity account, **Quota source → Watch only** with the collector
     picked. This deletes the account's Google sign-in from its file. **Stop watching** turns
     the account off again until someone signs in to it.

The account reads **Ready** (or **Serving N** while T3 Code runs are active), **Waiting** (before the first reading), **Stale** (no reading
for 20 minutes), **No reading** (`agy` didn't answer), **agy signed out** or **Collector
revoked**. The last two also appear on Home, under what needs you.

## What is sent

Up to 16 quota reports per batch (one per `(source, account_key)`): `source` (`antigravity`),
optional `account_key` (T3 Code `providerInstanceId`) and `account_label` (Google email from
`agy`'s log or T3 Code `displayName`), `state` (`ok`, `signed_out`, `unavailable`),
`read_at_ms`, up to 8 groups of up to 8 buckets (`id`, `window`, `remaining` from 0 to 1,
`resets_at_ms`), optional `credits`, and on a good reading an optional `plan` (`id` such as
`g1-ultra-tier`, optional `name` such as `Google AI Ultra`). The server keeps the plan of
the last good reading apart from the reading itself, so a server rolled back to a version
without plans still reads every stored reading. Names are at most 64 characters, resets at most 400
days ahead. No sign-in token, project or prompt is sent. The server keeps the newest report
and the last good one per `(collector, source, account_key)`, ignores reports older than what
it has, syncs the reported email onto matching watch accounts, and auto-creates watch accounts
for newly discovered instances on collectors that already show at least one watch account.

## API

- `POST /api/accounts/{id}/watch` with `{"collector_id": "<uuid>", "account_key": "<optional instance id>"}`
  links an Antigravity account kept in the auth folder to that collector and instance (default
  `"antigravity"`); `{"collector_id": null}` unlinks it. Returns 400 when the collector has
  stored readings and none match `account_key`, 404 for an unknown collector, 409 for a revoked
  collector or when another account already watches that `(collector_id, account_key)`, and 503
  when usage analytics are off.
- `POST /api/usage/collectors/{id}/watch-account` with `{}` (or an empty body for legacy
  clients) or `{"account_key": "<instance id>"}` makes a new watch-only account for that
  collector instance; 409 when an account already watches that `(collector_id, account_key)` or
  the collector is revoked.
- Account JSON gains `watch`: `collector_id`, `account_key`, `collector_label`, `revoked`,
  `state` (null until a reading), `read_at`, `received_at` and `numbers_read_at` (when the
  numbers shown were read). `quota.plan` and `quota.plan_name` are the plan of the newest good
  reading (none when it carried none). `GET /api/usage/status` lists each collector's last `quota` reads
  (including `account_key` and `account_label` when present).

A credential file is watch-only when it has `"type": "antigravity"` and
`"quota_collector": "<collector uuid>"`. Non-default instances also store
`"quota_account": "<instance id>"`, and reported identities (such as the Google email read from
`agy`'s log) are stored separately in `"quota_label"` so explicit `user_name` overrides stay
intact and quota state is keyed by `(collector, account_key)`.
