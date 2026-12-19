# Moving Fusebox to another machine

Fusebox keeps everything in files, so moving an installation is a copy, not
an export. There is deliberately no `fusebox backup` command for the whole
state: one archive holding every refresh token, API key and webhook URL is
exactly the file you least want lying around.

For Docker, [take the database snapshot while the old container is still running](#replacing-or-moving-a-docker-container), then stop it.

## Stop first

Stop the Fusebox process on the source machine, and do not start the copy
while the original still runs. Two instances must never share one set of
credentials: OAuth refresh tokens rotate, so whichever instance refreshes
second is told its token is revoked and the account is taken out of rotation
until it is signed in again. Run one proxy per auth directory.

## Copy these

1. **`config.yaml`** — the file `--config`, `FUSEBOX_CONFIG` (or the older
   `CLIPROXYAPI_RUST_CONFIG`) or the working directory points at. It holds
   client keys, API keys, webhook URLs and all settings.
2. **The `auth-dir` directory, whole.** The `*.json` files are the sign-ins.
   The dotfiles next to them are part of the installation, not caches. Some
   are relearned when missing; others are not, and losing those changes what
   Fusebox does:
   - `.disabled-api-keys.state` — the Enabled switches of API-key accounts
     (no keys in it). **Not relearned:** an API-key account you switched off,
     say because its key leaked, serves again.
   - `.web-push.state` — the web-push signing key and device subscriptions.
     **Not relearned:** installed apps and browsers stop receiving
     notifications until they subscribe again.
   - `.banked-resets/`, `.window-starters/` — journals of banked-reset and
     window-starter operations. **Not relearned:** an operation that hadn't
     settled is forgotten and may be made again.
   - `.cooldowns.state` — account cooldowns and refresh holds. Lost, they
     lift early: accounts are tried again, and one held out after failed
     refreshes is retried.
   - `.quota-attribution.state` — which clients and sessions used each quota
     window. Lost, it starts again.
   - `.routing-sessions.state` — coding-session account assignments. Lost,
     sessions move accounts and lose their prompt caches.
   - `.quota.state` — last quota readings, including confirmed no-5h-limit
     findings. Relearned from the next readings.
   - `.model-lists.state`, `.client-addresses.state` — fetched model lists and
     the addresses client keys were seen from. Relearned.
3. **The usage database**, if Usage & Costs is on. Copy it with its own
   command rather than copying the live file:
   `fusebox --config <path> usage backup <file>` writes a consistent
   snapshot. Put the snapshot where the new installation's config expects the
   database.
4. **Files the config names**: the TLS certificate and key if `tls` is
   configured, and the Apple push key (`apns.key-file`, a `.p8` file) if push
   notifications go through APNs directly.

Paths in `config.yaml` (`auth-dir`, the TLS files, `apns.key-file`, the usage
database) are used as written. Relative ones follow the config file; absolute
ones must exist on the new machine too, or be edited before the first start.

## Then

Start Fusebox on the new machine with the same `--config`. Run
`fusebox --config <path> check` first if you want to see what it found
without starting the server. Clients keep working unchanged once they point
at the new address: the client keys, named clients and model names all come
from `config.yaml`.

Keep the copies private while they travel and after they arrive. The auth
directory and `config.yaml` together are every account you connected.
Delete transfer copies you no longer need.

## Replacing or moving a Docker container

If a Docker container only mounts `config.yaml` and the sign-in directory,
Fusebox writes `usage.sqlite3` (along with its `-wal`, `-shm` and `.lock`
sidecars) and any `config.yaml.bak` into the container's writable layer. A
container restart keeps those files, but **removing or replacing the container
discards them**, including the history used for client budget totals. Adding a
new mount after the fact will not recover data from the old container — back up
the database **before** stopping and replacing it.

Pause incoming traffic and let active requests finish before taking the snapshot.
The Fusebox images are distroless (there is no shell inside), so invoke
`/usr/local/bin/fusebox` directly with absolute container paths and write the
snapshot into an already-mounted directory (such as the auth directory) while
the old container is still running. `usage backup` checks the snapshot's
integrity and refuses to overwrite an existing file.

**Default image** (`/CLIProxyAPI/config.yaml`, `/root/.cli-proxy-api`):

```sh
docker exec fusebox /usr/local/bin/fusebox \
  --config /CLIProxyAPI/config.yaml \
  usage backup /root/.cli-proxy-api/usage-backup.sqlite3
```

**Nonroot image** (`-nonroot`, uid `65532`, `/home/nonroot/config.yaml`, `/home/nonroot/.fusebox`):

```sh
docker exec fusebox /usr/local/bin/fusebox \
  --config /home/nonroot/config.yaml \
  usage backup /home/nonroot/.fusebox/usage-backup.sqlite3
```

(If the container already uses `FUSEBOX_CONFIG=/data/config.yaml`, pass
`--config /data/config.yaml` and write the snapshot to
`/data/usage-backup.sqlite3`.)

Then switch to a persistent `/data` mount before discarding the old container:

1. **Stop the old container** (`docker stop fusebox`, or stop your Compose
   service) so no new requests write after the backup. Keep the snapshot safe. Compose may remove the old container as soon as you run `up -d`.
2. **Copy the snapshot from `auths/`** into `./data/usage.sqlite3` (start with a fresh data directory and keep the original snapshot until verification):
   ```sh
   mkdir -p data
   sudo cp -n auths/usage-backup.sqlite3 data/usage.sqlite3
   ```
3. **Prepare the persistent layout** using absolute container paths:
   - **New `/data` layout (`docker run` or `-nonroot`):** put `config.yaml` in
     `./data/config.yaml`, pass `-e FUSEBOX_CONFIG=/data/config.yaml` and
     `-v ./data:/data`, and keep the sign-in mount (`/root/.cli-proxy-api` for
     default, `/home/nonroot/.fusebox` for `-nonroot`). For `-nonroot`, give
     uid `65532` ownership of everything mounted:
     `sudo chown -R 65532:65532 data auths`.
   - **Repository `docker-compose.yml`:** mounts `./data:/data` with
     `FUSEBOX_CONFIG=/data/config.yaml` while preserving `CLI_PROXY_CONFIG_PATH`
     (`./config.yaml`) and `CLI_PROXY_AUTH_PATH` (`./auths`). Keep pointing to the real host config. Docker can leave an empty file under the mount in `./data`. Check for both keys before changing paths.
   - **Existing CLIProxyAPI compose file:** keep `/CLIProxyAPI/config.yaml`, add
     `- ./data:/data`, and set `usage.database: /data/usage.sqlite3` in
     `config.yaml` (always use absolute container paths in Docker).
4. **Start the replacement container** (with `docker run`, rename the stopped
   container first with `docker rename fusebox fusebox-old` so you can still
   fall back to it). Confirm usage history and client spend appear in the
   dashboard, then remove the old container (`docker rm fusebox-old`) and any
   extra backup copies.

When moving a Docker setup to another machine, keep the old container stopped,
copy `config.yaml`, the whole `auths/` directory (including dotfiles), the
`usage backup` snapshot and any TLS or APNs files, then start only the new
container.
