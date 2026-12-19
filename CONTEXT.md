# pengepul

pengepul pools several AI-vendor accounts behind one local API and hands each conversation to one of them. This glossary fixes the vocabulary an operator of that pool uses, so the same concept is not called three things across the README, the CLI and the source.

## Language

### Providers

**Provider**:
An upstream vendor family pengepul relays to — anthropic, codex, grok, antigravity, or a configured OpenAI-compatible endpoint (e.g. groq) — and the top-level axis by which accounts, credentials, models and admin output are partitioned.
_Avoid_: kind, provider id, backend, owned_by

**Upstream**:
The vendor side of the relay: the service pengepul calls out to on behalf of a client, as opposed to the client calling pengepul.
_Avoid_: backend, endpoint, provider (when the vendor connection, not the partition, is meant)

**Silence limit**:
The longest a streamed reply from an **Upstream** may send nothing, before it starts or between chunks: `stream-messages-ms`. A stream that keeps sending has no deadline; one silent past the limit is a failure on its Account, and the client gets an error if its reply had started, while one that had not fails over like any other upstream error. A reply the client did not stream has a whole-request deadline instead.
_Avoid_: stream timeout, stream deadline

### Wire shapes

**Dialect**:
One of the three request and response shapes pengepul speaks — Anthropic Messages, OpenAI Chat Completions, OpenAI Responses.
_Avoid_: format, api, protocol, schema

**Inbound dialect**:
The dialect a client's request arrives in, chosen by the client's tooling and independent of which provider ends up serving it.
_Avoid_: client format, request type

**Translation**:
Rewriting a request from its inbound dialect into the dialect the chosen upstream speaks, and the reply back again.
_Avoid_: conversion, adapter, mapping, shim

**Output ceiling**:
The `max_tokens` the relay sends for a model when the client set none: the most tokens the model may write in one reply, as the vendor's model list publishes it or else the curated table states it, and the relay's fallback of 64000 for a model neither describes. A request translated onto the anthropic **Upstream** that names no limit is sent with it, because Messages requires `max_tokens` and the other two dialects do not; a limit the client set is sent as written (ADR-0035).
_Avoid_: default max tokens, output cap, max tokens fallback

### Accounts

**Account**:
One authorized identity at a provider, keyed by email (or by a derived label for static-key providers), holding the credential pengepul rotates through and the usage and failure record kept against it. The identity and its record outlive the credential: a removed credential file removes the way to serve, not the account, which stays listed and counted — in `status`, in `usage` and in `accounts --all` — as one that cannot serve, printed `unavailable` in rich and plain alike.
_Avoid_: credential, token, token file, snapshot

**Project**:
The Cloud Code Assist project a Google **Account** is bound to, discovered through `loadCodeAssist` (or provisioned through `onboardUser`) when the account logs in and stored beside its credential, because every antigravity request carries it. It is not the operator's own Google Cloud project and is never configured by hand; a Refresh keeps it, and a login that cannot discover one fails rather than borrowing a shared project.
_Avoid_: project id, gcp project, workspace

**Refresh**:
Replacement of an account's expiring access token using its refresh token, done by pengepul without operator involvement.
_Avoid_: renew, re-auth

**Reauth**:
The state an account enters when its refresh token is itself rejected, where nothing but a human re-running `pengepul login` restores it. Static-key accounts never enter Reauth — they have no refresh token — a rejected or depleted key cools down and keeps being retried, on a much longer cycle once it has never once succeeded, until the operator fixes the credential (ADR-0020).
_Avoid_: refresh exhausted, invalid_grant, dead token

**Cooldown**:
A period during which an account is passed over by rotation, entered on failure and cleared by the next success, by reloading accounts after a fresh login, or by the operator's `pengepul accounts enable`. Its length is what the failure's duration policy sets, or the **Retry hint** a 429 or 503 carried when that is longer, up to a day; a hint never shortens one. A Pool that holds one account earns none: a Cooldown hands the next request to a sibling, and with no sibling it would only withhold the account the Pool has (ADR-0027).
_Avoid_: backoff, lockout, unavailable, cooling down

**Retry hint**:
The wait a vendor names on a 429 or 503: `retry-after-ms`, or `retry-after` as seconds or an HTTP date. The relay takes it as the length of the Cooldown that failure earns when it is longer than what the duration policy sets, capped at a day so a nonsense value cannot park an account for good. It never shortens a Cooldown, never applies to a Pool of one, and never rewrites the reason of a Reauth whose Cooldown is running; another status's hint is ignored. It sets the Cooldown and nothing else: the relay passes no upstream header on to the client.
_Avoid_: retry-after, rate-limit reset, backoff hint

**Enabled Account**:
An Account with a credential that the operator has left in its Pool. It appears in `accounts` even during a Cooldown or Reauth.
_Avoid_: active, available

**Disabled**:
An Account the operator has taken out of its Pool, held out of Rotation and Failover until the operator enables it again; no success and no passage of time clears it. Its credential is intact and renamed `<account>.json.disabled` beside the others, which is the whole of the state: it survives restarts, and it ends when the operator runs `pengepul accounts enable`, logs the account in afresh, or renames the file back by hand and reloads. The full list in `accounts --all` marks it `disabled`. A Pool whose only enabled Account sits beside Disabled ones is a Pool of one for Cooldown purposes (ADR-0027).
_Avoid_: dead, paused, parked, retired, off

**Priority**:
An integer an Account carries inside its **Pool**, deciding the order **Rotation** hands out new conversations unless the Pool is set to **Round-robin**: the smaller the number, the more preferred the Account. It is set per Provider and Account key under `priority:` in `config.yaml`; an Account the config leaves out holds the default `0`, the same as every other Account it leaves out, so a Pool that rotates by Priority with no `priority:` at all is ordered by the tie-breakers alone. It is an order, not a share: equal Priorities are not interleaved, and the soonest weekly quota reset breaks the tie. A name the Pool does not hold is a startup warning, never a refusal (ADR-0031). A **Round-robin** Pool keeps the numbers and reads none of them (ADR-0033).
_Avoid_: weight, rank, share, quota, plan tier

**Rotation**:
The policy by which each new conversation is handed a serving Account of its **Pool**, and a conversation already holding a cached prefix stays on its Account. A Pool rotates by **Priority** unless `rotation:` sets it to **Round-robin**, which keeps every Priority and reads none: by Priority, a new conversation takes the serving Account of smallest Priority, then (except for Codex) the one whose weekly quota window (`7d`) resets soonest as the vendor reads it (ADR-0030), an Account with no known weekly reset last, and the Account key as the last tie, so the choice is deterministic. An Account can serve unless it is on **Cooldown**, **Disabled**, or has no credential; near-exhausted quota never passes one over, and only those states hand the request to the next Account in the Pool's order. It prefers the account that already holds a conversation's cached prefix, even one of lower Priority or out of turn, and even after a preferred Account recovers, and falls back at the next selection whenever that Account cannot serve — availability outranks cache locality, and cache locality outranks the Pool's order (ADR-0017, ADR-0031, ADR-0033). The preference is keyed by the session a harness names — a session header, or the `prompt_cache_key` its body carries — or by a hash of the request's cacheable prefix when it names none.
_Avoid_: load balancing, sticky windows, account selection

**Round-robin**:
The **Rotation** a Pool opts into with `rotation: { <provider>: round-robin }`, in which each new conversation goes to the next serving Account after the one the Pool placed a conversation on last, in Account-key order and wrapping after the last key, so new conversations, not requests, spread evenly over the Accounts that can serve; **Priority** and the weekly reset are not read. A conversation holding a cached prefix stays on its Account and takes no turn; one whose Account goes on **Cooldown** or is **Disabled**, or that **Failover** moves, takes the next turn and stays on the Account it lands on. The turn passes over an Account that cannot serve and starts at the first Account key when the relay starts (ADR-0033).
_Avoid_: load balancing, cursor

**Failover**:
Re-serving one client request on a different account of the same provider after the upstream rejects it in a way another account could survive. Each attempt re-enters **Rotation** rather than reusing the account already held, so a failover also moves the conversation's affinity onto the account that served it (ADR-0017).
_Avoid_: retry, fallback, attempt budget

**Pool**:
The set of Accounts of one Provider behind the relay, handed each new conversation by **Rotation**: by **Priority**, or in turn, keeping every Priority and reading none, when set to **Round-robin**.
_Avoid_: account list, fleet, grouping

**Panel**:
One 64-column box of rich CLI output. Its header is `<subject>` or `<subject> ─ <qualifier>` and never carries a colon; a qualifier must add a fact the rows do not carry. Its fact rows are `<label>  <value>` with the label column fitted to that panel; it may also carry list rows — account and model tables with their own fitted columns. The status glyph marks a state value only. A fact row may carry an indented breakdown beneath it, as the token block does (ADR-0024). Plain output is not a panel and does not follow the panel grammar: it prints the same vocabulary one line per subject, and its bytes are not a contract. The `launch` model picker is not a panel either — a full-screen list the operator moves through, painted on the alternate screen in the palette but outside the box.
_Avoid_: card, box, widget

**Refusal**:
A request that reached an outcome no Account is at fault for: a dialect the Provider cannot serve, a body the upstream rejected as malformed, a model or path the upstream answered 404 for (ADR-0034), or a client that hung up before its stream completed. It counts as a failed request so `requests` still equals `successes + failures`, but it never touches the Account's health: no Cooldown, no failure streak, no change to Rotation. Defined by its effect, not by whether the relay asked upstream first.
_Avoid_: rejection, refused request, bad request

**Usage counters**:
The running per-account totals — requests, successes, failures, input, output, cache reads, cache writes and reasoning — broken down per model for the successes and bucketed per **local calendar day**, shown per account in `accounts`, summed relay-wide in `usage` beside a 30-day trend, and persisted to `usage.json` in the provider's auth directory so they survive restarts and upgrades. Cache writes carry their **1h** share beside the total, because a 1h write bills at 2x base input against 1.25x for 5m and the total alone cannot say what one was worth (ADR-0018); the 5m share is the remainder, never stored twice. **input** is the prompt token no cache served — no cache read it and no cache write created it — so `input + cache read + cache write` is the prompt the upstream saw and no token is counted twice: the Anthropic dialect reports the two cache directions beside `input_tokens`, while the OpenAI dialects report them inside `prompt_tokens` and the relay subtracts them as it records. The panels print the four counters under their own words — **Input**, **Cached**, **Uncached**, **Output** — and print neither the cache write nor its 1h share (ADR-0024). **output** is every token the model generated, reasoning included: the Anthropic and OpenAI dialects already report it so, and the relay folds a separate reasoning count into it where a vendor keeps the two apart. The field names and inclusion semantics behind both rules per Provider are in `docs/research/cache-usage-fields-by-provider.md`. **A counter counts outcomes, never attempts**: `requests` is incremented by the same call that increments `successes` or `failures`, so `requests == successes + failures` holds cumulatively and per day by construction, and a request still in flight is counted nowhere (ADR-0015). An outcome is booked to the day it arrived on. Counters recorded before per-model attribution or daily bucketing existed stay only in the account totals. Daily buckets are kept for 90 days. Beside the counters each record persists the instant it last served a request successfully, printed `last ok`; a Refresh does not move it. Cooldowns and failure streaks are not persisted: a fresh process always retries. A record whose credential was deleted keeps its counters and stays in the views; deleting `usage.json` is the only reset.
_Avoid_: stats file, metrics, telemetry

**Input**:
The whole prompt the upstream saw — a request's **Cached** tokens plus its **Uncached** tokens — printed first in a token block.
_Avoid_: prompt tokens, total input

**Cached**:
The prompt tokens an upstream served from its cache, printed with their share of **Input**.
_Avoid_: cache, cache read, cache hit

**Uncached**:
Every prompt token no cache served, which includes the tokens a cache write created. Printed without a breakdown.
_Avoid_: tokens in, in, misses, fresh input

### Threads

**Thread**:
A conversation the anthropic **Upstream** holds for the relay on one **Account**, so that a turn sends only the messages after the last reply instead of the whole conversation.
_Avoid_: session, server-side conversation, stateful conversation, cache

**Plain**:
A request that carries its whole conversation and asks the **Upstream** to hold nothing.
_Avoid_: unthreaded, stateless, full request, fallback

**Declined thread**:
A **Thread** the vendor would not open or continue, which the relay answers by sending the same turn again without that **Thread**, as a new one when the old is gone or busy and **Plain** otherwise, without the client knowing; nothing about it is recorded, so it is never a **Refusal**.
_Avoid_: refusal, rejection, thread error, fallback

### Clients

**Harness**:
A coding agent that calls the relay — claude, pi, openclaw, hermes — as opposed to the vendor CLI whose traffic Cloaking makes a request resemble. It is what the classifier-rewrite tables are keyed by, and what `pengepul launch` takes as its argument.
_Avoid_: client (where the coding agent, not any caller, is meant), agent, tool

### Access and billing identity

**Local API key**:
A key a client must present to reach pengepul's own routes, distinct in direction and issuer from any credential pengepul presents upstream.
_Avoid_: api key (unqualified), bearer token

**Cloaking**:
Rewriting the system blocks and identifying headers of an outbound request so the classifier reads it as first-party vendor CLI traffic.
_Avoid_: masquerade, spoofing, impersonation, billing header

**Classifier**:
The vendor-side billing check that reads a request's system blocks and CLI identity to decide whether it came from an official vendor CLI or a third-party bridge, charging the latter as extra usage.
_Avoid_: billing classifier, detector, filter

## Relationships

- pengepul has four built-in **Providers** — anthropic, codex, grok, antigravity — plus one configured **Provider** per `providers:` config entry with a `base-url`, which may not take a built-in's name. An entry under a built-in's name carries only `allow:`: it narrows the models that built-in serves and is not a **Provider** of its own.
- One **Provider** has zero or more **Accounts**; one **Account** belongs to exactly one **Provider**.
- Within one **Provider** an **Account** is keyed by exactly one email (anthropic, codex, grok, antigravity) or by a label derived from the key (static-key providers), and keys are unique.
- One **Account** holds exactly one credential: an access-token/refresh-token pair for anthropic, codex, grok and antigravity, or one static API key for a configured OpenAI-compatible **Provider**.
- One **Account** holds at most one **Priority**, and a **Pool** that rotates by **Priority** orders its **Accounts** by it; **Priority** never compares across **Pools** or **Providers**.
- One **Pool** rotates one way at a time, set per **Provider** under `rotation:`: by **Priority**, the default, or **Round-robin**. A **Round-robin** **Pool** keeps one turn of its own and reads no **Priority**.
- One **Account** has at most one **Cooldown** in effect, with three duration policies: an ordinary failure cooldown, a longer one for **Reauth**, and a separate ceiling of up to an hour for an account that has never once succeeded — shorter than Reauth's, because it bounds how often a dead key is probed while a Reauth waits for a human (ADR-0020). A **Retry hint** stretches whichever applies to the wait the vendor named, up to a day, and never shortens it. A **Pool** of one account has none of the three: the account keeps serving its failures, and the client sees the vendor's own error (ADR-0027).
- One model id resolves to exactly one **Provider**.
- One client request is served by one **Account** at a time, and **Failover** only moves it between **Accounts** of the same **Provider**.
- **Cloaking** applies to requests bound for the anthropic and codex **Upstreams**; grok, antigravity and configured OpenAI-compatible endpoints are never cloaked. The **Local API key** applies to requests arriving from a client.
- One pengepul endpoint accepts exactly one **Inbound dialect**; one **Provider** accepts exactly one **Dialect** upstream.
- One **Thread** lives on exactly one **Account** and never moves: when **Rotation** or **Failover** hands a conversation to another **Account**, its turn goes there whole and opens a new **Thread** (ADR-0032).
- A **Harness** never holds a **Thread**: it sends the whole conversation on every turn, the relay decides how much of it the **Upstream** already holds, and a **Harness** that names a **Thread** of its own is told to send the conversation whole (ADR-0032).
- One client request records one outcome whatever was sent for it: a **Declined thread** and the request that answers it are one request, and only the answer to the last is counted.
- A conversation whose **Thread** the vendor declined, and whose turn it then took **Plain**, is sent **Plain** on that **Account** from then on; three such conversations in a row rest the **Account**, which is then not asked for a **Thread** for an hour.
- A **Harness** reaches the relay through its own configuration, never through a route made for it (ADR-0007). `pengepul launch` writes that configuration into one process instead of onto disk, so it covers only the **Harnesses** that can be redirected per-process.
- Any **Inbound dialect** may be served by anthropic, codex, grok or antigravity, and **Translation** is what closes the gap; grok speaks only Chat Completions upstream, and the other two dialects are translated onto it. A configured OpenAI-compatible endpoint speaks only Chat Completions upstream too, so Messages is translated onto it and Responses answers 501. count_tokens is anthropic-only and answers 501 elsewhere.
- The antigravity **Upstream** speaks Gemini `generateContent` inside an Antigravity envelope, which is a shape the **Translation** matrix does not carry: its route wraps the Chat request in the envelope and unwraps the Gemini reply, so the matrix still sees Chat Completions and every **Inbound dialect** is served as it is for grok.

## Example dialogue

> **Dev:** "Half my calls came back 503 for about a minute, then cleared on their own. Did an **account** die?"
>
> **Operator:** "No. One **account** hit a **cooldown** after a 429, so **rotation** skipped it. Two of the three were already busy failing, so there was nothing left to hand the request to."
>
> **Dev:** "But it recovered without me. So why does `pengepul accounts` still show one as unavailable?"
>
> **Operator:** "That one is on the long **cooldown** — the **reauth** one. Same mechanism you just waited out, different cause and a very different duration. `pengepul accounts` prints both as unavailable, so the tell is `lastError` reading `refresh token ...; re-run login`, and a cooldown measured in hours rather than seconds. The short **cooldown** doubles per consecutive failure and caps out in minutes, unless the 429 carried a **retry hint** naming a longer wait, and any success clears it. **Reauth** means the **upstream** rejected the refresh token itself — **refresh** can't fix it, so that **account** sits out for a day and comes back only to fail again."
>
> **Dev:** "So the 503 and the unavailable line are unrelated?"
>
> **Operator:** "Same mechanism, different cause. Both are a **cooldown**. Only one of them is something you can wait out. Run `pengepul login --provider anthropic` for that email, then `pengepul accounts --reload` — the **cooldown** clears when the new credential is picked up."
>
> **Dev:** "And the request that got the 503 — did it try the other two first?"
>
> **Operator:** "**Failover** tried, yes. It re-serves on a different **account** of the same **provider**, but only for statuses another **account** could plausibly survive. Every **account** was on **cooldown**, so it ran out of candidates and returned what it had."
>
> **Dev:** "Another pool is set to **round-robin**, but one long conversation keeps landing on the same **account**."
>
> **Operator:** "That's its cached prefix. **Round-robin** decides where a *new* conversation goes: the next **account** after the one the pool placed last. A conversation already running stays on the **account** holding its cache and takes no turn, until that **account** goes on **cooldown** or a **failover** moves it; then it takes the next turn like a new one."
>
> **Dev:** "And the **priority** numbers I set for that pool?"
>
> **Operator:** "Still valid, and unread while the **pool** is round-robin. Set it back to `priority` and reload, and they decide again."

## Flagged ambiguities

- "provider" names both the vendor and a configured entry for that vendor. Resolved: **Provider** means the vendor. For a configured OpenAI-compatible endpoint, the config entry is the Provider; for anthropic, codex, grok and antigravity no config entry registers them because they are built in, and an entry under their name carries only `allow:`.
- "claude" appears as an alias for anthropic in stored credentials. Resolved: **anthropic** is the only spelling an operator uses or types.
- "account", "credential" and "token" all name the same file under the auth directory across the README, the CLI and the source. Resolved: **Account** is the domain noun — the identity, its credential, and its record. Credential is the secret inside an account. Token is a wire artifact and never means the account.
- Accounts are keyed by email. Resolved: read the field as the account key, not as an address.
- "backoff", "lockout" and "unavailable" appear across the README, the CLI and the admin output for one mechanism. Resolved: there is one **Cooldown** with three duration policies — an ordinary failure cooldown (up to five minutes), a longer **Reauth** cooldown (24 hours), and a **never-succeeded cooldown** (up to one hour) for an account that has never once served a request (ADR-0020). The never-succeeded ceiling is shorter than the Reauth one, not longer: it bounds how often a dead key is probed, while a Reauth waits for a human. A **Retry hint** on a 429 or 503 stretches the policy's step to the wait the vendor named, up to a day. Say "failure cooldown", "reauth cooldown" and "never-succeeded cooldown" when the durations must be distinguished.
- "API key" covers two unrelated secrets: the keys clients present to pengepul, and the credentials pengepul presents upstream. Resolved: **Local API key** is what clients present; the upstream credential is what pengepul presents upstream. They point in opposite directions on the wire.
- "cloaking" and "masquerade" are used interchangeably. Resolved: **Cloaking** is the domain term.
- "refused" suggests itself for a **Thread** the vendor will not take. Resolved: that is a **Declined thread**. A **Refusal** is a recorded outcome of a client request; a **Declined thread** is an attempt the relay made on its own, answered by another attempt, and recorded nowhere.
- "plain" also names the CLI's unstyled output. Resolved: **Plain** as a term is a request; the output style is written "plain output".
- "declined" suggests itself for every threaded turn the relay sends again. Resolved: only a **Thread** the vendor said no to is a **Declined thread**. A vendor fault on a continue is sent again **Plain** as well, and nothing is held against the conversation or the **Account** for it.
- "session" names what a **Harness** calls its conversation and suggests itself for what the vendor holds. Resolved: a session is the key a **Harness** names for **Rotation**; the vendor holds a **Thread**, and one session may hold several conversations, each with its own.
- "refresh" names both the secret an account holds and the act of replacing its expiring access token. Resolved: **Refresh** is the act. The secret is the refresh token.
- "round-robin with sticky windows" survived in `docs/`, contradicting the README. Resolved: **Rotation** has no stickiness in the sense of a fixed window or a client-level pin, and it is round-robin only in a Pool set to **Round-robin**. By default a new conversation goes to the serving Account of smallest **Priority** by the tie-breakers above, not to the account after the one used last; a **Round-robin** Pool hands it to the account after the one it placed last, per conversation and never per request. Either way, the one thing **Rotation** remembers about a conversation is which account last served its cacheable prefix, as a preference that a Cooldown overrides and that neither **Priority** nor the turn does (ADR-0017, ADR-0031, ADR-0033). Nothing is keyed on a client or a credential.
- "priority" names both the number an Account carries and the default `rotation:` setting. Resolved: **Priority** is the number; the setting `priority` means the Pool rotates by **Priority**, and the other setting is **Round-robin**, which keeps the Pool's Priorities and reads none of them.
- "pool" and "pooling" name both the whole relay and one provider's accounts. Resolved: **Pool** is one Provider's set of Accounts; the process serving every pool is the relay.
- The uncached counter is printed as `in` and read as the input, while the payload calls the same field `input`. Resolved: **Input** is the printed row for the whole prompt; the recorded counter keeps the field name `input` (`totalInputTokens` on the wire) and holds only the token no cache read or wrote, so it is narrower than the printed **Uncached** by the cache write. Both words are needed, and neither is renamed on the wire (ADR-0024).
- The CLI printed cooldown accounts as "unavailable". Resolved: operator-facing output says "on cooldown" with the remaining time, and "unavailable" never names a **Cooldown**. It names the other state instead, one word in both styles: an account that cannot serve and has no cooldown to wait out — a record whose credential file the auth directory no longer holds. `accounts` prints it as `unavailable` plain and `● unavailable` rich, which is also the word the payload's `available: false` field uses. An earlier cut split the two styles, `unresponsive` in rich, on the argument that plain's bytes were frozen; those bytes are the plain branch's, so matching rich to plain cost nothing.
