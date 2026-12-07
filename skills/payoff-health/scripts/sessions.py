#!/usr/bin/env python3
"""Rework and context numbers from Claude Code transcripts. Read-only, prints counts only.

  sessions.py [--days 30] [--check REGEX]
  sessions.py --selfcheck

--check says which shell commands count as running your checks.

ponytail: "correction" is a regex on how a prompt starts, a proxy to trend, not a truth.
"""
import argparse, collections, json, pathlib, re, statistics, tempfile, time

CORRECTION = re.compile(r"^\s*(no\b|nope|wrong|not what|that'?s not|still\b|again\b|you (didn|missed|forgot|broke)|revert|undo|why did you)", re.I)
SKIP = ("claude-mem", "scratchpad")
CHECK = r"\b(cargo test|mix test|pytest|npm test|swift test|go test)\b"


def session(path, check=CHECK):
    c = collections.Counter()
    ctx, reads, edits, skills, seen = [], collections.Counter(), collections.Counter(), collections.Counter(), set()
    for line in path.open(errors="replace"):
        try:
            d = json.loads(line)
        except ValueError:
            continue
        if d.get("isSidechain"):
            continue
        msg = d.get("message") or {}
        content = msg.get("content")
        if d.get("isCompactSummary"):
            c["compactions"] += 1
        elif d.get("type") == "assistant":
            u = msg.get("usage") or {}
            n = sum(u.get(k, 0) for k in ("input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"))
            if n:
                ctx.append(n)
            for b in content if isinstance(content, list) else []:
                if b.get("type") != "tool_use" or b.get("id") in seen:
                    continue
                seen.add(b.get("id"))
                i, name = b.get("input") or {}, b.get("name")
                c["tools"] += 1
                if name == "Read":
                    reads[(i.get("file_path"), i.get("offset"), i.get("limit"))] += 1
                elif name in ("Edit", "Write"):
                    edits[i.get("file_path")] += 1
                elif name == "Skill":
                    skills[i.get("skill")] += 1
                elif name == "Bash" and re.search(check, i.get("command", "")):
                    c["check_runs"] += 1
        elif d.get("type") == "user" and not d.get("isMeta"):
            if isinstance(content, list):
                c["tool_errors"] += sum(1 for b in content if b.get("type") == "tool_result" and b.get("is_error"))
                content = " ".join(b.get("text", "") for b in content if b.get("type") == "text")
            if not content or content.startswith("<"):
                continue
            if content.startswith("[Request interrupted"):
                c["interrupts"] += 1
            else:
                c["prompts"] += 1
                c["corrections"] += bool(CORRECTION.match(content))
    if not ctx or not c["prompts"]:
        return None
    c["first_ctx"], c["peak_ctx"] = ctx[0], max(ctx)
    c["rereads"] = sum(v - 1 for v in reads.values())
    c["reads"] = sum(reads.values())
    c["edited_files"] = len(edits)
    c["churned_files"] = sum(1 for v in edits.values() if v >= 5)
    return c, skills


def selfcheck():
    use = {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "cargo test"}}
    rows = [{"type": "user", "message": {"content": "no, that is wrong"}},
            {"type": "assistant", "message": {"usage": {"input_tokens": 7}, "content": [use]}},
            {"type": "assistant", "message": {"usage": {"input_tokens": 7}, "content": [use]}}]
    with tempfile.TemporaryDirectory() as d:
        p = pathlib.Path(d) / "s.jsonl"
        p.write_text("\n".join(map(json.dumps, rows)))
        c, _ = session(p)
    assert (c["tools"], c["check_runs"], c["corrections"], c["peak_ctx"]) == (1, 1, 1, 7), c
    print("selfcheck ok")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--days", type=int, default=30)
    ap.add_argument("--check", default=CHECK)
    ap.add_argument("--selfcheck", action="store_true")
    a = ap.parse_args()
    if a.selfcheck:
        return selfcheck()
    cutoff = time.time() - a.days * 86400
    rows, skills = [], collections.Counter()
    for p in (pathlib.Path.home() / ".claude" / "projects").glob("*/*.jsonl"):
        if p.stat().st_mtime < cutoff or any(s in p.parent.name for s in SKIP):
            continue
        r = session(p, a.check)
        if r:
            rows.append(r[0])
            skills.update(r[1])
    t = sum(rows, collections.Counter())
    if not rows:
        print(json.dumps({"days": a.days, "sessions": 0}))
        return
    pct = lambda x, y: f"{100 * x / y:.1f}%" if y else "-"
    med = lambda k: int(statistics.median(r[k] for r in rows))
    print(json.dumps({
        "days": a.days, "sessions": len(rows), "prompts": t["prompts"],
        "first_turn_context_median": med("first_ctx"), "peak_context_median": med("peak_ctx"),
        "sessions_over_150k": sum(r["peak_ctx"] > 150_000 for r in rows),
        "compactions": t["compactions"],
        "tool_calls": t["tools"], "tool_error_rate": pct(t["tool_errors"], t["tools"]),
        "reread_rate": pct(t["rereads"], t["reads"]),
        "files_edited": t["edited_files"], "files_edited_5plus": pct(t["churned_files"], t["edited_files"]),
        "correction_rate": pct(t["corrections"], t["prompts"]), "interrupts": t["interrupts"],
        "sessions_with_edits": sum(r["edited_files"] > 0 for r in rows),
        "sessions_with_check_run": sum(r["check_runs"] > 0 for r in rows),
        "skill_calls": dict(skills.most_common()),
    }, indent=1))


if __name__ == "__main__":
    main()
