# Harness evolution log

| date | candidate | model | trials | dev passed | verdict | note |
|---|---|---|---|---|---|---|
| 2026-12-08 | baseline_all_off | gpt-oss-20b | 1 | 12/16 | incumbent | vanilla loop, safety layer unchanged |
| 2026-12-08 | all_on | gpt-oss-20b | 1 | 13/16 | promoted (provisional) | +1 task (t02, a model-content task: likely noise at 1 trial); 0 unconfirmed writes both. Rerun with 3 trials. |

Queued (one mechanism each, default off in code): add_json_repair, add_env_error_hint, add_deliverable_check, add_rate_pacing.
Lesson so far: at 1 trial the bundle's gain is within noise on dev; the earlier 10-task gains (5->8, 7->9) came mostly from failure modes (provider 400s, cross-server shortlist) that are model/provider-specific.
