# Enabled accounts and Codex quota

## Goal
Show enabled credentials by default and give operators Codex quota readings alongside account health.

## Non-goals
No deploy, inferred quota, changes to request selection, account toggles, status, usage, or filtering of the admin API.

## Acceptance criteria
- AC-1. In both terminal styles, `accounts` keeps enabled accounts including cooldown and reauth, hides disabled and missing credentials, omits empty providers and counts displayed rows. `--all` restores every account. Both modes support `-v` and `--reload`.
- AC-2. Codex reports 5h and 7d usage and reset times from HTTP headers, SSE, WebSocket and the usage endpoint. Missing and expired readings show n/a. No other provider gains Codex readings.
- AC-3. Respect quota polling settings, persist observations per account, and skip disabled, removed and reauth credentials. Preserve Codex selection order and display order despite new weekly reset data.
- AC-4. A single authenticated usage GET without a model request must provide an independent comparison with the displayed values. Keep credentials and identifiers out of logs.

## Verification
Run `cargo fmt --check`, `TMPDIR=/tmp cargo test --locked --offline --no-fail-fast`, `cargo build --locked --offline`, and `cargo clippy --locked --offline --all-targets --all-features -- -D warnings`. Check `pengepul accounts --help`, plain and rich fixture output, and a single GET to `https://chatgpt.com/backend-api/wham/usage` using the local Codex login with no retries or redirects. Compare the usage windows with the new parser and CLI using a redacted fixture.
