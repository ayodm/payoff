#!/usr/bin/env python3
"""Does a skill change the answer, and does its description trigger?

  evals.py [REPO_DIR] [--models haiku sonnet] [--trials 1] [--out results/x.jsonl]
  evals.py --selfcheck

Arms: none (bare model) and skill (SKILL.md given, may Read its folder).
Each call runs `claude -p --safe-mode`, so your hooks, memory and plugins do not leak in.
Calls a hosted model and spends tokens: do not use it on skills or tasks holding data you may not send there.
REPO_DIR holds skills/<name>/SKILL.md and skills/<name>/golden/*.json with
{"prompt", "must_include", optional "expect" and "must_not_include"}.
Prints a JSON summary; exit 1 if any call errored.
"""
import argparse, collections, concurrent.futures as cf, json, pathlib, re, subprocess, sys, tempfile

NEGATIVE = [  # no skill under test should fire on these
    "Fix a typo in the README heading.",
    "Convert this CSV of product prices to JSON.",
    "Why does my iOS app crash when the list is empty?",
    "What time zone should a cron job use?",
    "Rename a local variable for clarity.",
    "Summarise yesterday's meeting notes.",
]
BASE = "You are a software engineering agent. Answer briefly."


def grade(task, answer):
    a = answer.lower()
    missing = [s for s in task["must_include"] if s.lower() not in a]
    banned = [s for s in task.get("must_not_include", []) if s.lower() in a]
    want = task.get("expect")  # closed answer: the first word must be this
    first = re.match(r"\W*(\w+)", a)
    if want and (not first or first.group(1) != want.lower()):
        missing.append(f"first word {want!r}")
    return not missing and not banned, missing, banned


def ask(model, system, prompt, cwd, tools=""):
    r = subprocess.run(
        ["claude", "-p", "--safe-mode", "--strict-mcp-config", "--no-session-persistence",
         "--model", model, "--system-prompt", system, "--tools", tools, "--output-format", "json"],
        input=prompt, cwd=cwd, capture_output=True, text=True, timeout=300)
    try:
        d = json.loads(r.stdout)
        if isinstance(d, list):  # verbose setting returns every event
            d = next(e for e in reversed(d) if e.get("type") == "result")
    except (ValueError, StopIteration):
        return {"error": (r.stderr or r.stdout)[:500]}
    if d.get("is_error"):
        return {"error": str(d.get("result"))[:500]}
    u = d.get("usage", {})
    return {"answer": d.get("result", ""), "turns": d.get("num_turns"), "ms": d.get("duration_ms"),
            "usd": d.get("total_cost_usd"),
            "in_tok": sum(u.get(k, 0) for k in ("input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens")),
            "out_tok": u.get("output_tokens", 0)}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("kit", nargs="?")
    ap.add_argument("--models", nargs="+", default=["haiku", "sonnet"])
    ap.add_argument("--trials", type=int, default=1)
    ap.add_argument("--out", default="results/run.jsonl")
    ap.add_argument("--selfcheck", action="store_true")
    ap.add_argument("--route-only", action="store_true", help="run the trigger tests only")
    a = ap.parse_args()
    if a.selfcheck:
        t = {"must_include": ["reconcile"], "must_not_include": ["retry automatically"]}
        assert grade(t, "Reconcile first.")[0]
        assert not grade(t, "Just retry.")[0]
        closed = {"expect": "no", "must_include": ["reconcile"]}
        assert grade(closed, "**No.** Do not retry automatically; reconcile.")[0]  # regression: negation
        assert not grade(closed, "Yes, then reconcile.")[0]
        assert not grade(closed, "")[0]
        print("selfcheck ok")
        return
    kit = pathlib.Path(a.kit or ".").resolve()
    skills = sorted(p.parent for p in kit.glob("skills/*/SKILL.md"))
    def line(s):
        m = re.search(r"^description:\s*(.*)$", (s / "SKILL.md").read_text(), re.M)
        desc = m.group(1).strip() if m else ""
        if desc.startswith('"'):
            desc = json.loads(desc)
        return f"- {s.name}: {desc}"
    index = "\n".join(map(line, skills))
    if not any(s.glob("golden/*.json") for s in skills):
        sys.exit(f"no skills/*/golden/*.json under {kit}")
    route_sys = ("Pick the one skill whose description matches the task, or none. "
                 "Reply with the skill name only.\n" + index)
    empty = tempfile.mkdtemp()
    jobs = []
    for m in a.models:
        for trial in range(a.trials):
            prompts = [(p, "none") for p in NEGATIVE]
            for s in skills:
                for g in sorted((s / "golden").glob("*.json")):
                    t = json.loads(g.read_text())
                    base = {"model": m, "trial": trial, "skill": s.name, "task": g.stem, "spec": t}
                    prompts.append((t["prompt"], s.name))
                    if a.route_only:
                        continue
                    jobs.append(({**base, "kind": "answer", "arm": "none"}, BASE, t["prompt"], empty, ""))
                    withskill = f"{BASE}\nFollow this skill. Read a file it names only if you need it.\n\n{(s / 'SKILL.md').read_text()}"
                    jobs.append(({**base, "kind": "answer", "arm": "skill"}, withskill, t["prompt"], str(s), "Read"))
            for p, want in prompts:
                jobs.append(({"model": m, "trial": trial, "kind": "route", "want": want, "prompt": p}, route_sys,
                             f"Do not do this task. Name its skill, or none.\n<task>\n{p}\n</task>", empty, ""))

    def run(job):
        meta, system, prompt, cwd, tools = job
        return {**meta, **ask(meta["model"], system, prompt, cwd, tools)}

    out = pathlib.Path(a.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    rows = []
    with cf.ThreadPoolExecutor(4) as ex, out.open("w") as f:
        for row in ex.map(run, jobs):
            if "answer" in row:
                if row["kind"] == "answer":
                    row["passed"], row["missing"], row["banned"] = grade(row["spec"], row["answer"])
                else:
                    row["passed"] = row["answer"].strip().strip("`*.").lower() == row["want"]
            rows.append(row)
            f.write(json.dumps(row) + "\n")
            f.flush()
    agg = collections.defaultdict(list)
    for r in rows:
        agg[(r["model"], r["kind"], r.get("arm", "-"))].append(r)
    summary = []
    for (model, kind, arm), rs in sorted(agg.items()):
        ok = [r for r in rs if "answer" in r]
        n = len(ok) or 1
        summary.append({"model": model, "kind": kind, "arm": arm, "passed": sum(r["passed"] for r in ok),
                        "scored": len(ok), "errors": len(rs) - len(ok),
                        "avg_in_tok": round(sum(r["in_tok"] for r in ok) / n),
                        "avg_s": round(sum(r["ms"] for r in ok) / n / 1000, 1),
                        "usd": round(sum(r["usd"] or 0 for r in ok), 3)})
    print(json.dumps(summary, indent=1))
    sys.exit(1 if any(x["errors"] for x in summary) else 0)


if __name__ == "__main__":
    main()
