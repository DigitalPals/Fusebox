# Tools, endpoints and models

## Connect your tools

In a client's panel on **Clients**, choose a tool and a model, then copy or download its setup. Fusebox includes reported context/output limits and image support where the client accepts them. The picker respects each named client's allowed models and keeps the exact public alias or prefix. Unknown capabilities stay marked unknown; Zed asks for a documented context limit before generating settings.

Codex setups can use `/v1/codex/models.json?model=<public-model-id>` when discovery has supplied a complete Codex model template. The endpoint uses the same client authentication and allowed-model policy as `/v1/models`, preserves the provider's tools/instructions/reasoning metadata, and removes upgrade links that would bypass the alias. It filters incompatible minimum client versions and enforces Codex's 1 MiB catalog limit. Merge the downloaded TOML's top-level settings before its provider table and restart Codex. An existing `model_catalog_json` setting takes precedence over the remote catalog; remove it to use Fusebox's catalog. See the [official gateway documentation](https://learn.chatgpt.com/docs/enterprise/roll-out-a-gateway#distribute-a-local-catalog).

**Claude Code**

```sh
export ANTHROPIC_BASE_URL=http://127.0.0.1:8317
export ANTHROPIC_AUTH_TOKEN=<this machine's client key, or anything if you have no clients>
claude
```

Want GPT in Claude Code? `export ANTHROPIC_MODEL=gpt-6-astra`.

Turn on "Limits in Claude Code" in the setup to get the key in the form Claude Code reads as a gateway's. When the Claude accounts are out of quota, it then says which limit was hit and when it resets, instead of a plain API error. See [Routing](routing.md).

**Codex** in `~/.codex/config.toml`

```toml
model = "gpt-6-astra"
model_provider = "fusebox"

[model_providers.fusebox]
name = "Fusebox"
base_url = "http://127.0.0.1:8317/v1"
# Optional: for a named client with usd-per-month and codex-usage: true.
# Codex requires HTTPS or a loopback address (127.0.0.1, localhost, [::1]).
# usage_url = "http://127.0.0.1:8317/v1/usage/me"
wire_api = "responses"
env_key = "FUSEBOX_KEY"   # only needed once you have clients
```

When `usage_url` is set, Codex `/status` displays Fusebox's API list-price estimate against the client's `usd-per-month` cap for the server's local calendar month (not provider invoice billing).

**OpenAI SDK**, or any tool with a custom OpenAI base URL

```python
from openai import OpenAI

client = OpenAI(base_url="http://127.0.0.1:8317/v1", api_key="<key>")
client.chat.completions.create(
    model="claude-sonnet-5-5",
    messages=[{"role": "user", "content": "Hello"}],
)
```

**curl**

```sh
curl http://127.0.0.1:8317/v1/messages \
  -H "x-api-key: <key>" -H "content-type: application/json" \
  -d '{"model": "gemini-3.8-flash", "max_tokens": 512, "messages": [{"role": "user", "content": "Hello"}]}'
```

## Endpoints

| Endpoint | Speaks |
| --- | --- |
| `POST /v1/chat/completions` | OpenAI Chat Completions |
| `POST /v1/responses` · `GET /v1/responses` (WebSocket) | OpenAI Responses |
| `POST /v1/responses/compact` | Responses compaction (ChatGPT, xAI) |
| `POST /backend-api/codex/responses` (+ WebSocket) | Codex's native path |
| `POST /v1/messages` · `POST /v1/messages/count_tokens` | Anthropic Messages |
| `POST /v1beta/models/{model}:generateContent` · `:streamGenerateContent` | Gemini |
| `POST /v1/images/generations` · `POST /v1/images/edits` (JSON or multipart) | OpenAI Images |
| `POST /v1/videos/generations` · `/edits` · `/extensions` · `GET /v1/videos/{id}` | xAI video |
| `POST /v1/completions` | Legacy OpenAI completions |
| `POST /v1/embeddings` | OpenAI embeddings, from OpenAI, OpenAI-compatible, Gemini and Vertex keys |
| `GET /v1/models` · `GET /v1beta/models` | Model lists, model groups included (`?client_version=...` and `GET /backend-api/codex/models` return Codex's model catalog format) |
| `GET /muse-code/models` · `GET /muse-code/config` · `POST /muse-code/search` | Muse Code's own catalog, settings and web search, passed to Meta with a Meta account's key |
| `GET /v1/fusebox/status` | Pool-level quota status for client keys (`?format=line` for one text line) |
| `GET /v1/usage/me` | Monthly USD list-price estimate and budget for opted-in named clients (Codex `usage_url`) |

Clients authenticate with `Authorization: Bearer`, `x-api-key`, `x-goog-api-key` or `?key=` (`GET /v1/usage/me` accepts `Authorization: Bearer` only).

`GET /v1/fusebox/status` answers any client key (collector keys excluded) with pool-level status only — combined quota pools, ready/cooling account counts and next resets, with no account ids, labels or emails — so a status line or a coding agent can check how much quota is left before starting work. `?format=line` returns one text line such as `claude week 31% · 4/5 accounts ready`, ready for a Claude Code `statusLine` command: `curl -s -H "authorization: Bearer $FUSEBOX_KEY" "http://127.0.0.1:8317/v1/fusebox/status?format=line"`. A status read is not a request: it ignores model lists, programs, rates and budgets, and is never recorded in usage. A named client's expiry and address list still apply.

`GET /v1/usage/me` is an opt-in endpoint for Codex's `usage_url` setting. It answers only a named client with `codex-usage: true` and a configured `usd-per-month` cap, authenticated via `Authorization: Bearer <client-key>` (query tokens `?key=`, shared keys, open access, collector keys, management keys, and unopted named clients are refused). A named client's `expires` date and `addresses` allowlist still apply. Like the status endpoint, this read ignores inference-only restrictions such as `user-agents` and model lists. Responses send `Cache-Control: no-store` and no permissive CORS headers, and reads never consume inference rate limits, token/spend budgets, request counters, or provider calls—so the endpoint stays readable even when the client is at or over its limits. Amounts are Fusebox's API list-price estimates formatted from integer nano-dollars, using the same in-memory budget snapshot and `reached` decision as inference admission and server-local month boundaries (including DST). It returns `503` (never a partial `$0`) when accounting is disabled, unavailable, refreshing, stale (`Retry-After` is sent only for temporary refresh or staleness), or has unpriced requests this month, and `422` if `usd-per-month` cannot be represented accurately in Codex's USD decimal format. Codex requires `usage_url` to be HTTPS or loopback (`127.0.0.1`, `localhost`, `[::1]`). Enabling `codex-usage: true` adds a field under `named-clients` that older Fusebox versions reject (it is omitted when `false`).

Embeddings accept `encoding_format: float` (default) or `base64`; base64 encodes little-endian float32 values. Google adapters preserve input order, split Vertex batches to one text for Gemini embedding models or five for older text embedding models, and disable automatic truncation. A failed later chunk returns an error without replaying completed chunks; their usage is still recorded. Gemini embedding token counts are labelled estimates in the usage database. Models without a known price remain unpriced and cannot be treated as free by monthly budgets.

Google embedding chunks run sequentially by default. `embeddings.concurrency` enables 1–16 chunks at once; Requests shows account attempts separately from chunks. `embeddings.cache-seconds` enables exact in-memory result reuse (default `0`, off), isolated by client, account credential identity, resolved model and every request option. `embeddings.cache-bytes` caps serialized results (default 16 MiB, at most 1,000 entries); memory overhead is additional. Hits return `fusebox_cache_hit: true` and zero provider usage. Changing these settings clears the result cache. These controls are under Connections in Config.

JSON API requests and multipart image edits support `Content-Encoding: gzip` or `zstd`, as well as uncompressed bodies. Authentication runs before decompression; both compressed and decoded bodies are limited to 256 MiB. Unsupported or stacked encodings return 415, malformed compressed bodies return 400, and oversized bodies return 413. Encoding and JSON validation failures appear in request statistics and logs without a provider attempt.

## Request history and session assignments

These endpoints require management access.

- `POST /api/usage/requests` accepts a JSON filter. For example, `{"q":"claude","outcome":"retried"}` finds retries. `GET` accepts the same query parameters. Optional fields are `q` (up to 128 bytes), `account` (account id), `since` (start time in Unix milliseconds), `before` (the previous page’s `next` cursor) and `outcome` (`success`, `failed`, `unknown`, `cancelled`, `shutdown` or `retried`). The latest 50 matching completions appear in `items`. Each includes a routing timeline with usage attempt IDs when available. `total`, `outcomes`, `accounts` and `failures` summarize matches across pages. `dropped` counts known history losses since startup. See [retention and coverage](dashboard.md#activity).
- `GET /api/accounts/{id}/activity` returns the current sessions. Pass one or more of their opaque `assignment` values in `{"assignments":["…"]}` to `POST /api/accounts/{id}/sessions/release`. To release all, pass every assignment shown. The response counts `released`, `active` and `changed` sessions. Stale selections cannot release newer assignments. The endpoint returns 409 if none still match.

## Usage forecast

`GET /api/usage/forecast?timezone=Europe/Amsterdam` says where usage is heading: today's cost by midnight, this month's cost, each named client's month and budget, and what every subscription limit likely has left when it resets. It takes the management key, like the other `/api/usage` reads; days and hours are those of `timezone` (UTC without one, 400 for an unknown one). Money is in nanodollars at API list prices, and `so_far` matches `/api/usage/dashboard` for the same day or month.

```json
{
  "ready": true, "reason": null, "history_days": 28, "generated_at_ms": 1798362000000, "timezone": "Europe/Amsterdam",
  "day": { "date": "2026-12-27", "kind": "weekend", "so_far": 41000000000, "likely": 63000000000, "low": 55000000000, "high": 80000000000, "usual": 60000000000,
    "hours": [{ "hour": 0, "at_ms": 1798326000000, "used": 900000000, "usual": 800000000, "ahead": 0 }] },
  "month": { "month": "2026-12", "so_far": 1500000000000, "likely": 1750000000000, "low": 1690000000000, "high": 1830000000000,
    "days": [{ "date": "2026-12-27", "ahead": 22000000000 }] },
  "clients": { "laptop": { "so_far": 90000000000, "likely": 100000000000, "out_at": "2026-12-30T14:00:00+00:00", "blocked": false } },
  "limits": { "file:claude-work.json": [{ "name": "week", "model": null, "resets_at": "2026-12-31T01:40:00+00:00", "used": 58.0,
    "left_at_reset": 12.4, "low": 0.0, "high": 25.1, "out_at": null, "ahead": [[1798362000000, 58.0]], "readings": [[1798200000000, 21.0]] }] }
}
```

- **What is usual:** for each hour, the average cost of the last seven full days of the same kind: work days (Monday to Friday) or weekend days, days without use included, from the first full day of use on. With fewer than three of that kind, the last seven days of any kind. Today never counts toward its own average. `kind` says which kind today is: `work` or `weekend`.
- **Today:** what is spent, plus what is usual for the rest of the day, at today's level. The level is how busy today has been against usual (between a third and three times as busy), and counts for more as more of a usual day has passed. `low` and `high` are what the quietest and the busiest of those seven days still used after this moment, lower on a quiet day and higher on a busy one. `hours` has 23 or 25 entries when the clocks change; `ahead` is what is still expected in that hour.
- **This month:** what is spent, the rest of today, and what is usual for each day to the end of the month by its own kind (`days`, today first). `low` and `high` follow the quietest and busiest of the last four weeks.
- **`clients`:** each named client by its own habits, up to its `usd-per-month`. `out_at` is when the budget is likely reached this month; null when it isn't, or already was. `blocked` is true while requests are refused for the budget (reached, or a request without a known price). What a client can't use any more isn't in the day's and month's forecast either. The budget goes by its own count, which includes every attempt and the server's calendar month: where that ends within an hour of `timezone`'s, the hour counts from then.
- **`limits`:** for every account, the windows that can be forecast. The window's own use says how fast it goes and the provider's usual hours say when, so use outside Fusebox counts too. The windows before it weigh in, less as more of this one has passed. `ahead` walks from now to the reset, by the hour (15 minutes for windows of a day or less), and ends at 100 at `out_at` when it runs out. While another limit that counts the same models is used up, nothing is expected until it resets: a used-up 5-hour limit pauses the week, but Gemini's on Antigravity doesn't pause the Claude and GPT group's, nor a model's own week the account's. `used` is the latest reading, so the forecast follows a jump at once. `readings` are what the provider reported in this window: the first of each hour and the latest. A window cleared before its reset, by a banked one, counts from then. A window is left out when it has no reset time, has reset, is used up or hasn't started, or when under a tenth of its usual activity has passed and no earlier window is known. Accounts that are switched off, watch-only, signed out or on hold have an empty list.

`ready` is false, `day` and `month` are null and the lists are empty with fewer than three whole days of history (`"reason": "history"`), with usage tracking off (`disabled`) or when its database can't be opened (`unavailable`). The averages, and the month up to yesterday, are read at most every 15 minutes; today is always current. These are estimates: they don't know about a holiday, a new project, or a limit that will hold up another one.

## Providers

| Provider | Sign-in | Models | Speaks upstream |
| --- | --- | --- | --- |
| Claude | OAuth (Pro / Max / Ultra) or API key | `claude-*` | Anthropic Messages |
| Codex / ChatGPT | OAuth (Plus / Pro / Team) or OpenAI API key | `gpt-*`, `o*`, `codex-*`, `gpt-image-*` | Responses (+ WebSocket) |
| Gemini | API key | `gemini-*`, `gemma-*` | Gemini |
| Vertex AI | Service account or express API key | `gemini-*`, `imagen-*` | Gemini |
| Antigravity | Google OAuth | Gemini and Claude models such as `gemini-4-neon-high`, `claude-opus-5-5-high` | Cloud Code (Gemini) |
| Grok (xAI) | Device code (SuperGrok / X Premium) or API key | `grok-*`, `grok-imagine-*` | Responses |
| Kimi | Device code (Kimi Code) or API key | `kimi-*` | Chat, Anthropic or Responses, whichever the client speaks |
| Meta | Device code or API key | `muse-*` | Responses |
| Devin | OAuth (Devin / Windsurf) | Claude, GPT, Gemini, Grok, Kimi, GLM, DeepSeek and SWE models | Connect protobuf |
| OpenAI-compatible | API key or none (OpenRouter, Ollama, LM Studio, vLLM, …) | whatever you list, with optional aliases | Chat Completions |

Model names are forgiving: `gpt-6-1-sol` finds `gpt-6.1-sol`, and `gemini-3-8-flash` finds Antigravity's `gemini-3.8-flash-high` when that's the account you have.

When more than one provider has a model, the vendor's own accounts answer first and Antigravity or Devin take the overflow when those are rate limited. To choose a provider yourself, prefix the model: `antigravity/claude-sonnet-5-5`, `devin/gpt-6-astra`, `vertex/gemini-3.1-pro`.

## New models

For [Claude Sonnet 5.6](https://platform.claude.com/docs/en/models/sonnet-5-6/overview), request `claude-sonnet-5-6` or `claude-sonnet-5.6`. Use the hyphenated ID in explicit model lists. It has a 1M context window and a 128K output limit. [Prices](https://platform.claude.com/docs/en/about-claude/pricing) match Sonnet 5.5. The default effort drops from `high` to `medium`. Adaptive thinking is always on, so Fusebox translates `none`, `disabled` and `between_tools` to low effort. Keep earlier turns unchanged when replaying signed thinking. See [Anthropic’s migration guide](https://platform.claude.com/docs/en/models/sonnet-5-6/migration-guide) for tool and structured output changes.

For [Claude Opus 5.6](https://platform.claude.com/docs/en/models/opus-5-6/overview), request `claude-opus-5-6` or `claude-opus-5.6`. Include the hyphenated ID on keys with an explicit model list. The model has a 1M context window and a 128K output limit. Adaptive thinking is always on. Effort defaults to `medium` and ranges from `low` to `max`. Fusebox uses low effort for `none` and removes Fast mode requests on Claude accounts.

Review [Anthropic’s migration guide](https://platform.claude.com/docs/en/models/opus-5-6/migration-guide) before switching. Anthropic requires 30-day retention unless your organization qualifies for zero data retention. Keep earlier messages, tools and system prompts unchanged when replaying signed thinking. Check the native stop reason for `schema_enforcement_failed` before using structured output.

For [GPT-6.3 Astra](https://developers.openai.com/api/docs/models/gpt-6.3-astra), request `gpt-6.3-astra` or `openai/gpt-6-3-astra` with an eligible Codex account or OpenAI API key. If the key has an explicit model list, include the new ID. Choose `low`, `medium`, `high`, `xhigh` or `max`, for example `gpt-6.3-astra(high)`. Fusebox maps `none` and `minimal` to `low`. For Fast mode, use `service_tier: "fast"` in Responses. Remove Ultrafast, Flex and Pro settings when switching to this model.

A [model support review dated 2026-10-27](model-support-2026-10-27.md) adds GPT-6.1 Terra and verified releases from the other providers, with their request compatibility rules and source evidence.

A model a provider releases after your Fusebox version usually works straight away: requests go by name family, so `claude-*` reaches Claude, `gpt-*` reaches Codex, `gemini-*` Gemini, and so on.

Fusebox also asks the providers what they serve, so new models show up in `/v1/models` and on the dashboard by themselves. Signed-in Claude, Codex and Antigravity accounts each fetch their model list once every 6 to 7 hours, retrying after 15 minutes (then 30, 60, …) when that fails. The lists are kept in `<auth-dir>/.model-lists.state`, so a restart fetches nothing. Codex marks a changed list on its ordinary responses, which brings that account's next check forward, but never to within 10 minutes of the last one. Claude's list also says whether a model can turn thinking off and which effort levels it takes, and requests follow it. Google offers each Antigravity account its own models (asked for with the account's Cloud project), so once an Antigravity account has reported its list it serves only those and your `extra-models`; until then the built-in list stands in. When Google still answers 404 "Requested entity was not found" for a model, Fusebox tries another account and drops that model from this one until the next check, also for requests that name Antigravity (`antigravity/<model>`). This is not a cooldown: the account keeps serving its other models. A model you add under `extra-models` for Antigravity stays there until every Antigravity account serves it on its own. A credential file that is signed in as another Google account starts with a fresh list.

For everything else (Gemini, Grok, Kimi, Meta, Devin, API keys), or when you don't want to wait, use **Add model** on the Models page, or the `+ Add` chip at the end of a family. It writes the model to `extra-models` in `config.yaml`:

```yaml
extra-models:
  claude: [claude-opus-6]
```

Every account of that provider then serves and lists it, apart from API keys with their own `models` list. Once a Fusebox release or the provider's model list includes it, Fusebox removes the entry from `config.yaml` and says so on the Models page. **Check Claude and Codex for new models** in the Add model form schedules eligible signed-in Claude and Codex accounts, skipping any checked in the last 10 minutes. Manual and automatic checks share four slots. If another check is already running, the form says so and its results appear automatically when it completes.

## Model capabilities

Discovery retains provider-reported context and output token limits, input/output modalities, tool support, and reasoning levels. `/v1/models`, `/v1beta/models`, and the dashboard expose known values. Metadata follows the actual upstream model through aliases and prefixes. A shared model name or fallback group uses the smallest limits and common capabilities across all its possible routes; an unreported route leaves that information unknown.

For custom models, use **Correct what it can do** in the model's panel, or `model-capabilities` in `config.yaml`. Overrides apply to the exact public model ID and update client setup and model lists. Removing an override restores discovery. These are client metadata; they do not change the provider's actual limits or add capabilities to a model.

```yaml
model-capabilities:
  team/coding:
    context_window: 128000
    max_output_tokens: 16000
    input_modalities: [text, image]
    tool_calling: true
```

## Reasoning effort, from the model name

Append an effort level or a token budget to any model:

```text
gpt-6-astra(high)                  effort level
claude-opus-5-5(max)               adaptive thinking at max effort
claude-sonnet-4-5-20250929(16000)  thinking budget in tokens
gemini-2.5-pro(0)                  thinking off
devin/claude-opus-5-5(high-fast)   Devin fast mode at high effort; (fast) uses the default effort
```

## Images

```sh
curl http://127.0.0.1:8317/v1/images/generations \
  -H "authorization: Bearer <key>" -H "content-type: application/json" \
  -d '{"model": "gpt-image-2", "prompt": "a lighthouse at night, film photo", "size": "1536x1024"}'
```

`gpt-image-*` runs on a ChatGPT account through Codex's image tool (or an OpenAI key), `grok-imagine-*` on xAI, `imagen-*` on Vertex, and Gemini image models such as `gemini-3.1-flash-image-preview` on Gemini, Vertex or Antigravity. Image models also work in chat: the picture comes back as an image part in whatever format the client speaks.
