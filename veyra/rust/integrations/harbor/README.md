# Soro on Harbor (Terminal-Bench 2.0)

`soro_harbor_agent.py` is a Harbor agent (`SoroAgent`) that runs `soro run --terminal` against a Harbor task environment.

## How it works

- soro runs on the host, and each of its commands goes into the task environment through `environment.exec`. That covers shell commands, snapshots, `tar` checkpoints, the environment probe and verification. Any Harbor environment works the same way: local Docker, Daytona and others.
- The link is a small local exec bridge (`bridge_client.py`, used as soro's `exec_prefix`).
  - `exec` has no stdin and returns text, so binary data moves through `upload_file`/`download_file`.
  - stdin, such as a checkpoint archive being restored, is uploaded to a temporary file.
  - stdout and stderr are written to files in the container and downloaded.
  - Exit codes are preserved, and the temporary files are removed after each call.
- `setup()` finds the task's working directory (`pwd`), and soro uses it as `container_root`.
- After the run, `AgentContext` gets the token counts plus metadata: soro's outcome, steps, gate results and bridge calls. The soro run log and report are copied into the agent's logs directory.

## Run

```
pip install harbor        # or follow Harbor's install docs
harbor run --dataset terminal-bench@2.0 -n 4 \
    -a integrations.harbor.soro_harbor_agent:SoroAgent -m <model id> \
    --ak soro_bin=/abs/path/to/soro --ak endpoint=https://<openai-compatible>/v1 --ak api_key_env=<ENV VAR NAME>
```

Run it from `veyra/rust` so that `integrations.harbor...` can be imported, or put that directory on `PYTHONPATH`.

Agent kwargs (`--ak key=value`):

| key | default | meaning |
|---|---|---|
| `soro_bin` | `soro` | path to the soro binary |
| `endpoint` | `http://127.0.0.1:1234/v1` | the model's OpenAI-compatible URL (Harbor reserves `base_url`) |
| `api_key_env` | none | name of the env var that holds the key (never the key itself) |
| `model` | the `-m` value | model id sent to the endpoint |
| `max_steps` / `max_wall_s` / `max_tokens` | 80 / 1800 / 3,000,000 | budgets (phases are driven by these) |
| `cmd_timeout_s` | 180 | per-command timeout |
| `verify_llm` | true | fresh-context verifier in the finish gate |
| `extra_toml` | none | raw TOML appended to the generated `soro.toml` |

## Tested

`tests/e2e/harbor_adapter.py` drives `SoroAgent.setup()`/`run()` against a Harbor-shaped environment (async `exec` / `upload_file` / `download_file`) backed by a real Docker container, with a scripted model. All 7 checks pass:
- the working directory is detected;
- the gate blocks a premature "done" and then passes;
- the fix lands in the container, and the verifier's damage is undone through `tar` over upload/download;
- 500-line output is digested;
- `AgentContext` is filled;
- temporary files are cleaned up;
- rollback works.

## Real Terminal-Bench 2.0 runs (Groq `openai/gpt-oss-120b`, free tier, Harbor 0.28, local Docker, 1 trial each)

| task | reward | soro outcome | wall | steps | notes |
|---|---|---|---|---|---|
| `fix-git` (first passing run) | 1.0 | hit the time budget | 872 s | 48 | 504 s waiting on 429s; the same unchanged file was read 6 times. Read dedupe, observation aging and rate pacing were added afterwards |
| `prove-plus-comm` (final run) | 1.0 | **clean `done`**, gate passed first time | 30 s | 5 | a rejected `apply_patch` call was salvaged from `failed_generation` and applied by the built-in patcher; 0 retries |

Earlier failed runs of these two tasks are what drove the fixes:
- recovery from bad tool calls;
- a one-call bridge;
- read dedupe and aging;
- salvaging rejected calls;
- the built-in `apply_patch`.

These are single trials on one model, not a benchmark score. Official Terminal-Bench numbers use 5 trials per task.

## Not verified yet

- **The rest of Terminal-Bench.** Only two tasks have run, on one model, with 1 trial each. There's no head-to-head comparison against Harbor's `terminus-2` yet.
- **Leaderboard submission.** How to submit to the Terminal-Bench leaderboard isn't documented in Harbor's docs (as of 2026-12-08).
