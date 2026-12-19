# Codex cache reuse in Pi

## Goal
Measure whether preserving Pi's session key improves gpt-6.3-astra prompt reuse through Pengepul. The target is at least 95% for active follow-ups, after 30 minutes idle and after 60 minutes idle, independently.

## Non-goals
No permanent change to the relay, provider or account settings. No private conversation replay, retention override or background warming. Warming needs a separate decision and budget after the idle measurements.

## Acceptance criteria
- AC-1. Four independent synthetic sessions on one Codex account cover the cross product of key absent or stable and idle interval 30 or 60 minutes. Each uses a distinct opening of roughly 8,000 tokens and grows by short turns. Use Pi's Chat payload and Pengepul's Chat to Responses translation for both arms. Only the treatment restores Pi's key. Keep retention absent in both.
- AC-2. Each session has one initial request, three active follow-ups and one idle follow-up timed from the last active completion. No intervening request on that session. Limit the entire run to 24 Astra attempts including failures and retries.
- AC-3. Report each arm separately. Divide the sum of upstream cached input tokens by the sum of total upstream input tokens for each scenario, excluding initial requests. Missing usage is inconclusive. A scenario passes at 95% or higher. Report individual observations since each idle cell has one sample.
- AC-4. If reuse falls short, inspect account continuity, prefix stability and upstream usage within budget. Distinguish measured effects from hypotheses. Do not claim a production fix from this experiment.

## Verification
- Check the production translator with `cargo test --locked --test translate`.
- Demo and outside check for AC-1 through AC-4 are the recorded run in `docs/research/codex-cache-reuse.md` and the relay's independent usage events. Compare each completion against `journalctl --user -u pengepul --since "2026-12-19 11:36:00 UTC" -o cat | grep 'upstream usage' | grep 'gpt-6.3-astra'` locally. Omit account identifiers from the report.
