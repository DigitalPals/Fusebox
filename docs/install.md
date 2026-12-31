# Installing and running Fusebox

The [README](../README.md#install) has a prompt that lets an AI agent do this for you. These are the steps by hand.

## Upgrading from 0.20.1 or earlier

- **Before replacing a Docker container**, pause incoming traffic and [back up the running database](moving.md#replacing-or-moving-a-docker-container). The old Compose file kept history inside the container. A new image can trigger replacement on the next `docker compose up -d`.
- **Remote Compose clients** need `FUSEBOX_BIND_HOST` set to the intended host IP in `.env`. Check the management and client keys first. The default binding is now loopback.
- **Monitoring** now treats an account with no available models as unavailable. Quota exhaustion can set `fusebox_account_ready` to 0 and `/readyz` to 503. Check `reason` and `not_ready` before treating this as a failed deployment. Use `/healthz` for liveness.
- **Before rolling back**, remove `codex-usage` from all named clients. Older binaries reject the field even when set to false.

## Get it and start it

**1. Get the binary.** Download it for macOS, Linux or Windows from [Releases](https://github.com/DigitalPals/Fusebox/releases/latest). The Linux builds need glibc 2.36 or newer (Debian 12, Ubuntu 24.04 or later), and `gh attestation verify <archive> -R DigitalPals/Fusebox` confirms a download was built here. Or build it with Rust 1.89 or newer:

```sh
cargo install --git https://github.com/DigitalPals/Fusebox
```

**Docker (amd64 and arm64).** Already running Fusebox? [Back up your history before replacing the container](moving.md#replacing-or-moving-a-docker-container). A config file mount alone leaves the usage database and client budgets in the old container.

For a new install, create two different keys. Docker forwards requests over its network, so even a local browser needs the dashboard management key. Save both keys from `data/config.yaml` in your password manager.

```sh
(
  set -euC
  umask 077
  mkdir -p data auths
  admin=$(openssl rand -hex 32)
  client=fbx_$(openssl rand -hex 24)
  cat > data/config.yaml <<EOF
management-key: "$admin"
named-clients:
  - id: local
    label: Local client
    key: "$client"
EOF
)
```

Start the container with a persistent data directory and publish the port on loopback.

```sh
docker run -d --name fusebox -p 127.0.0.1:8317:8317 \
  -e FUSEBOX_CONFIG=/data/config.yaml \
  -v ./data:/data -v ./auths:/root/.cli-proxy-api \
  ghcr.io/digitalpals/fusebox
```

For **new Compose installs** using the keys above, add `CLI_PROXY_CONFIG_PATH=./data/config.yaml` to `.env` before running `docker compose up -d`. Check that the source file contains your keys first.

**Existing Compose installs** should keep their original config path (default `./config.yaml`). Docker can leave an empty mount point in the data directory. Never switch to that placeholder as your config. Set `FUSEBOX_DATA_PATH` and `CLI_PROXY_AUTH_PATH` to change the default `./data` and `./auths` directories.

Compose binds all four ports to loopback. To allow remote clients after setting keys, set `FUSEBOX_BIND_HOST` to a host IP in `.env`. Only port 8317 changes. The OAuth callbacks stay local.

**2. Start it.**

```sh
fusebox
```

The first run writes a commented `config.yaml` in the current directory (or wherever `--config` or `FUSEBOX_CONFIG` points) and serves everything on `http://127.0.0.1:8317`. That address is also the dashboard.

**3. Add an account.** Click **Connect account** in the dashboard, or use the terminal:

```sh
fusebox login claude        # Claude Pro / Max / Ultra
fusebox login codex         # ChatGPT Plus / Pro / Team
fusebox login antigravity   # Google account with Antigravity
fusebox login xai           # SuperGrok / X Premium (shows a code to confirm)
fusebox login kimi          # Kimi Code (shows a code to confirm)
fusebox login meta          # Meta Muse (shows a code to confirm)
fusebox login devin         # Devin / Windsurf
fusebox login vertex --file key.json --location global   # Vertex AI service account
```

API keys (Anthropic, OpenAI, Gemini, Vertex, Kimi, xAI, Meta, OpenRouter, Ollama, …) can be added from the dashboard or in `config.yaml`.

## Coming from CLIProxyAPI

Your config, your sign-ins and your Docker setup carry over as they are.

**Docker.** Keep your `docker-compose.yml`, `config.yaml` and `auths/` folder. Add one line to the `.env` next to the compose file:

```sh
echo "CLI_PROXY_IMAGE=ghcr.io/digitalpals/fusebox:latest" >> .env
```

The default image keeps CLIProxyAPI's paths (`/CLIProxyAPI/config.yaml`, `/root/.cli-proxy-api`) and port, and `./CLIProxyAPI` still works inside the container. Because Fusebox puts `usage.sqlite3` beside `config.yaml` by default, keeping a single-file `/CLIProxyAPI/config.yaml` mount leaves the usage database in the container's writable layer where replacing the container will discard it. Before you start or recreate the container, add a persistent directory mount (such as `- ./data:/data`) to your compose file and set an explicit absolute container path in `config.yaml`:

```yaml
usage:
  database: /data/usage.sqlite3
```

For a first install, run `docker compose up -d`. Keep published ports on `127.0.0.1` unless you explicitly expose Fusebox on a server with a `management-key` and client keys set. If you already ran Fusebox in Docker without a persistent database mount, back up the usage database from the running container **before** replacing it — adding a new mount alone will not recover the old data:

```sh
docker exec fusebox /usr/local/bin/fusebox \
  --config /CLIProxyAPI/config.yaml \
  usage backup /root/.cli-proxy-api/usage-backup.sqlite3
docker stop fusebox
mkdir -p data && sudo cp -n auths/usage-backup.sqlite3 data/usage.sqlite3
```

Then add `- ./data:/data` and `usage.database: /data/usage.sqlite3` (or switch to `FUSEBOX_CONFIG=/data/config.yaml`), recreate the container with `docker compose up -d`, and verify your usage history before removing any backup copies. See [Moving Fusebox](moving.md#replacing-or-moving-a-docker-container) for full migration steps. To go back to CLIProxyAPI, delete the `CLI_PROXY_IMAGE` line.

**Binary.** Point it at your existing file: `fusebox --config /path/to/config.yaml`. CLIProxyAPI's flags work too: `-config`, `-claude-login`, `-codex-login`, `-antigravity-login`, `-kimi-login`, `-xai-login`, `-meta-login`, `-devin-login`, `-vertex-import`, `-no-browser`.

**Check before you switch.** The command lists accounts, named and shared key counts, the listening address and ignored settings without starting Fusebox. It warns if a non-loopback listener has no client keys. Anyone who can reach that port can then use your accounts. The warning leaves the exit code unchanged.

```sh
fusebox --config config.yaml check
```

| From CLIProxyAPI | |
| --- | --- |
| Credential files in `auth-dir` | Read and written in the same format, for every provider |
| `config.yaml` | Both layouts: v8 (`server:`, `access:`, grouped `api-keys:`) and the older flat one |
| Client keys, management key (plain or bcrypt-hashed), `allow-remote`, TLS, proxy, routing strategy, retries | Used as is |
| API keys for Claude, Codex, Gemini, Vertex, xAI, Meta and OpenAI-compatible providers | Used with their `base-url`, `proxy-url` (including `direct`), `headers`, model aliases, `prefix` and `excluded-models` |
| `oauth-model-alias`, `oauth-excluded-models`, per-file `prefix` and `model_aliases` | Used as is |
| Session affinity (`routing.session-affinity` or `session-affinity`) | Supported and on by default, with any routing strategy. See [coding sessions](routing.md#coding-sessions-and-prompt-caching). |
| Payload rules, plugins, Redis usage queue, weighted routing, the `/v0/management` API | Not supported. The built-in dashboard replaces the separate management panel. |

Changes made from the dashboard keep your file's layout, YAML comments, and settings this binary doesn't use, so you can switch back at any time. The rare layout that can't be edited in place, such as lists written without indentation, is rewritten instead, and the original is kept as `config.yaml.bak`.

`config.yaml` is read with YAML 1.2's core schema: `yes`, `on` and `017` stay strings, quoted values are always strings, a repeated key or a second document is an error, and `<<` is an ordinary key rather than a merge. Every file earlier releases loaded still loads, including sections Fusebox doesn't use that hold numeric keys, local tags or `.inf`. When the dashboard has to rewrite the file, it quotes strings other YAML readers could take for something else, such as `yes` or `017`, so CLIProxyAPI reads the same values.

Retiring an older Redis-based usage collector requires a compatible replacement and a database backup; see [production log follow-up](../notes/production-log-followup.md). Fusebox's native usage capture replaces that ingestion path.

### Compared with CLIProxyAPI

Fusebox is a smaller rewrite of [CLIProxyAPI](https://github.com/router-for-me/CLIProxyAPI), not a port.

| | Fusebox | CLIProxyAPI |
| --- | --- | --- |
| Language | Rust, one binary | Go |
| Dashboard | Built in | Separate web panel |
| Codex WebSockets | Yes, native relay | Yes |
| Claude, ChatGPT, Antigravity, Grok, Kimi, Meta, Devin sign-in | Yes | Yes |
| Vertex service accounts, API keys, OpenAI-compatible | Yes | Yes |
| Images, xAI video, Responses compaction | Yes | Yes |
| Go plugins, Redis usage queue | No | Yes |
| Credential files, config, Docker image layout, CLI flags | Compatible with CLIProxyAPI's | — |

Plugins are Go shared libraries loaded into CLIProxyAPI's process, and the Redis queue feeds its separate usage service. Neither applies to a single Rust binary that keeps its own stats.

## Running it on a server

Set `host: "0.0.0.0"`, a client for each machine or tool (`named-clients`, or the dashboard's Clients page), and a `management-key` for the dashboard. In Docker the dashboard also needs a `management-key`, because browser requests reach the container from outside `localhost`. Then keep it running, for example with systemd:

```ini
# /etc/systemd/system/fusebox.service
[Unit]
Description=Fusebox
After=network-online.target

[Service]
ExecStart=/usr/local/bin/fusebox --config /etc/fusebox/config.yaml
Restart=always
TimeoutStopSec=90s

[Install]
WantedBy=multi-user.target
```

To sign in accounts on a server, open the dashboard, click **Connect account**, approve in your browser, then paste the `localhost` URL the browser lands on (it won't load, which is expected). Grok, Kimi and Meta use device codes, so they work from anywhere with nothing to paste. `fusebox login <provider>` on the server works the same way.

On Ctrl-C or SIGTERM, Fusebox stops taking connections and tells open WebSockets to reconnect. By default it allows 10 seconds for requests in flight. It reserves the last second to record usage, so an unfinished stream ends after 9 seconds with a final error event. A waiting request gets 503 with `Retry-After: 1`. A WebSocket turn ends with its socket. The request history marks these as `server_shutdown`.

To change the wait for the next stop, set **Settings → Advanced → Server → Wait for requests at shutdown** or `shutdown-timeout` in the config. It accepts 0 through 3600 seconds. A value of 0 or 1 starts ending requests immediately. Saving sessions, cooldowns, refreshed credentials and the usage database can take additional time. Allow headroom in your service manager’s stop timeout. A longer wait on a single server can delay new connections during restarts.

**Keeping an eye on it.** `GET /healthz` answers while the process runs. `GET /readyz` answers 200 when at least one account can take requests and the usage database works, and 503 with the reason otherwise. The `not_ready` counts on a 503 distinguish accounts that need sign-in (`sign_in`), are disabled, paused, watch-only (`watch_only`), or have no known routable models (`no_models`, including pending discovery). These public counts contain no names or identifiers. A model-specific quota or cooldown blocks the account only if no other model can run. Client status and metrics use the same test.

`GET /metrics` serves Prometheus metrics (requests, tokens, each account's readiness, load and quota windows, faults, client spend, private Responses events left out per client program), with the dashboard's authentication: from localhost, or with the management key as a bearer token:

```yaml
scrape_configs:
  - job_name: fusebox
    metrics_path: /metrics
    authorization: { credentials: "<management-key>" }
    static_configs: [{ targets: ["127.0.0.1:8317"] }]
```

Metrics also expose separate input, cache-read, cache-write, output and reasoning counters across attempts, reported/unknown usage fields, preparation/header/first-content/total latency histograms, retry counts, WebSocket fallback reasons and exact embedding-cache statistics. Model/provider/transport series are bounded; session identifiers and prompt hashes are excluded. Reasoning is an output subset and must not be added to output again. See the [optimization implementation and measurements](efficiency-2026-10-20.md) and [context experiment guide](context-efficiency.md).

`log-format: json` (or `FUSEBOX_LOG_FORMAT=json`) writes one JSON object per line for log collectors. `fusebox usage backup ~/usage-backup.sqlite3` copies the usage database safely while Fusebox runs and checks the copy. `fusebox --version` names the commit it was built from.

**Docker without root.** The `-nonroot` tags (`ghcr.io/digitalpals/fusebox:latest-nonroot`) run as uid `65532` (gid `65532`) instead of root. Create `data/config.yaml` as above and save both keys before changing ownership. You may need sudo to read the file afterwards. Give uid `65532` ownership of both `data` and `auths`, and mount `/data` with `FUSEBOX_CONFIG=/data/config.yaml` plus sign-ins at `/home/nonroot/.fusebox`:

```sh
sudo chown -R 65532:65532 data auths
docker run -d --name fusebox -p 127.0.0.1:8317:8317 \
  -e FUSEBOX_CONFIG=/data/config.yaml \
  -v ./data:/data -v ./auths:/home/nonroot/.fusebox \
  ghcr.io/digitalpals/fusebox:latest-nonroot
```

Change `-p 127.0.0.1:8317:8317` to `-p 8317:8317` (or a specific host IP) only when you explicitly want wider server access. If you are migrating an existing `-nonroot` container that mounted `/home/nonroot/config.yaml` without `/data`, back up its database while it is still running before replacing it:

```sh
docker exec fusebox /usr/local/bin/fusebox \
  --config /home/nonroot/config.yaml \
  usage backup /home/nonroot/.fusebox/usage-backup.sqlite3
docker stop fusebox
mkdir -p data && sudo cp -n auths/usage-backup.sqlite3 data/usage.sqlite3
sudo cp config.yaml data/config.yaml && sudo chown -R 65532:65532 data auths
docker rename fusebox fusebox-old
```

Then start the new container with the `/data` command above, confirm your usage history appears, and remove the old container (`docker rm fusebox-old`). The default tags keep CLIProxyAPI's layout (root, `/CLIProxyAPI`), so they stay a drop-in.

## HTTPS with Tailscale, nginx or Caddy

Installing the dashboard as an app and push notifications need HTTPS. Either give Fusebox a certificate (`tls`, see [configuration](configuration.md)) or keep it on `127.0.0.1` and put an HTTPS proxy in front. **Behind any proxy, set a `management-key`:** a proxy on the same machine connects from `127.0.0.1`, which Fusebox would otherwise trust as local. Fusebox recognises Tailscale, nginx and Caddy by the `X-Forwarded-For` header they add, asks them for the key, and takes the client's address from that header. A proxy that forwards raw TCP adds nothing; give it `proxy-protocol-port` instead ([Source addresses](source-addresses.md)). Add clients too, unless everyone who can reach the proxy may use your accounts.

What Fusebox trusts by address alone (the dashboard without a `management-key`, the proxy without client keys on `127.0.0.1`) is refused to web pages: a request whose `Origin` names another site, or that arrives directly with a `Host` naming anything other than this machine, gets a 403, so a site you visit can't reach your accounts or settings. Tools on this machine, and pages served from `localhost`, are unaffected. Five wrong management keys lock that address out, from 30 seconds doubling up to 15 minutes; behind a proxy that names the client, that is the client's address, not the proxy's.

**Tailscale.** With [HTTPS certificates](https://tailscale.com/kb/1153/enabling-https) enabled for your tailnet, this serves Fusebox at `https://<machine>.<tailnet>.ts.net` to your tailnet only:

```sh
tailscale serve --bg 8317
```

If Fusebox itself serves HTTPS with its own certificate, point Tailscale at it with `tailscale serve --bg https+insecure://127.0.0.1:8317`. `tailscale funnel` would put the dashboard on the public internet; don't, unless you mean to.

**nginx.** Pass websocket upgrades (the dashboard's live view, Codex), don't buffer streamed responses, and allow long streams and large requests:

```nginx
server {
    listen 443 ssl;
    server_name fusebox.example.com;
    ssl_certificate     /etc/letsencrypt/live/fusebox.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/fusebox.example.com/privkey.pem;

    location / {
        proxy_pass http://127.0.0.1:8317;
        proxy_http_version 1.1;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection $connection_upgrade;
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_buffering off;
        proxy_read_timeout 600s;
        proxy_send_timeout 600s;
        client_max_body_size 256m;
    }
}

# in the http block:
map $http_upgrade $connection_upgrade { default upgrade; '' close; }
```

**Caddy** gets a certificate and handles all of that by itself:

```caddy
fusebox.example.com {
    reverse_proxy 127.0.0.1:8317
}
```

The dashboard sends its key in the live view's URL (browsers can't set headers on a websocket), so it can appear in the proxy's access log; keep that log private or turn it off for this site.

## Credentials and older installs

**Where are my credentials stored?** In `auth-dir`, one JSON file per account, replaced atomically and readable only by you (`0600`) from the moment it is written. On Windows, files take the permissions of their folder, so keep `auth-dir` inside your user profile, which other users can't read. It defaults to `~/.fusebox`; if that doesn't exist but `~/.cli-proxy-api` (CLIProxyAPI's directory, and this project's before it was renamed) does, that one is used and the server says so at startup. Setting `auth-dir` always wins. Nothing leaves your machine except requests to the providers you use.

**Claude sign-in fails or gets blocked.** Some Anthropic endpoints sit behind bot protection that CLIProxyAPI works around with a browser TLS fingerprint. Fusebox uses standard rustls. If token exchange fails for you, please open an issue with the error from the dashboard.

**I used this project when it was called CLIProxyAPI-Rust.** Everything keeps working. The old `CLIPROXYAPI_RUST_CONFIG` and `CLIPROXYAPI_RUST_DEFAULT_HOST` variables are still read (the new names are `FUSEBOX_CONFIG` and `FUSEBOX_DEFAULT_HOST`), the `x-cliproxy-*` session headers are still accepted, `~/.cli-proxy-api` is still found, and the dashboard moves its saved preferences over. Rename the binary in your scripts from `cliproxyapi-rust` to `fusebox`, and Codex's `env_key` to `FUSEBOX_KEY` if you like.
