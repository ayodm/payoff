---
name: payoff-health
description: "Use when asked whether AI coding sessions are getting better or worse at rework and context use: context size, compactions, repeat reads, files edited over and over, failed tool calls, or how often tests were run. Reads local transcripts and prints counts only. For which changes survived in git use payoff-report."
---

# payoff-health

Run `python3 scripts/sessions.py --days 30` from this folder. It reads `~/.claude/projects` and prints JSON counts. Nothing is sent anywhere.

## Read it

| Field | Lower is better when |
|---|---|
| `first_turn_context_median` | setup (tool servers, rules, skills) is bloated |
| `peak_context_median`, `sessions_over_150k`, `compactions` | sessions run too long or read too much |
| `reread_rate` | the same file ranges are read again |
| `files_edited_5plus`, `tool_error_rate` | work is being redone |

`correction_rate` only matches how a prompt starts; treat it as a trend. `sessions_with_check_run` should approach `sessions_with_edits`; pass `--check REGEX` to name your own test command.

Compare two equal windows. A change between them is a correlation, not proof that a skill or rule caused it.
