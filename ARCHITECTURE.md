# Architecture

## What this is

pengepul is a local relay. It pools subscription **Accounts** per **Provider** —
anthropic, codex, grok, antigravity, and OpenAI-compatible endpoints configured in `config.yaml` —
behind one REST surface, so a harness runs on a subscription instead of a
per-token key. It authenticates each caller by a **Local API key**, **Cloaks**
anthropic- and codex-bound requests so the vendor **Classifier** reads them as
first-party CLI traffic, and **Translates** between the dialect a client speaks
and the dialect each Provider speaks upstream. It is a single crate with no
database: account health, rotation and the provider list all live in memory or
in files.

## Modules

- **Relay** (`app.rs`) — the fixed route table, the request path, the
  `UpstreamClient` trait and its HTTP implementation, and **Failover** across the
  Accounts of one Provider. One route accepts exactly one Inbound dialect and no
  route keys off client identity. The HTTP implementation owns the deadlines, a
  whole-request one for a reply read whole and only the **Silence limit**
  (`stream-messages-ms`) for a stream, and reads each response's **Retry hint**
  off its headers (`retry-after-ms`, or `retry-after` as seconds or an HTTP date).
  For an anthropic Messages request the request path also asks the Thread ledger
  how the turn goes out, and sends a **Declined thread** again without that Thread
  before anything is recorded.
- **Account** (`accounts.rs`) — `AccountManager`: holds every Account of one
  Provider and picks who serves next; **Rotation**, **Priority**, **Round-robin**'s
  turn, **Cooldown** and due **Refresh** live here, and every request outcome
  updates the Account's Usage counters, which it hands to the Credential store to
  persist. A refresh holds only the credential's lock during the OAuth request.
  The manager checks the credential again before saving the result. Each pool
  serializes usage writes separately from selection: it takes a snapshot under
  the pool lock and writes it on a blocking worker after releasing that lock.
  A Cooldown's length is what its failure's policy sets, or the Retry hint a 429
  or 503 carried when that is longer, capped at a day. Every
  outcome passes through one private seam (`PersistedUsage::settle`), so the
  attempt/outcome invariant holds by construction rather than by each
  recorder remembering it; counters read from disk are repaired at load,
  where nothing is in flight.
- **Credential store** (`tokens.rs`) — reads and writes what an Account
  leaves on disk under the auth dir: the one credential it holds, and the
  provider's **Usage counters** file (`usage.json`), both at `0600`, the
  latter written atomically (temp + rename); knows nothing of selection.
  It also keeps the relay's all-time peak day (`usage-peak.json`, same
  atomic write). (With default paths `config.yaml` and, transiently during a
  registration, `config.yaml.lock` sit there too. The only other
  long-lived file under the auth dir, `cloaking-versions.json`, is the
  Upstream module's own cache — `cloaking_versions.rs`.)
- **OAuth** (`oauth.rs`) — mints and Refreshes the anthropic, codex, grok and
  antigravity credential, each through an authorization-code flow with PKCE (S256), and is the
  only place a rejected refresh token becomes **Reauth**. A grok code is exchanged
  from whichever arrives first, which the runtime waits on: the loopback callback
  on `127.0.0.1:14550`, or the code auth.x.ai shows when that callback cannot be
  reached, pasted as the code or the whole callback URL. A pasted code's state is
  not checked; the PKCE verifier, which only this process holds, binds it to this
  login.
- **Thread ledger** (`threads.rs`) — decides whether a turn of an anthropic
  conversation can leave as the continuation of a **Thread**, and holds the little the
  next turn is checked against: the Account, the last stored reply, and what the
  conversation said up to it. In memory only, taken on use and dropped on the first
  doubt. It knows nothing of HTTP or of an Account's health, and it writes no request:
  what a threaded turn sends is the Upstream client's.
- **Cloaking sanitizer** (`masquerade.rs`) — strips a harness's bot-identity
  system sections, `PascalCase`s its tool names, and rewrites the literal phrases
  that trip the Classifier (openclaw sections and tool names; pi and opencode
  fingerprints). Returns the reverse map that restores tool names on the reply.
- **Upstream + vendor identity** (`upstream.rs`) — owns every outbound vendor
  call behind one trait, and `apply_cloaking` injects the billing-header block,
  the "You are Claude Code" prefix, the account metadata and the identifying
  headers. It also writes what a threaded turn sends: given the conversation whole
  and how much of it the vendor holds, the beta set, the billing-header block and
  the shape of a continue are its to decide. `cloaking_versions.rs` supplies the
  vendor CLI versions it learns at runtime. A grok call carries the bearer and the
  two headers the grok Upstream
  (grok build's chat proxy) requires (`grok_chat_headers`), and no Cloaking; a
  426 naming a newer client version is retried once with it, and that version is
  kept for the process lifetime (`learn_grok_client_version`). An antigravity
  call carries the Google access token as bearer and the Antigravity Hub
  `User-Agent` (`antigravity_headers`) and only sends bytes: the route wraps the
  Chat body in the Antigravity envelope (`antigravity_envelope`) and unwraps
  and translates the Gemini reply (`antigravity_unwrap`, `antigravity_json`).
  The version comes from the Hub manifest on each catalog refresh and at login
  (`fetch_antigravity_manifest_version`), read on a task of its own with a 3 s
  limit (`spawn_version_refresh`) so neither the catalog nor the login URL waits
  on it, over a floor that never goes down (`VersionFloor`). It is never Cloaked. A chat call to a
  configured endpoint carries the bearer key; one to an `opencode.ai` host also names
  its conversation in `x-opencode-session`, a hash of Rotation's key
  (`generic_chat_headers`), because OpenCode Go refuses a chat without one. That host
  check is the one vendor rule on the configured-endpoint path.
- **Model catalog** (`models.rs`) — resolves a model id to exactly one Provider,
  and advertises every served model under its `<provider>/` prefix with the
  per-model metadata the client needs (context window, output cap, modalities,
  pricing, reasoning). It also decides the name the vendor is told: `upstream_model`
  removes the `<provider>/` prefix and nothing else. A model's metadata is
  ranked in one place, `ranked_metadata`, field by field: the curated table,
  under the upstream's `/models` body, under what the operator states in a
  configured provider's `models:` in `config.yaml` (ADR-0029). grok publishes no
  list to fetch: its two models, `grok-4.6` and `grok-4.5`, are a static one
  (`grok_static_models`). antigravity fetches its catalog from Cloud Code Assist
  (`parse_antigravity`). Its floor, the four `gemini-4-neon-{low,medium,high,xhigh}`
  tiers (`antigravity_static_models`), shows until a live list lands — for an
  account with no project, or after a failed first fetch — and never replaces
  one. A bare id goes to its maker's built-in by name (`bare_origin`: `claude-*`,
  `gpt-*`/`o<digit>*`/`codex-*`, `gemini-*`, `grok-*`) and never falls through
  (`ModelCatalog::resolve`). A maker pool with no serving account is a 404 naming the
  prefixed ids the allow lists admit elsewhere, or the missing login or `accounts
  enable`; a maker whose fetched list lacks the id, matched by model (case, date and
  `[1m]` aside), is a 404 only when another provider lists it. Only a non-empty fetched
  list speaks for its maker: the floor and grok's static list do not. A bare id of no known
  maker goes to the earliest built-in that lists it (anthropic, codex, grok,
  antigravity). It also holds the operator's `allow:` lists: a Provider
  with one advertises only the listed ids its Upstream lists, matched exactly on the
  id `upstream_model` produces, while its fetched list stays whole so a bare id still
  resolves to it and is refused by name.
- **Translation** (`translate.rs`, `streaming.rs`) — rewrites a body between
  Inbound and upstream **Dialect**, whole-document and one SSE event at a time;
  pure JSON, no I/O. Every pair the route table can produce has a translation,
  Messages↔Chat Completions included, so a configured endpoint serves a
  Messages client by translation rather than by refusal. Which translation a
  pair gets is `app.rs`'s `Translation` enum, resolved once from
  (Provider, Inbound dialect): the request body, the whole response and the
  stream's close ask it. Each stream event does not: `transform_sse_event`
  translates it under its own match over the same pair, so a new pair is
  stated there as well as in `Translation`.
- **Config** (`config.rs`) — parses `config.yaml`, including the `providers:`
  section, which is the only Provider registry: there is no database table.
  An entry named for a built-in (`anthropic`, `claude`, `codex`, `grok`,
  `antigravity`)
  stops the relay at load, since the built-in Pool's prefix would shadow it,
  unless it names a built-in canonically and carries only `allow:`, which
  narrows that built-in's models and registers nothing. `/admin/reload` reads
  the file again under the same checks (`reread_config`) and applies only its
  `allow:` lists and `rotation:`; every other key needs a restart. A refused
  reload quotes nothing from the file to the client: a load error can quote
  values from it, a **Local API key** among them, so the error goes to the
  relay log.
  It also writes it: `register_provider` adds one entry for `login
  --base-url`, and refuses an id already present with a different URL
  rather than overwriting it. The write is a read-modify-write on one
  shared file, so it takes a `<config>.lock` beside the config for the
  length of it; two registrations racing each other would otherwise lose
  one silently.
- **CLI + Runtime + Service** (`cli.rs`, `runtime.rs`, `service.rs`) — command
  parsing and dispatch (pure), the `CliRuntime` adapter that makes a verb touch
  the real world, and the per-user systemd/launchd unit — including the parser
  that turns the platform tool's status text into panel rows. `serve` runs the
  relay until SIGTERM or SIGINT, then drains it (`serve_until_drained`). `launch` is
  dispatch too: `launch_plan` turns a harness name into the binary, the
  arguments and the environment that point it at the relay, and the runtime
  `exec`s that plan — the whole of the per-harness knowledge is that one
  table. `cli.rs` turns the catalog into rows (`model_choices`) and owns
  the search rule (`matching_choices`); the runtime fetches `/v1/models`
  and hands the picker over, so what a CLI test asserts is the list that
  was offered and the row that came back.
- **Picker** (`picker.rs`) — the list `launch` offers when no model was
  named, and the keys that move through it. Not a Panel: a menu the
  operator answers, in the palette but outside the box. Its whole interface
  is `pick_model`; the frame it paints takes the terminal size as a value
  rather than asking the terminal, so a test puts the frame in a six-row
  window and reads what comes out. That is how the overflows were found.
- **Render** (`render.rs`) — the panel language every verb prints with: the
  64-column box, the `Fact` row (`<label>  <value>`) and `fact_panel` that
  every rich *fact* surface is built from, the three-color palette, glyphs,
  number formats, and the `Style` (rich on a color TTY, plain otherwise)
  that `main.rs` decides once at the edge. Knows nothing of Pools,
  Accounts, or the admin payload.
- **Usage view** (`usage_view.rs`) — the admin payload turned into the `status`
  health block (connection facts and one row per pool counting its
  accounts by state), pool panels with account rows and footers for `accounts`
  (per-model lines under `--verbose`), and `usage`'s one box (the 30-day sparkline and
  window total, then the all-time peak, total, requests and token block), in both
  styles. Pure over the payload and a `now` or a date the verb hands in.

## Seams

- **`UpstreamClient`** — the test seam: which vendor wire is spoken and whether
  any HTTP happens at all. `apply_cloaking` runs *below* it inside the HTTP
  client, so a test double sees the pre-cloak body and headers. How a turn is
  threaded crosses it as a fact beside the whole conversation, never as a shorter
  body: a double sees every turn whole, and what a continue looks like on the wire
  is tested where it is written. Model metadata
  ranking runs below it too, operator tier included, so a test double's models
  are advertised as it returns them (ADR-0029). So do a stream's Silence limit
  and the Retry hint's parse: a test double hands back a parsed hint, and only a
  test that streams from a real HTTP server can show where a stream is cut.
- **`ProviderKind`** — a closed enum (Anthropic, Codex, Grok, Antigravity,
  Generic) that switches the credential lifecycle, the OAuth flow, and whether
  Cloaking runs, and names the ids a configured Provider may not take. The
  compiler checks every `match` on it, not every list: code that walks the pools
  reads `AccountManagers::pools()`, which is the one list a new kind joins.
- **`CliRuntime`** — every side effect a CLI verb performs, so `cli.rs` stays
  pure argument handling.
- **`Style`** — decided once from the TTY and environment in `main.rs` and
  handed down; no renderer reads the environment, so tests drive either mode
  hermetically. Piped output speaks its own grammar — one line per subject,
  never a panel — and it is not a contract: a renamed counter reaches it too
  (ADR-0024).
- **Classifier-rewrite tables** — per-harness knowledge is a table entry, not an
  edit to the request path: openclaw's sections and tripping text, and the pi /
  opencode fingerprint rewrites.

## Invariants

- **A configured endpoint serves every dialect its models can carry.** It
  speaks only Chat Completions upstream, so a Messages request is translated
  onto it — request, whole response, and the SSE stream — rather than refused
  (ADR-0016, which supersedes ADR-0011's inbound clause). Responses and
  `count_tokens` stay 501 there: no client asks for the first, and the second is
  anthropic's own endpoint. Two losses in that translation are deliberate:
  anthropic server tools are dropped, and thinking blocks do not travel back
  upstream.
- **Cloaking runs in two layers, on every dialect that reaches anthropic.** The
  sanitizer (`masquerade_request`) runs on the request after it is translated
  into Messages. A Chat- or Responses-shaped request is sanitized like a native
  one, because the Classifier reads the body, not the client's dialect
  (ADR-0028, amending ADR-0002, ADR-0004 and ADR-0007). The vendor-identity
  inject (`apply_cloaking`) runs inside the Upstream client. codex is
  header-only; grok, antigravity and a configured OpenAI-compatible endpoint are never
  Cloaked; `count_tokens` gets identifying headers but no body Cloaking.
- **Tool-name rewrites are bijective within a request and restored before the
  reply reaches the client**, on the upstream's Messages-shaped reply, before
  translation moves each name into the client's dialect.
- **Nothing observes the Classifier.** Every table entry is bisected offline
  against live traffic; an under-strip surfaces only as an upstream 400 with no
  log line, so the rules bias toward failing loud over deleting operator content.
- **One model id resolves to exactly one Provider**, and an id nobody claims is
  refused 400 before any Account is touched, as is an id outside its Provider's
  `allow:` list (`resolve_model`, the one resolution every route calls); a bare id
  its maker cannot serve is refused 404 with the prefixed ids that can, or the
  login it lacks. A bare id
  never routes to a configured endpoint — only an explicit `<provider>/` prefix does.
- **The `<provider>/` prefix is the only rewrite of a model id.** `upstream_model` removes
  it so the request asks the vendor for a model by the name the client gave after the prefix,
  and Usage counters key on that same name. Nothing else in the id is rewritten — not a
  colon-word, which is a name whether it is the served `LongCat-2.0:free` or pi's `:high`
  shorthand (ADR-0025).
- **Failover only moves a request between Accounts of the same Provider**,
  resolved once before the attempt loop.
- **Priority orders new conversations inside one Pool, and decides nothing else.** Each
  Account carries an integer (`priority:` in the config, keyed by Provider and Account key,
  default `0`); in a Pool that rotates by Priority, the default, a new conversation takes the
  serving Account of smallest one, then the soonest weekly quota reset, then the Account key.
  The `accounts` views list such a Pool in that same order, so the page reads as the policy it
  shows. It never compares across Pools, never reads
  quota utilization, and never overrides cache affinity or availability: an Account leaves the
  serving set only on Cooldown, Disabled or a missing credential, and a conversation with
  affinity keeps its Account while that Account can serve (ADR-0031).
- **A Round-robin Pool hands new conversations out in turn, and reads no Priority.** `rotation:`
  in the config sets it per Provider. Each new conversation takes the first serving Account
  after the one the Pool placed last, in Account-key order, wrapping after the last key; a
  conversation whose Account cannot serve, or that Failover leaves, is placed the same way and
  its affinity moves with it, while one with affinity takes no turn. The turn is the key of the
  last placement, held in the Pool's `AccountManager` behind its lock, so concurrent placements
  take distinct turns; it is not persisted, and a restart starts at the first key. A restart, or
  the flush of the Pool's affinity map at 1024 conversations, also forgets which Account each
  running conversation used, so its next turn is placed like a new one's (ADR-0017).
  `/admin/reload` applies `rotation:`, read again from the file the relay loaded, while
  `priority:` still needs a restart; a file that is gone, or that would be refused at load,
  refuses the whole reload. The payload names each Pool's rotation, and the views print a
  Round-robin Pool's Accounts in Account-key order with no Priority beside them (ADR-0033).
- **Rotation prefers the Account holding the cache, and never waits for it.**
  Each upstream keeps its own prompt cache, so a conversation stays on the
  Account that served it last while that Account is off Cooldown, and takes the
  next serving Account by the Pool's rotation, the Priority order or the next
  turn, the moment it is not (ADR-0017, ADR-0031, ADR-0033). The preference is keyed by
  the session a harness names — a session header, or the `prompt_cache_key`
  its body carries — or, when it names none, by a hash of the cacheable
  prefix: the system blocks, `tools` and `model`, plus a fixed window over the
  opening of the message list (the first two messages, 4 KiB each). A fixed
  window, not a growing slice, so appends keep the key. It is bounded and not
  persisted: a restart re-learns it at the cost of one cold read.
- **A credential that has never once succeeded sits out past the flat cooldown.**
  Ordinary failures cool an account for 1s, 2s, 4s, … capped at five minutes (a
  Retry hint can ask for longer, below), and a billing rejection sits out a flat
  ten; an account with no success to its name caps at an hour instead, so a
  depleted key stops spending a round trip every ten minutes. It is delayed,
  never excluded, and its first success restores the ordinary regime (ADR-0020).
- **A Retry hint is believed, for a day at most.** A 429 or 503 carrying one
  cools its Account for the longer of the hint and what the rule above sets,
  capped at 24 hours so a nonsense value cannot park an account for good. A hint
  only lengthens: one shorter than that, or one that arrives during a Reauth
  Cooldown, leaves the longer Cooldown in place, and a running Reauth keeps its
  reason even when a hint outlasts it. Another status's hint is ignored. The hint
  sets the Cooldown and nothing else: the relay passes no upstream header on to
  the client.
- **A Pool that holds one Account keeps no Cooldown.** A Cooldown hands the next
  request to a sibling, so with no sibling it would withhold the only way that
  Provider has to serve. The failure is still recorded — streak, counters,
  `lastError` — and the next request reaches the vendor, whose own error answers the
  client instead of a local `503` (ADR-0027). A Retry hint changes nothing here.
- **A buffered Responses reply needs a terminal event.** An incomplete reply
  retains the partial output. A failure or a stream cut before the terminal
  event is an upstream error, not a completed generation. A Chat stream ending
  without `[DONE]` must have a finish reason for every requested choice.
- **A stream is limited by its silence, not its length.** `stream-messages-ms` is
  the longest a streamed upstream may send nothing, before its response starts
  and between chunks; a stream that keeps sending runs as long as it takes. Past
  the limit the Account records a failure whose `lastError` names the silence. A
  stream already under way then ends with an error to the client; silence before
  the response starts is a 502 that fails over like any other upstream error. A
  deadline on the whole response would cut healthy long generations and cool the
  Account that served them. A reply read whole keeps a whole-request deadline:
  `messages-ms`, or `stream-messages-ms` on codex, which streams every request
  upstream.
- **A stop drains for up to 15 seconds, then exits.** On SIGTERM or SIGINT the
  relay closes its listener at once and exits as soon as the requests in flight
  finish, or at 15 s, when one still running is dropped as the process exits.
  15 s fits inside launchd's default of about 20 s and systemd's 90 s before
  either kills the process, so the unit files carry no stop timeout of their own.
- **Every route authenticates before it parses a body.** `/health` is the only
  unauthenticated route.
- **One Account holds exactly one credential**, on disk at `0600` and never
  elsewhere. **Cooldown** clears only on success, a completed Refresh, a
  reload that sees a changed credential, or the operator's `accounts enable`.
- **The Provider registry is the `config.yaml` `providers:` section**, read at
  startup; there is no database and nothing on the serving path writes it.
  One CLI verb does: `login --base-url` registers a new Provider, and only
  a new one — an id already present with a different `base-url` is an
  error naming the URL it kept, so a mistyped flag cannot move a live
  Provider's traffic to another host. Changing an endpoint stays an edit.
- **Usage counters survive a restart.** Requests, successes,
  failures and tokens per Account — per model within an Account for the
  successes, and per local calendar day — are written to `usage.json` after
  every outcome, Refusals included, and reloaded at startup. Cooldown resets on
  restart unless the Codex profile enables `save-cooldown-status`. An upstream
  404 never cools an account or model, even in that profile. Daily buckets are
  trimmed to 90 days on write. Deleting the file is the only reset. **Removing a credential removes a way to serve, never the
  record.** The entry stays in `usage.json`, in the admin payload and in every
  view that counts or lists accounts, where it reads as an account that cannot
  serve: no Cooldown, no failure, `available: false`. Requests already in flight
  still add their outcomes to that record. Rotation never hands it out,
  and re-adding the same key resumes its counters.
- **Disabled is a file name, not a flag.** `accounts disable` renames the credential
  `<id>.json.disabled`; the loader reads both names, so the state survives a restart with no
  second store to drift from the directory, and a reload mirrors whatever the operator renamed
  by hand. A Disabled account stays in the manager's map, so an outcome in flight is still
  booked, but never in the rotation order, which is what Rotation, affinity, Failover's budget
  and the pool-of-one rule (ADR-0027) all read. `save_token` removes the twin, so a login
  enables.
- **A counter counts outcomes, never attempts.** Every recorder settles
  through one private seam (`PersistedUsage::settle`), which increments
  `requests` in the same call that increments `successes` or `failures`,
  cumulatively and in the day the outcome arrived. So
  `requests == successes + failures` holds by construction rather than by
  repair: no interleaving, no concurrent outcome and no future call site
  can put them out of step, and the seam never needs to know which
  attempt it is settling (ADR-0015). A request still in flight is counted
  nowhere, and an attempt lost to a crash is never counted at all: the
  relay counts what it observed. The seam does not refuse a second
  outcome — a double-recording path inflates `requests` rather than
  corrupting the balance, and a caller that must not record twice (the
  billing path) applies health without an outcome. Every path between
  selection and the response records a success, a failure, or a Refusal —
  including a client that hangs up mid-stream, whose outcome is paid by a
  `Drop` guard because the code after the stream loop never runs. A
  Refusal counts as a failed request but earns no Cooldown: a dialect the
  Provider cannot serve, a 400 the client malformed, or a 404 for a model or
  path the upstream does not have (ADR-0034), is not the Account's fault. Counters written by the earlier scheme, which counted
  at dispatch, are repaired once at load and never again: a gap can no
  longer be created, so the repair is a migration with an end.
- **A number the panels cannot attribute is not invented.** Every success
  opens a per-model counter, so the relay cannot create an unattributed
  gap: the model rows sum to their account by construction. Tokens
  recorded before per-model tracking existed were assigned by the
  operator, once, on the file — an operator supplying a fact the relay
  never captured, not the panel guessing one. The panel no longer names a
  remainder: a gap can now only come from restoring a pre-migration file,
  and it is silent by the operator's choice.
- **One figure, one home.** `status` says whether the relay can serve and prints no
  request or token figure; `usage` owns the relay's numbers, in one box whose window rows
  (`tokens`, `last 30 days`) come first and whose every later row is all-time; `accounts`
  owns the per-account detail. A row reports a fact the panel does not already carry — it
  never restates another row or narrates another verb. A labelled total above its own
  breakdown is not a restatement: `input` is `cached + uncached`, and `usage`'s `total` is
  `input + output`, so a block reads as a whole without the operator adding anything up
  (ADR-0024, status-is-health).
- **The all-time peak outlives its buckets.** Daily buckets are trimmed at 90 days, so the
  relay keeps its best day, every Pool summed, in `<auth-dir>/usage-peak.json`, raises it at
  startup and when building `/admin/accounts` or `/admin/usage`, and never lowers it.
  The usage report checks every retained day before applying the requested window.
- **Every rich panel speaks one grammar.** Header is `<subject>` or
  `<subject> ─ <qualifier>`, never a colon, and a qualifier must add a
  fact the rows do not carry. Fact rows are `<label>  <value>` with the
  label column fitted per panel; the status glyph marks a state value
  only. The exception is deliberate: `accounts` also carries *list* rows
  (account and model tables) with their own fitted columns, and is the
  one panel built by hand rather than by `fact_panel`, because it needs a
  mid-panel separator between its list and its rollup. A fact may open an
  indented breakdown beneath it, one level per scope: the token block does,
  under the account, that account's models, and the pool's own rollup. Plain
  output does not follow the panel language — it prints the same vocabulary,
  one line per subject, and is a line contract: words, labels, one fact per
  line and line order hold, column spacing does not (ADR-0024).
- **Cloaking follows Claude Code except where fidelity breaks the client.**
  The beta set is audited against the current CLI binary, but
  `redact-thinking` is never sent (it empties thinking text pengepul's clients
  display) and `web-fetch` stays for the native tool swap — ADR-0014.
- **A (Inbound dialect, Provider) pair the relay cannot serve is refused 501 at
  routing**, never sent upstream and never retried.
- **A Thread never changes what the relay hands a client.** A Harness sends the whole
  conversation on every turn and the relay decides how much of it the vendor already
  holds; the reply is the vendor's, passed on as a Plain request's is. A turn
  continues only when the relay can show the vendor holds what came before: the same
  Account, a stored reply under 270 seconds old that the client repeats, the same
  earlier messages, and nothing changed that the vendor holds fixed. Anything else is
  sent whole (ADR-0032).
- **A Declined thread is decided by status, never by words.** Any 4xx to a threaded
  turn but 401 and 429 may be the Thread's doing. The turn is sent again without
  that Thread, as a new one when the old is gone or busy and Plain otherwise, and the
  answer to the last attempt is the one that is recorded and returned. A conversation
  the vendor took Plain after declining stays Plain on that Account, and three in a
  row rest the Account for an hour. A vendor fault on a continue, other than a 529,
  is sent again Plain too and is held against nothing. A 401, a 429, a 529 and a
  fault on a create are the Account's, as for any request (ADR-0032).
- **A Thread lives and dies with the process.** Nothing about one is written to
  disk: the vendor drops a Thread five minutes after its last request, so a restart
  costs one create per conversation.
- **`launch` leaves nothing behind.** A harness is pointed at the relay by the
  environment and the arguments of one process, never by a file: the same
  binary started any other way still resolves its own accounts and its own
  models, and a model id carrying a control character is dropped from the
  list rather than painted, so what the picker shows is what enter runs.
  That is what bounds the verb to harnesses which can be redirected
  per-process — openclaw and hermes can only be redirected in their config
  files, so they stay the README's manual step (ADR-0007 still holds: the
  client adapts, and `launch` only writes that adaptation into one process
  instead of onto disk). Its picker offers every advertised model to either
  harness, because every one of them can be run: the relay translates
  Messages onto a configured endpoint rather than refusing it (ADR-0016). It
  opens nothing at all unless stderr and stdin are both terminals, since
  raw mode would otherwise seize a terminal nobody is watching.
