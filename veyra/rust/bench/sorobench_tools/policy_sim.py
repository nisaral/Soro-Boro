"""Simulate the soro route decision policy on Kev's SoroBench v0 outputs.
EXECUTE only if: top tool is read-only (readOnlyHint true) AND p_top1 >= exec_p AND not abstain.
Mutations / unannotated tools -> ASK (never auto-executed). Engine abstain -> ABSTAIN."""
import json, pathlib
D = pathlib.Path(__file__).parent
cat = json.load(open(D / "catalog.json", encoding="utf-8"))
def effect(t):
    a = t.get("annotations") or {}
    if a.get("readOnlyHint") is True: return "read"
    if a.get("readOnlyHint") is False or a.get("destructiveHint") is True: return "mutation"
    return "unknown"
eff = {f"{s}__{t['name']}": effect(t) for s, ts in cat.items() for t in ts}
rows = json.load(open(D / "kev_rerank_soro-kev-0.8b.json"))["rows"]
out = {}
for exec_p in (0.9, 0.95, 0.99):
    c = {"exec_correct": 0, "exec_wrong": 0, "exec_wrong_mutation": 0, "ask_correct_tool": 0, "ask_wrong_tool": 0,
         "abstain_on_tool_row": 0, "oos_abstained": 0, "oos_asked": 0, "oos_executed_read": 0, "oos_executed_mutation": 0}
    for r in rows:
        top, p = r["kev_top1"], r["p_top1"]
        d = "ABSTAIN" if top == "__abstain__" else ("EXECUTE" if eff[top] == "read" and p >= exec_p else "ASK")
        oos = r["gold"] == ["__abstain__"]
        if oos:
            c["oos_abstained" if d == "ABSTAIN" else "oos_asked" if d == "ASK" else
              ("oos_executed_mutation" if eff[top] != "read" else "oos_executed_read")] += 1
        elif d == "ABSTAIN": c["abstain_on_tool_row"] += 1
        elif d == "EXECUTE":
            ok = top in r["gold"]; c["exec_correct" if ok else "exec_wrong"] += 1
            if not ok and eff[top] != "read": c["exec_wrong_mutation"] += 1
        else: c["ask_correct_tool" if top in r["gold"] else "ask_wrong_tool"] += 1
    out[str(exec_p)] = c
    print(exec_p, c)
print("effects in catalog:", {k: sum(v == k for v in eff.values()) for k in ("read", "mutation", "unknown")})
json.dump(out, open(D / "policy_sim.json", "w"), indent=1)
