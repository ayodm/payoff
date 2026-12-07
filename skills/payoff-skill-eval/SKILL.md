---
name: payoff-skill-eval
description: "Use when asked to test whether an agent skill works: does it change the answer compared with no skill, and does its description trigger on the right tasks and stay quiet on others. Runs golden tasks and spends tokens."
---

# payoff-skill-eval

Run `python3 scripts/evals.py <repo dir>` (this folder's script). It needs the `claude` CLI, calls a hosted model and spends tokens, so say so first and do not run it on skills holding data that may not be sent there.

Golden task, `skills/<name>/golden/NN-name.json`:

```json
{"prompt": "...", "must_include": ["..."], "expect": "no"}
```

## Read it

- `arm: none` against `arm: skill`: a task that passes without the skill measures nothing. Replace it.
- `kind: route`: whether the right description is picked. Misses mean the description needs a narrower or clearer trigger.
- Read every failure before blaming the skill. A banned phrase also matches its own negation; use `expect` for yes or no.
- One trial and a few tasks: a one-task difference is noise.
- It shows the skill's rules were used, not that the resulting software is better.
