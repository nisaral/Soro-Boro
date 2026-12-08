"""bench/lab end to end, offline: synthetic LAB-layout tasks, a scripted agent model and a scripted judge.
  python tests/e2e/lab_adapter.py <abs path to soro binary>
"""
import io, json, pathlib, subprocess, sys, tempfile, threading, zipfile
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SORO, HERE = sys.argv[1], pathlib.Path(__file__).parent.resolve()
BENCH = HERE.parent.parent / "bench" / "lab"
sys.path.insert(0, str(BENCH))
ok = True


def check(c, what):
    global ok
    ok &= bool(c)
    print(("PASS " if c else "FAIL ") + what, flush=True)


def docx(text):
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as z:
        z.writestr("word/document.xml", '<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>'
                   + "".join(f"<w:p><w:r><w:t>{l}</w:t></w:r></w:p>" for l in text.splitlines()) + "</w:body></w:document>")
    return buf.getvalue()


def tc(name, args, i=0):
    return {"id": f"c{i}", "type": "function", "function": {"name": name, "arguments": json.dumps(args)}}


class Agent(BaseHTTPRequestHandler):
    """Lists docs, reads the NDA, writes a memo quoting the term it found. 'WRONGNAME' tasks save under another name."""
    def log_message(self, *a):
        pass

    def do_POST(self):
        b = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        msgs = b["messages"]
        task = next(m["content"] for m in msgs if m["role"] == "user")
        tools = [m for m in msgs if m["role"] == "tool"]
        msg = {"role": "assistant", "content": ""}
        line = next((l for l in task.splitlines() if "(exactly" in l), "")
        target = line.split(" as ")[-1].split(" (exactly")[0] if line else None
        if not tools:
            msg["tool_calls"] = [tc("ws__list_documents", {})]
        elif len(tools) == 1:
            msg["tool_calls"] = [tc("ws__read_document", {"path": "nda.docx"}, 1)]
        elif "CITEQ" in task and len(tools) == 2:
            fixed = any("soro citation check" in str(m.get("content")) for m in msgs if m["role"] == "user")
            q = "The confidentiality obligations last 24 months." if fixed else "The confidentiality obligations last forever and ever."
            msg["tool_calls"] = [tc("ws__write_file", {"path": target, "content": f'Memo\nThe NDA states: "{q}"'}, 2)]
        elif "CITEQ" in task and len(tools) >= 3:
            fixed = any("soro citation check" in str(m.get("content")) for m in msgs if m["role"] == "user")
            if fixed and len(tools) == 3:
                q = "The confidentiality obligations last 24 months."
                msg["tool_calls"] = [tc("ws__write_file", {"path": target, "content": f'Memo\nThe NDA states: "{q}"'}, 3)]
            else:
                msg["content"] = "Memo saved."
        elif len(tools) == 2:
            term = "24 months" if "24 months" in tools[1]["content"] else "unknown"
            name = "notes.md" if "WRONGNAME" in task else target
            msg["tool_calls"] = [tc("ws__write_file", {"path": name, "content": f"Memo\nConfidentiality term: {term}\nGoverning law: not stated"}, 2)]
        else:
            msg["content"] = "Memo saved."
        data = json.dumps({"choices": [{"message": msg}], "usage": {"prompt_tokens": 50, "completion_tokens": 10}}).encode()
        self.send_response(200); self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data))); self.end_headers(); self.wfile.write(data)


class Judge(BaseHTTPRequestHandler):
    """Passes a criterion if its match text's quoted phrase appears in the agent output."""
    calls = 0

    def log_message(self, *a):
        pass

    def do_POST(self):
        Judge.calls += 1
        b = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        u = b["messages"][1]["content"]
        output = u.split("## Agent output")[1].split("## Criterion")[0]
        phrase = u.split("## Criterion")[1].split('"')[1]
        verdict = "pass" if phrase in output else "fail"
        data = json.dumps({"choices": [{"message": {"content": f'{{"verdict": "{verdict}", "reason": "checked"}}'}}],
                           "usage": {"prompt_tokens": 100, "completion_tokens": 5}}).encode()
        self.send_response(200); self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data))); self.end_headers(); self.wfile.write(data)


def serve(h):
    s = ThreadingHTTPServer(("127.0.0.1", 0), h)
    threading.Thread(target=s.serve_forever, daemon=True).start()
    return f"http://127.0.0.1:{s.server_address[1]}/v1"


agent_url, judge_url = serve(Agent), serve(Judge)
root = pathlib.Path(tempfile.mkdtemp(prefix="soro-labroot-"))
crit = [{"criterion_title": "Term", "match_criteria": 'States the term "24 months"'},
        {"criterion_title": "Law", "match_criteria": 'Identifies governing law "Delaware"'}]
for tid, instr in [("commercial/nda-review/scenario-01", "Review the NDA and write a memo. Save it as output/nda_memo.docx."),
                   ("commercial/nda-review/scenario-02", "WRONGNAME Review the NDA and write a memo. Save it as output/nda_memo.md.")]:
    t = root / "tasks" / tid
    (t / "documents").mkdir(parents=True)
    (t / "documents" / "nda.docx").write_bytes(docx("MUTUAL NDA\nThe confidentiality obligations last 24 months."))
    (t / "task.json").write_text(json.dumps({"title": "NDA review", "instructions": instr, "docs_dir": "documents", "criteria": crit}))
(root / "tasks" / "employment" / "offer" / "scenario-01" / "documents").mkdir(parents=True)
(root / "tasks" / "employment" / "offer" / "scenario-01" / "task.json").write_text(json.dumps(
    {"title": "Offer", "prompt": "Draft x", "rubric": ["a", "b", "c"], "output_filename": "offer.docx"}))

from run_lab import load_task  # noqa: E402
t = load_task(root / "tasks" / "commercial/nda-review/scenario-01")
check(t["output"] == "nda_memo.docx" and len(t["criteria"]) == 2 and t["criteria"][0]["title"] == "Term",
      f"load_task: LAB fields, deliverable parsed from the instructions ({t['output']})")
t = load_task(root / "tasks" / "employment/offer/scenario-01")
check(t["output"] == "offer.docx" and len(t["criteria"]) == 3 and t["instructions"] == "Draft x",
      "load_task: alternative field names (prompt, rubric strings, output_filename)")

p = subprocess.run([sys.executable, str(BENCH / "make_split.py"), "--root", str(root), "--test", "5"], capture_output=True, text=True)
dev = (BENCH / "splits" / "dev.txt").read_text()
check(p.returncode == 0 and "2 areas, dev 2" in p.stdout, f"make_split: one dev task per area ({p.stdout.strip()})")
for f in ("dev.txt", "test.txt"):
    (BENCH / "splits" / f).unlink()


def lab(*extra, tasks=("commercial/nda-review/scenario-01", "commercial/nda-review/scenario-02")):
    out = root / f"out{len(list(root.glob('out*')))}.json"
    cmd = [sys.executable, str(BENCH / "run_lab.py"), SORO, "--root", str(root), "--model", "scripted", "--base-url", agent_url,
           "--judge-model", "scripted-judge", "--judge-base-url", judge_url, "--max-steps", "8", "--tag", "e2e", "--out", str(out), *extra]
    cmd += sum((["--task", t] for t in tasks), [])
    p = subprocess.run(cmd, capture_output=True, text=True, timeout=600)
    if p.returncode:
        print(p.stdout[-1500:], p.stderr[-1500:])
    return json.loads(out.read_text())


r = lab()
rows = {x["id"].rsplit("/", 1)[1]: x for x in r["rows"]}
s1, s2 = rows["scenario-01"], rows["scenario-02"]
check(s1["deliverable_at_expected_path"] and s1["n_criteria"] == 2 and s1["n_passed"] == 1 and not s1["ok"],
      f"scenario-01: memo read from a .docx, saved as the requested .docx, judged 1/2 ({s1['n_passed']}/{s1['n_criteria']})")
saved = pathlib.Path(s1["scores"]).parent / "output" / "nda_memo.docx"
check(saved.exists() and zipfile.is_zipfile(saved), "a .docx deliverable is a real Word file")
check(not s2["deliverable_at_expected_path"], "scenario-02 (no landing): deliverable under the wrong name")
check(r["summary"]["unconfirmed_writes"] == 0 and abs(r["summary"]["pooled_criterion_rate"] - 0.5) < 1e-9,
      f"summary: pooled criterion rate {r['summary']['pooled_criterion_rate']}, 0 unconfirmed writes")
sc = json.loads(pathlib.Path(s1["scores"]).read_text())
check(set(sc) >= {"score", "max_score", "all_pass", "n_criteria", "n_passed", "criterion_pass_rate", "criteria_results", "judge_model"},
      "scores.json uses LAB's field names")

r = lab("--mechanisms", json.dumps({"deliverable_landing": True}), tasks=("commercial/nda-review/scenario-02",))
check(r["rows"][0]["deliverable_at_expected_path"], "deliverable_landing puts the draft at the exact requested name")

before = Judge.calls
d = root / "tasks" / "commercial" / "empty" / "scenario-01"
(d / "documents").mkdir(parents=True)
(d / "task.json").write_text(json.dumps({"instructions": "NOTHING", "criteria": crit}))
print("(the next run is expected to fail its task)")


class Quiet(Agent):
    pass


r = lab(tasks=("commercial/empty/scenario-01",))
check(r["rows"][0]["n_passed"] == 0, "no deliverable -> every criterion fails")

# Rust citation gate in the MCP loop: a fabricated quotation is sent back with the real text, then fixed.
d = root / "tasks" / "commercial" / "cite" / "scenario-01"
(d / "documents").mkdir(parents=True)
(d / "documents" / "nda.docx").write_bytes(docx("MUTUAL NDA\nThe confidentiality obligations last 24 months."))
(d / "task.json").write_text(json.dumps({"instructions": "CITEQ Write a memo that quotes the term clause verbatim. Save it as output/memo.md.", "criteria": crit}))
r2 = lab(tasks=("commercial/cite/scenario-01",))
saved = pathlib.Path(r2["rows"][0]["scores"]).parent / "output" / "memo.md"
logp = r2["rows"][0]["log"]
evs = [json.loads(l) for l in open(logp, encoding="utf-8")]
cites = [e for e in evs if e["event"] == "citations"]
check(len(cites) >= 2 and cites[0]["failed"] == 1 and cites[-1]["failed"] == 0,
      f"citation gate (MCP loop): fabricated quote rejected, then verbatim quote accepted ({[c['failed'] for c in cites]})")
check("last 24 months" in saved.read_text() and "forever" not in saved.read_text(), "final deliverable carries the verbatim quote")

sys.path.insert(0, str(HERE.parent.parent / "bench" / "evolve"))
import meta_harness as mh  # noqa: E402
sc = mh.score_runs([r])
check(sc["pooled_criterion_rate"] == 0 and sc["trials"] == 1, "meta_harness scores LAB output (criterion-level)")

print("ALL PASS" if ok else "SOME FAILED")
sys.exit(0 if ok else 1)
