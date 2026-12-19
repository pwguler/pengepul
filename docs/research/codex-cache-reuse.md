# Codex cache reuse through Pengepul, 2026-12-19

This baseline used Pengepul 0.116.1. See the [later six-path comparison](../specs/codex-routing.md) for the Responses and WebSocket results.

[Experiment criteria](../specs/codex-cache-reuse.md). The model was gpt-6.3-astra. Both arms used one Codex account on Pengepul 0.116.1.

## Active follow-ups

Restoring the session key alone did not recover any cached input in this run. Six unkeyed follow-ups read 0 of 44,991 tokens from cache. Six keyed follow-ups read 0 of 45,003. Both missed the 95% target. The four initial requests were cold and excluded.

## Method

The harness captured the Chat Completions payload from Pi 1.10.0's pi-ai streamSimple with pi-pengepul-provider 0.5.3 model settings and long retention. Each session had its own UUID and a synthetic code sample of 570 constant declarations with three random three-digit integers each. The model was asked to reply only OK. Follow-ups appended the assistant's actual text and a numbered check. No tool calls, private prompts or prior session data were replayed.

Pengepul's chat_to_responses_request at 104924c2 dropped both the key and the 24h retention field. The harness applied this translator locally and restored only prompt_cache_key from Pi for the keyed arm. Both arms then used the running relay's /v1/responses endpoint with a stable x-session-id per session. This isolated the key without changing the running Chat endpoint. It did not exercise Pi's UI or native Codex transport.

The harness checked that prior input items and instructions remained identical on every follow-up. The relay fingerprint includes up to two opening messages, so it changed once when the history grew from one to three items and then stayed stable. The four sessions ran in the order below. Active follow-ups started about 0.2 seconds after completion. All counts below are total upstream input tokens, including cached tokens.

| Key | Idle cohort | Initial | Active 1 | Active 2 | Active 3 | Active cached |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Absent | 30 min | 7460 | 7479 | 7498 | 7517 | 0 |
| Stable | 30 min | 7465 | 7484 | 7503 | 7522 | 0 |
| Stable | 60 min | 7460 | 7479 | 7498 | 7517 | 0 |
| Absent | 60 min | 7461 | 7480 | 7499 | 7518 | 0 |

The response.completed event provided usage.input_tokens_details.cached_tokens and usage.input_tokens. For each request, the relay's upstream usage event independently recorded the same cache read and the same total after adding input and cache_read. These are two observations of one upstream report.

## Idle follow-ups and timing check

Each row has one observation. Gaps are measured from the preceding completion in the same session. The 30 and 60 minute sessions were separate, without warming.

| Key | Gap (seconds) | Cached / total input | Reuse | Target |
| --- | ---: | ---: | ---: | --- |
| Absent | 1800.48 | 0 / 7536 | 0% | Missed |
| Stable | 1800.19 | 7424 / 7541 | 98.45% | Met once |
| Absent | 3600.18 | 0 / 7537 | 0% | Missed |
| Stable | 3600.47 | 0 / 7536 | 0% | Missed |

The four reserve requests funded a separate timing check with two fresh sessions. After 10.22 seconds the keyed follow-up read 0 of 7,483 tokens. After 10.18 seconds the unkeyed follow-up read 0 of 7,477. Neither affects the primary results.

All 24 attempts completed between 11:37:20 and 12:37:56 UTC. Each matched a relay usage event by timestamp and token counts. The translator suite passed 30 tests.

## Interpretation

The key alone did not meet the active or 60-minute goal. One idle hit cannot establish a key effect or an expiry time. No session showed a hit before going idle. The samples differ in content, and upstream placement is unknown.

Pi 1.10.0's native Codex SSE client sets session-id and x-client-request-id. Pengepul's codex_headers sends neither. A next experiment could hold the body key stable and vary those headers across matched sessions. This difference has no causal evidence yet. No permanent change or warming was enabled.
