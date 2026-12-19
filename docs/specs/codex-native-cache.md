# Codex caching for Hermes and OpenClaw

## Scope

Preserve the native Responses SSE request and cache behavior for each
client on the same Codex account. Measure active follow-ups separately
for each path. The target is at least 98% cached input per path.

For Chat Completions clients, preserve explicit keys and session headers.
Derive a fallback from rotation affinity when both are missing. For GPT-6.2
and later, translate the instruction block into a leading developer message.
Leave explicit native Responses instructions intact.

## Native transport check

The test used Hermes ResponsesApiTransport with the OpenAI SDK and
OpenClaw's streamOpenAICodexResponses with SSE. OpenClaw used
`compat.cachesInstructions = false` explicitly for gpt-6.3-astra. Its
installed catalog had this option for gpt-6.2-astra and lacked a 6.3 preset.

A loopback test server counted requests and checked the session and cache
fields. For direct requests it substituted the account credentials and
forwarded to Codex. For relay requests it forwarded to a temporary
Pengepul instance using a temporary relay key with a synthetic account ID
in the format OpenClaw expects. The clients received no upstream OAuth
secrets. All four paths used a distinct session ID at the beginning of an
otherwise equivalent synthetic developer message of about 7,500 tokens.

Each session requested a short reply, then a call to a zero-argument
fixture tool, then supplied the tool result. The first request had zero
cache reads in each session. The table excludes the first request and
uses total cached input divided by total input over the two follow-ups.

| Transport | Path | Cached | Input | Cache share |
| --- | --- | ---: | ---: | ---: |
| Hermes | Direct | 15,029 | 15,082 | 99.65% |
| Hermes | Pengepul | 15,027 | 15,080 | 99.65% |
| OpenClaw | Direct | 15,029 | 15,082 | 99.65% |
| OpenClaw | Pengepul | 15,033 | 15,086 | 99.65% |

The four sessions received streaming deltas, a function call and the
expected final text. Each billed 24 and 29 uncached input tokens on the
two follow-ups. The requests used low reasoning effort. All responses
reported zero reasoning tokens. These observations cover 12 requests and
do not establish parity for nonzero reasoning, idle sessions, WebSockets
or the full agent runtimes. The earlier Chat Completions replay reused
previously sent prefixes, so its numbers are excluded.
