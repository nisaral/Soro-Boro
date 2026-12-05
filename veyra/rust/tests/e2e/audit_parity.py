"""Diff Rust `soro audit` against Python `soro_audit --dry-run` on the saved raw tool lists."""
import json, os, subprocess, sys, tempfile, pathlib
SORO, PYSRC, RAWDIR = sys.argv[1], sys.argv[2], pathlib.Path(sys.argv[3])
HERE = pathlib.Path(__file__).parent.resolve()
ok = True
for raw in sorted(RAWDIR.glob("*.json")):
    d = pathlib.Path(tempfile.mkdtemp())
    cmd = f'"{sys.executable}" "{HERE / "replay_server.py"}" "{raw}"'
    env = {**os.environ, "PYTHONPATH": PYSRC}
    for k in ["GITHUB_TOKEN", "GH_TOKEN", "OPENAI_API_KEY", "ANTHROPIC_API_KEY", "DATABASE_URL"]: env.pop(k, None)
    subprocess.run([sys.executable, "-m", "soro_audit.cli", "--stdio", cmd, "--dry-run", "--json", str(d / "py.json")],
                   env=env, capture_output=True, text=True, check=True)
    py = json.loads((d / "py.json").read_text())
    rs = json.loads(subprocess.run([SORO, "audit", "--tools-json", str(raw), "--json"], capture_output=True, text=True, check=True).stdout)["file"]
    diffs = []
    for k in ("total_tools", "missing_hint_count"):
        if py[k] != rs[k]: diffs.append(f"{k}: py={py[k]} rs={rs[k]}")
    for a, b in zip(py["tool_audits"], rs["tool_audits"]):
        for k in ("name", "declared_hints", "has_explicit_hints"):
            if a[k] != b[k]: diffs.append(f"{a['name']}.{k}: py={a[k]} rs={b[k]}")
    print(f"{raw.name}: {rs['total_tools']} tools, missing={rs['missing_hint_count']}, "
          f"rust-only: conflicts={rs['hint_conflict_count']} destructive_unflagged={rs['destructive_unflagged_count']} -> "
          + ("MATCH" if not diffs else "DIFF\n  " + "\n  ".join(diffs)))
    ok &= not diffs
sys.exit(0 if ok else 1)
