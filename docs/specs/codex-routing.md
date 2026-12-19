# Optional Codex routing for local accounts

## Goal
Match the local Codex routing controls in CLIProxyAPI 4bcc50d through an opt-in Pengepul profile. Compare native Pi SSE and Codex CLI WebSocket workloads directly and through each relay.

## Non-goals
No production deploy, Home cluster, changes to other providers, replay of submitted socket turns or extra live retries. Leave all prior configurations on the existing selector.

## Acceptance criteria
- AC-1. An absent profile preserves existing behavior. Validate strategies, duration, weights, priorities, prefixes, retry and cooldown settings. Unknown settings fail closed.
- AC-2. Select eligible priority tiers using round-robin, weighted round-robin or fill-first. Honor the prefix constraint. Isolate weighted credits by eligible set and model.
- AC-3. Support optional affinity with expiring bindings, subagent inheritance, guardian selection, explicit identifiers and prefix matching across compaction.
- AC-4. Support any, quota and never rebinding, and never overrides by model. Respect retry rounds, credential caps, retry intervals, cooldown duration, persistence and exhaustion status. Keep each live socket on one account.
- AC-5. Compare active follow-up token counts and cache reads independently for six paths. Target at least 98% per path. Use synthetic inputs, count all attempts including prewarm against the 24-request limit and report differences.

## Verification
- AC-1 through AC-4. Run `TMPDIR=/tmp cargo test --locked --offline --no-fail-fast`, `cargo fmt --check`, `cargo build --locked` and `cargo clippy --locked --all-targets --all-features -- -D warnings`.
- AC-5. Review upstream usage and event counts from Pi 1.10.0 and Codex CLI 0.179.0 app-server on the same Astra account. Use two Pi follow-ups and one WebSocket continuation per path. Never count prewarm or cold requests as follow-ups.

## Active results on 2026-12-19

A single local OAuth account served synthetic Astra prompts through isolated
loopback processes. Pi used the native SDK directly and the Pi Pengepul
provider at b63d79b for both relay endpoints. Codex ran two app-server turns
in a fresh temporary home per path. A local WebSocket bridge counted outgoing
frames and supplied credentials. The CLI kept one connection per path and
used previous_response_id on the second turn. CLIProxyAPI ran at 4bcc50d.
Pengepul used the optional affinity profile with automatic retries disabled.
The live run preceded the final offline changes to cooldown and session matching.

| Client | Path | Cached / total follow-up input | Reuse |
|---|---|---:|---:|
| Pi SSE | Direct | 15,104 / 15,146 | 99.72% |
| Pi SSE | Pengepul | 15,104 / 15,146 | 99.72% |
| Pi SSE | CLIProxyAPI | 15,104 / 15,146 | 99.72% |
| Codex CLI WS | Direct | 11,870 / 11,891 | 99.82% |
| Codex CLI WS | Pengepul | 11,873 / 11,894 | 99.82% |
| Codex CLI WS | CLIProxyAPI | 11,873 / 11,894 | 99.82% |

Each follow-up had 21 uncached tokens. The CLI's total input differed by
three tokens between direct and relay paths. The client emitted one extra
prewarm frame on the CLIProxyAPI path. This run does not establish a cause.
A separate Pi lookup tool round trip returned OK and read 7,547 of 7,574
tokens on each path. The counter reserved 23 of 24 attempts including one
local failure before dispatch while parsing a native Uint8Array request.
There were no background warming requests. These samples measure active
reuse only. They do not establish idle retention or identical wire bytes.
Multi-account routing and cooldown checks use synthetic credentials.
