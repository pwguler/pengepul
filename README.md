# pengepul

Run your own API relay for your AI subscriptions. Log in your Claude, ChatGPT/Codex and Grok
accounts once and every request is served from the pool, so your harness runs on your
subscription instead of a per-token key.

- Pools several subscription accounts per provider and hands new conversations to the account
  your `priority:` prefers, or to each account in turn with `rotation:`, while a running
  conversation keeps the account holding its cache.
- Serves your subscription inside openclaw and hermes, with no API key.
- Relays any OpenAI-compatible API (groq, openrouter, deepseek, ...) through the pool.
- Exposes the pool as a REST API, local or networked, for your own tools.

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/pwguler/pengepul/main/scripts/install.sh | sh
```

Linux x86_64 and macOS on Apple silicon. `pengepul update` installs the most recent
release (`--check` reports it without installing); both verify the published checksum.
From source: `cargo install --git https://github.com/pwguler/pengepul.git --locked`.

## Quickstart

```sh
pengepul login --provider anthropic # authorize an Anthropic account
pengepul login --provider codex # authorize a ChatGPT/Codex account
pengepul login --provider grok # authorize a grok.com account
pengepul login --provider antigravity # authorize a Google AI Pro/Ultra account
pengepul serve # binds 127.0.0.1:8317
pengepul serve --host 0.0.0.0 --port 8317 # reachable across your network
```

Log in more than once per provider to pool accounts; each new conversation goes to the
account of smallest `priority:` (default `0`, smaller is preferred), then to the one whose
weekly quota resets soonest. Accounts without a reading sort last. Codex skips the weekly
comparison. The account key breaks the final tie. A conversation stays on the account that holds its cache
while that account can serve. A pool set to round-robin (`rotation: { anthropic: round-robin }`
in `config.yaml`) reads no `priority:` and hands each new conversation to the next account in
turn instead. A grok
account serves `grok-4.6` and `grok-4.5`, each with a 500k context window, named bare or
as `grok/grok-4.6`. An antigravity account serves the Google Antigravity catalog as the
upstream lists it — `gemini-4-neon-low`, `-medium`, `-high` and `-xhigh`, the other
Gemini 4 and Gemini 3 ids, and Claude and GPT-OSS models. Model ids reach the vendor as
written, so the effort tier is part of the name: there is no bare `gemini-4-neon`.

A model id without a provider prefix goes to the company that makes the model:
`claude-*` to anthropic, `gpt-*`, `o<digit>*` and `codex-*` to codex, `gemini-*` to
antigravity, `grok-*` to grok. It never falls through to another provider. When that
pool has no account, the relay answers 404 with what to do: use a prefixed id another
provider serves it under, or log in (`claude-opus-5 is not served by anthropic: no
anthropic account; run pengepul login --provider anthropic`). When the maker's fetched
list lacks the id while another provider lists it, the 404 names those prefixed ids, for
example `gpt-oss-120b-medium is not served by codex; use antigravity/gpt-oss-120b-medium`.
The maker's list counts a dated release and its dateless alias as one model, so
`claude-haiku-4-5` stays with anthropic when anthropic lists `claude-haiku-4-5-20251001`;
an id that no other provider lists always goes to the maker, which answers for it. Only
ids your `allow:` lists admit are offered. So the Claude and GPT-OSS models of an
antigravity account are named with their prefix, `antigravity/claude-sonnet-5-5-low` or
`antigravity/gpt-oss-120b-medium`. A prefixed id goes to that provider exactly, and an id
of no known maker goes wherever the live catalogs list it. An upstream 404 (a model the
upstream does not have) is passed to the client and never cools the account.
Credentials live in `~/.pengepul` (`0600`); a running relay picks up a
fresh login on restart or `pengepul accounts --reload`. Read the key clients use with
`pengepul config api-key`. That key alone guards your subscriptions, so keep it secret and
prefer a trusted network or an SSH tunnel.

### OpenAI-compatible endpoints

Point the pool at any service speaking the OpenAI API. One command registers the
endpoint and saves its key; address its models as `<provider>/<model>`:

```sh
pengepul login --provider openrouter \
  --base-url https://openrouter.ai/api/v1 --key $OPENROUTER_API_KEY
systemctl --user restart pengepul   # or: pengepul service restart
```

A provider id becomes a directory under the auth dir: letters, digits, `.`, `-`, `_`;
never `.` or `..`, which a filesystem reads as somewhere else, and never a built-in's
name (`anthropic`, `claude`, `codex`, `grok`, `antigravity`). Providers load at startup, so a new one
needs a restart. Upgrading: `antigravity` became a built-in in this release, so a config
that already registers a `providers: antigravity:` entry with a `base-url` no longer
loads; rename that entry (and its directory under the auth dir) before upgrading. Registration only adds: an id already present with a different
`base-url` errors, naming the URL it kept, so a mistyped flag cannot move live traffic.
Repeating is safe; changing or removing one means editing the file.

Registration rewrites `config.yaml`: values survive, comments do not. It holds a
`config.yaml.lock` for the write, and a killed registration can leave that lock behind.
The next one then names the file and stops, and removing it is the whole recovery.

Editing the file by hand works too: one entry per endpoint, then `pengepul login
--provider <id> --key $KEY`:

```sh
# ~/.pengepul/config.yaml
providers:
  groq:
    base-url: https://api.groq.com/openai/v1
  openrouter:
    base-url: https://openrouter.ai/api/v1
```

```sh
pengepul login --provider groq --key $GROQ_API_KEY # save a key (repeat to pool more)
curl -sS http://127.0.0.1:8317/v1/chat/completions \
  -H "Authorization: Bearer $API_KEY" -H "Content-Type: application/json" -d '{
  "model": "groq/llama-3.3-70b-versatile",
  "messages": [{"role": "user", "content": "reply exactly: pong"}]}'
```

Configured endpoints speak Chat Completions and hand each new conversation to the key of
smallest `priority:`, or in turn under `rotation:`, with the same failure handling as
subscription providers.

For Command Code (`https://api.commandcode.ai/provider/v1`), supply a stable session ID
on every request. Pengepul accepts `CommandCode-Session-Id` or the [documented agent
headers](https://commandcode.ai/docs/provider#session-id), including Pi's `x-session-id`
and `x-session-affinity`. An explicit body `session_id`, `sessionId` or
`prompt_cache_key` is a fallback. The relay uses that same ID for account affinity and
forwards it in `CommandCode-Session-Id` on every upstream attempt, including streaming.
A missing or invalid session receives HTTP 400 before any upstream request; other
configured providers are unchanged. Reuse the ID across turns and retries, and create
a fresh ID for each new conversation. No extra Pi configuration is needed when using
`@pwguler/pi-pengepul-provider` with its current affinity settings.

`/v1/models` advertises what each endpoint's own `/models` publishes under these fields:
`context_window`, `context_length` or vLLM's `max_model_len`; `max_output_tokens`;
`input_modalities`; `reasoning`; and `pricing` as `*_per_million` rates. For models it
knows, pengepul fills, from its own table, the fields an endpoint leaves out. A local server
such as omlx publishes no `reasoning`, so a client like pi offers no thinking level for a
model that thinks. State it under the endpoint's `models:`, keyed by the id the endpoint
lists:

```sh
# ~/.pengepul/config.yaml
providers:
  omlx:
    base-url: http://10.10.1.25:8000/v1
    models:
      Qwen3.8-27B-Uncensored-MLX:
        reasoning: true
        context-window: 262144
        max-output-tokens: 32768
```

Each field is optional and wins over the endpoint's value and pengepul's table; a field
left out keeps what pengepul would advertise without it. A model the endpoint does not
list is not advertised, and an unknown field or a zero limit stops the relay at load.
`models:` is read at startup, so an edit needs a restart.

### Allow lists

A provider's `allow:` narrows it to the models it names. `/v1/models` advertises only the
named models its upstream lists, and a request for any other model of that provider,
prefixed or bare, answers 400 `model_not_allowed` before any account is used. So does a
Chat request whose `models` fallback list (OpenRouter's) names one. A provider without
`allow:` serves every model its upstream lists. An entry is a model id exactly as
the provider lists it, without the `<provider>/` prefix; there are no wildcards. A built-in
takes an entry of its own that carries only `allow:`:

```yaml
# ~/.pengepul/config.yaml
providers:
  anthropic:
    allow: [claude-opus-5-5, claude-sonnet-5-5]
  commandcode:
    base-url: https://api.commandcode.ai/provider/v1
    allow:
      - deepseek/deepseek-v4.1-flash # served as commandcode/deepseek/deepseek-v4.1-flash
```

An entry the upstream does not list is not advertised, and every model-list refresh logs it
as a warning, so a typo shows. An empty `allow:`, including one whose entries are all
commented out, stops the relay at load, since it would serve none of the provider's models.
`pengepul accounts --reload` reads the lists again without a restart. A config that would not
load is refused there and the lists in force stay, as is one that drops a running provider's
entry: removing a provider still takes a restart. A refused reload quotes nothing from the
file, which can hold local API keys; the relay's log (`pengepul service logs`) says what did
not load.

Login opens a browser and finishes on a localhost callback. On a remote host, forward the
port first:

```sh
ssh -L 54545:localhost:54545 user@host # anthropic
ssh -L 1455:localhost:1455 user@host # codex
ssh -L 14550:127.0.0.1:14550 user@host # grok
ssh -L 51121:localhost:51121 user@host # antigravity
```

For grok and antigravity the tunnel is optional. When the browser cannot reach the
callback, auth.x.ai shows a code; Google shows nothing, and the browser ends on a page
that does not load, with the full callback URL in its address bar. Pasting that code, or
that URL, at the login prompt finishes the same login.

## Clients

### openclaw

The embedded runner speaks native Anthropic Messages. In `~/.openclaw/openclaw.json`,
register a `pengepul` provider and select it with a `pengepul/`-prefixed model; a bare
`claude-…` resolves to the claude-cli backend and bypasses pengepul:

```json
{
  "agents": { "defaults": { "model": { "primary": "pengepul/claude-opus-5" } } },
  "models": {
    "providers": {
      "pengepul": {
        "baseUrl": "http://127.0.0.1:8317",
        "apiKey": "<pengepul api-key>",
        "auth": "api-key",
        "models": [
          { "id": "claude-opus-5", "name": "Claude Opus 5", "api": "anthropic-messages", "contextWindow": 1000000, "maxTokens": 64000 }
        ]
      }
    }
  }
}
```

### hermes

Register pengepul on the native Messages wire in `HERMES_HOME/config.yaml`:

```sh
hermes config set model.provider pengepul
hermes config set model.default claude-opus-5
hermes config set providers.pengepul.base_url http://127.0.0.1:8317
hermes config set providers.pengepul.api_mode anthropic_messages
hermes config set providers.pengepul.api_key <pengepul api-key>
```

- `api_mode: anthropic_messages` forces the native wire. `base_url` may be the root or
  end in `/v1`.
- Use `provider: pengepul`, not `anthropic`: that makes hermes autodiscover `~/.claude`
  OAuth and route to `api.anthropic.com`, bypassing pengepul.
- Rotating `providers.*.api_key` caches the old key's rejection in `auth.json`; use a
  fresh home or delete it.

### Your own harness

pengepul is a plain REST relay, so any client speaking the Anthropic or OpenAI API can
run on the pool. Point it at `http://127.0.0.1:8317/v1` with the local API key; a root
URL without `/v1` works too.

```sh
# Claude, on the Anthropic Messages API
curl -sS http://127.0.0.1:8317/v1/messages \
  -H "Authorization: Bearer $API_KEY" -H "Content-Type: application/json" -d '{
  "model": "claude-opus-5",
  "max_tokens": 128,
  "messages": [{"role": "user", "content": "reply exactly: pong"}]}'

# Codex, on the OpenAI Chat Completions API (/v1/responses works too)
curl -sS http://127.0.0.1:8317/v1/chat/completions \
  -H "Authorization: Bearer $API_KEY" -H "Content-Type: application/json" -d '{
  "model": "gpt-5.4",
  "messages": [{"role": "user", "content": "reply exactly: pong"}]}'

# groq, through a configured provider
curl -sS http://127.0.0.1:8317/v1/chat/completions \
  -H "Authorization: Bearer $API_KEY" -H "Content-Type: application/json" -d '{
  "model": "groq/llama-3.3-70b-versatile",
  "messages": [{"role": "user", "content": "reply exactly: pong"}]}'
```

## Codex context windows

For Codex, `/v1/models` reports the provider's positive integer
`max_context_window` as `context_window`. If the maximum is missing or invalid,
the relay keeps the existing window. This changes the size clients use for
context budgeting. Actual request limits depend on the upstream account and model.
Pi refreshes the relay catalog on startup. A local model override can take precedence.

## Codex CLI

For a local relay, add a provider to `~/.codex/config.toml` and select it for one
session with `codex -c 'model_provider="pengepul"'`. Set `PENGEPUL_API_KEY` to
the relay key in the client environment.

```toml
[model_providers.pengepul]
name = "Pengepul"
base_url = "http://127.0.0.1:8317/v1"
env_key = "PENGEPUL_API_KEY"
wire_api = "responses"
supports_websockets = true
```

A Codex WebSocket carries one conversation and one response at a time.
The relay connects to Codex on the first `response.create` and reuses that
connection for prewarm and subsequent turns. If the account changes or the
connection drops, reconnect with the full history. The relay never retries a
submitted turn on another account. Set `supports_websockets = false` for SSE.

For Codex Chat Completions, Pengepul preserves a client’s `prompt_cache_key`
or fills it from the session header. If neither is present, the relay hashes
the conversation affinity key. For unnamed sessions this uses the model,
tools and opening two messages. Changing that opening can start a new cache
entry. Clients that need distinct sessions with identical openings should
send a stable, unique `x-session-id` for each conversation.

For GPT-6.2 and later, Codex Chat Completions translation puts the system
prompt in a leading developer message so the prefix stays in front of new
turns. Native Responses clients can send that message directly.

The Responses endpoint also accepts `/v1/codex/responses` for clients that
append `/codex/responses` to their base URL. A POST may use
`Content-Encoding: zstd`. The configured body limit applies to compressed
and decoded bytes. Both endpoints require the same relay credentials.

Hermes and OpenClaw native Codex transports can send `session_id` separately
from `x-client-request-id`. The relay preserves both. OpenClaw's native
ChatGPT transport also reads an account ID from its credential before
making the request. A plain relay key alone does not satisfy that client
check. Keep upstream OAuth credentials on the relay. The standard Chat
Completions path works with a plain relay key.

### Optional Codex routing

Add this block to the relay YAML and restart to enable it. Omitting the
block keeps the original selector. Only the Codex pool reads this profile.
The relay continues to use the existing allow list and API keys.

```yaml
codex-routing:
  strategy: weighted-round-robin
  session-affinity: true
  session-affinity-ttl: 1h
  session-affinity-subagents: true
  session-affinity-rebind-on: quota
  session-affinity-rebind-on-models: []
  force-model-prefix: false
  retry:
    request-retry: 3
    max-retry-credentials: 0
    max-retry-interval: 30
  cooldown:
    disable-cooling: false
    save-cooldown-status: false
    transient-error-cooldown-seconds: 0
    status-code: 0
  accounts:
    alice@example.org: {priority: 1, weight: 3}
    bob@example.org: {priority: 1, weight: 1, prefix: lab}
```

Account keys are local Codex login emails. The highest numeric priority
wins for new sessions. The profile replaces the Codex entries in
`rotation` and `priority` for request selection. Use `round-robin` (default),
`fill-first`, or `weighted-round-robin`. Weight defaults to 1 and can be at
most 1,000,000. Nonpositive weights exclude accounts in weighted mode.
Sticky turns consume credits. The selector keeps separate credits per
model and eligible account set. A request for `lab/gpt-6.3-astra` selects
only lab accounts. With `force-model-prefix` enabled, a bare model excludes
prefixed accounts unless the prefix equals the model. Provider IDs are reserved.

Affinity defaults to off. Supply a stable session ID or prompt cache key.
Without one, the selector compares hashed histories and looks for at least
two trailing turns across compaction. It retains up to 128 turn hashes per
binding and 4,096 bindings in memory. Children can inherit a parent's
account and guardian reviews can inherit across models. An existing binding
takes precedence over priority. The default `any` policy rebinds on failover.
`quota` preserves the original binding after transient failures. `never`
restricts retries to that binding. Listed models use `never` regardless of
the global policy. A live WebSocket stays on its original account.

Retry counts are additional rounds. The credential cap applies per round,
with zero allowing all eligible credentials. The interval bounds cooldown
waits in seconds. Per-account `request-retry` and `disable-cooling` override
the global settings. Negative retry counts on accounts inherit the global
value. A transient cooldown of zero selects 60 seconds and -1 disables it.
When all eligible accounts are cooling, status zero selects HTTP 429.
Optional persistence saves hashed identifiers and cooldown state in
`codex/routing.cds` under the auth directory. Session bindings and weighted
credits reset on restart.

## Account visibility and quota

`pengepul accounts` lists accounts with an enabled credential. It keeps accounts
on cooldown or waiting for login visible and omits empty providers. Use
`pengepul accounts --all` to include disabled accounts and usage records whose
credential file is gone. Both views accept `-v` for per-model usage and
`--reload` to reread accounts. The admin API, status and usage keep all records.

Codex bars show the percentage **used** in the five-hour and weekly windows.
A missing or expired reading shows `n/a`. Some plans report only a weekly limit.
The relay reads Codex response headers and rate limit events. With `quota.poll`
enabled, it also checks the usage endpoint for idle accounts according to
`quota.poll-minutes` (default 15). Listing accounts reads the saved observations.

## Commands

```sh
pengepul serve # start the relay (the default with no subcommand)
pengepul login --provider anthropic # authorize an account in a browser (--provider codex, grok or antigravity for the others)
pengepul login --provider groq --key $KEY # save a static key for a configured provider
pengepul login --provider groq --base-url $URL --key $KEY # register a new OpenAI-compatible provider and save its key
pengepul launch claude # pick a model interactively
pengepul launch pi --model codex/gpt-6.3-astra # specify a model when no picker is available
pengepul status # relay health and counts for all accounts, including disabled accounts
pengepul accounts # enabled accounts, including cooldown and reauth
pengepul accounts --all # also show disabled accounts and records without credentials
pengepul accounts disable|enable <id> # take an account out of its pool, or put it back and clear its cooldown
pengepul usage # 30-day trend and lifetime totals across all accounts
pengepul update # install the most recent release (--check only reports)
pengepul config path|show|api-key # show the config path, contents, or a key
pengepul service install|start|stop|restart|status|uninstall|logs # manage the user service (systemd on Linux, launchd on macOS)
```

Use `pengepul help accounts disable` or `pengepul accounts disable --help` for the same help.
Place `--config PATH` before or after the command or subcommand.
For example, `pengepul --config relay.yaml accounts enable key-1` and
`pengepul accounts enable key-1 --config relay.yaml` select the same relay.
The listing options `--all`, `--reload` and `-v` cannot be used with `enable` or `disable`.
The service is user-scoped, so
`systemctl status pengepul` will not find it: use `pengepul service status` or add
`--user`. On SIGTERM or SIGINT (a service stop, or Ctrl-C) the relay takes no new
connections and gives the requests in flight up to 15 s to finish, then exits.

## Reference

Routes: `GET /v1/responses` (Codex WebSocket upgrade), `POST /v1/messages`, `POST /v1/chat/completions`, `POST /v1/responses`,
`POST /v1/messages/count_tokens`, `GET /v1/models`, `GET /admin/accounts`,
`GET /admin/status`, `GET /admin/usage?days=30`, `POST /admin/reload`,
`POST /admin/accounts/disable`, `POST /admin/accounts/enable`, and `GET /health`
(unauthenticated). Every route but `/health` needs the local API key, sent as
`Authorization: Bearer <key>` or `x-api-key: <key>`.

`/admin/accounts` takes an optional `?days=N` window (default: the store's retention, at most
90) that trims each account's per-day history; the admin routes answer gzip-compressed when
the client asks, and the inference routes never do.

`/admin/status` is the dashboard's health block: version, uptime, address, how
many accounts can serve, today's requests, and the same per provider.
`/admin/usage` is a request and token window over every pool, one entry per
local day (`days` defaults to 30, bounded to 1–90), plus the stored peak day and
the all-time totals with the prompt's cache split.

pengepul writes `~/.pengepul/config.yaml` when missing, with a fresh `sk-local-…` key. The
keys you can set:

```yaml
host: '' # empty binds 127.0.0.1, not every interface
port: 8317
auth-dir: ~/.pengepul
api-keys:
  - sk-local-example
# optional; smaller is preferred, default 0. A build older than the one that added this key
# refuses a config that carries it, so keep the relay current before writing it.
priority:
  anthropic:
    you@example.com: 1 # below the accounts the config leaves at the default
# optional; per provider, priority (the default) or round-robin. Like priority:, a build older
# than the one that added this key refuses a config that carries it.
rotation:
  groq: round-robin # each new conversation takes the next key; priority: is not read
providers:
  groq:
    base-url: https://api.groq.com/openai/v1
    models: # optional, per model id the endpoint lists
      llama-3.3-70b-versatile:
        reasoning: false
        context-window: 131072
        max-output-tokens: 32768
    allow: [llama-3.3-70b-versatile] # optional; serve only these models
  # optional; a built-in's entry carries only allow:. A build older than the one that added
  # allow: refuses a config that carries it.
  anthropic:
    allow: [claude-opus-5-5]
body-limit: 200mb # largest request body the relay will read; empty means unlimited
timeouts:
  messages-ms: 120000 # deadline for a whole reply the client did not stream; one that sets no
                      # output limit is asked for the model's ceiling and can run past it, and
                      # a reply cut by this deadline is tried on the next account in turn
  stream-messages-ms: 600000 # longest a streamed reply may send nothing
  count-tokens-ms: 30000
debug: off # off | errors | verbose
quota:
  poll: true # read an idle account's quota from the vendor's usage route
  poll-minutes: 15 # how old a snapshot may be before a poll refreshes it
# optional; on by default. When the relay rewrites this file it keeps the key only when it is
# false: a build older than the one that added the key refuses a config that carries it.
cloaking:
  message-threads: true # continue an anthropic conversation on the vendor instead of resending it
```

A `round-robin` pool hands each new conversation to the next account after the one it last
placed a conversation on, in account-key order, wrapping after the last key and passing over an
account on cooldown, disabled or without a credential; a provider left out of `rotation:`
rotates by priority. A conversation already running keeps its account and takes no turn while
that account can serve; when it cannot, or a failover moves it, the conversation takes the next
turn and stays where it lands. The relay keeps which account a conversation used in memory and
forgets it on a restart, or when a pool's memory fills at 1024 conversations: a running
conversation's next turn is then placed like a new one's, so most such conversations land on
another account and pay one cold read of their cached prompt. The turn itself starts at the
first account key when the relay starts. `priority:` stays valid for such a pool and is not
read, so `pengepul accounts` names the pool `round-robin`, lists its accounts in account-key
order, and prints no priority for them. `pengepul accounts --reload` applies a changed
`rotation:` without a restart; when the config file is gone or no longer loads, it refuses the
whole reload, accounts included. `priority:` is read at startup.

`stream-messages-ms` is a silence limit, not a deadline: a streamed reply runs as long as it
keeps sending, and fails once it sends nothing for that long, before it starts or between
chunks. codex streams every request upstream, so there it is also the deadline of a reply
the client did not stream.

With `message-threads` on, the relay keeps an anthropic conversation on the vendor as a
message thread: a harness sends the whole conversation on every turn, and the relay sends
the vendor only the messages after the last reply while the conversation is unchanged and
under four and a half minutes idle. Tokens are billed as for a whole request; what shrinks
is the request. A turn the vendor declines as a thread is sent again plain, and the harness
never sees the difference. An account the vendor keeps declining threads on is not asked
for one for an hour. A harness that sends a `thread` of its own is answered
`thread_unsupported_request`, which the vendor's SDKs answer by sending the conversation
whole.

