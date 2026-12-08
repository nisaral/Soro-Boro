# `soro run` on Harvey's Legal Agent Benchmark (LAB)

This is the benchmark used in "Don't Train the Model, Evolve the Harness" (Niklaus, 2026):
- Each task gives the agent a folder of documents (contracts, emails, spreadsheets, decks) and asks for one deliverable, such as a memo, an issue list or a draft.
- An LLM judge grades the deliverable against expert rubric criteria, with one call per criterion.

**Leaderboard status:** Harvey launched LAB without a leaderboard and plans one later. For now, results are comparable to the published numbers below, not ranked.

| harness (held-out test, pooled criterion rate) | |
|---|---|
| vanilla agent on DeepSeek-V4-Pro (article) | 63.4% |
| evolved harness on DeepSeek-V4-Pro (article) | 80.1% |
| Pi / Goose / mini-swe-agent (article) | 45.4% / 23.2% / 3.5% |

## Pieces

- **`workspace_server.py`**: an MCP server, standard library only, with these tools:
  - reading: `list_documents`, `read_document` (docx, xlsx and pptx via zip XML; PDF via `pdftotext`; text), `search_documents`;
  - writing: `write_file` and `append_file`, which accept paths **only inside `output/`**. A `.docx` deliverable is written as a real Word file.
  - Soro's gate approves only those two write tools, so the server refuses writes outside `output/` and the gate refuses writes from any other tool.
- **`run_lab.py`**: runs the tasks.
  - It copies each task's documents into a fresh workspace, runs `soro run`, then grades the top-level files of `output/` with an OpenAI-compatible judge, one call per criterion.
  - Each task gets a `scores.json` that uses LAB's field names.
  - The overall output can be read by `bench/evolve/meta_harness.py`.
- **`make_split.py`**: builds a frozen split.
  - dev: one task per practice area (about 24);
  - held-out test: 100 tasks, round-robin over areas.

LAB's field names are read leniently, because the adapter was written before the LAB schema was available. Check `load_task` against the real `task.json` files on first use.

## Run

```
git clone https://github.com/harveyai/harvey-labs           # task data (check its license)
python bench/lab/make_split.py --root ../harvey-labs
python bench/lab/run_lab.py <soro> --root ../harvey-labs --split dev \
    --model <agent model> --base-url <OpenAI-compatible URL> --key-env AGENT_KEY \
    --judge-model claude-sonnet-4-6 --judge-base-url https://api.anthropic.com/v1 --judge-key-env ANTHROPIC_API_KEY \
    --out lab_dev.json
```

Evolve the harness on LAB:

```
python bench/evolve/meta_harness.py eval bench/evolve/candidates/add_deliverable_landing.json --bench lab \
    --bench-arg=--root=../harvey-labs --bench-arg=--judge-model=claude-sonnet-4-6 \
    --bench-arg=--judge-base-url=https://api.anthropic.com/v1 --bench-arg=--judge-key-env=ANTHROPIC_API_KEY \
    --soro <soro> --model M --base-url U --key-env K --trials 3
```

**Cost.** One dev evaluation is 24 tasks × 3 trials × (agent rollout plus about 60 judge calls). The article reports $120–160 per 100-task test run with prompt caching. The judge is the main cost; a cheaper judge lowers it but makes results less comparable to the article.
