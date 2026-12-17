---
name: fw-correct
description: Turn corrections the operator keeps repeating into checks that fail on the real past mistake, at the highest level that works
argument-hint: '[rule or topic to focus on, or empty for all]'
---
<!-- managed-by: flywheel init -->

Prose rules do not hold; checks do. Every correction the operator has had to repeat becomes a check proven on the real past mistake, or is kept as prose on purpose.

## Find the classes

Mine, read-only:
- Operator-typed prompts: `fw hub tail --kind turn.started --json --after 0 --limit 1000`, paging with the returned `cursor` while `more` is true; keep events whose `body` has no `from` and no `relayed` (older events lack both: also drop titles opening `From <session> in`, `(a background task finished)`, or a pasted hub notice). Titles stop at 200 chars: confirm each hit in full with `fw hub search "<phrase>" --source transcript`.
- Written rules broken anyway (AGENTS.md/CLAUDE.md, memories, rulings, lead instructions): page `fw hub tail --kind tool.started --json` the same way; each `body` holds the tool `name` and a `summary` (the command or file path). Match the violation there; older events have no session `name`, so scope to the repo by the paths in its summaries.
- `fw hub decisions --json`, `fw hub tail --kind ruling --json --after 0 --limit 1000`, `fw hub rulings --unenforced`.
- The `feedback_*.md` memories, and `git log --oneline -i -E --grep '^(revert|fix)'`.

Cluster by the rule broken, not the wording. A class needs two dated occurrences from different sessions, each with a pointer a skeptic can re-run (a `fw hub search` query, a transcript path:line, a commit). One occurrence is a note, not a class.

## Fix at the highest level that works

Architecture or types that make the mistake impossible > a lint or hook whose error names the fix > a test > prose. Pick the highest that works and say in one line why the level above does not. A judgment call stays prose: record it as `judgment` and stop.

## Fix and prove

In a worktree (`git worktree add -b correct-<class> ../<repo>.worktrees/correct-<class>`), one commit per class. Add the real past violation as a fixture and show the check failing on it; add a legitimate look-alike that must pass. Run the repo's gate before landing.

## Keep the table

After the check lands: link the ruling (`record_ruling` with `link`, `enforced_by`, `pointer`), add a row to the rule table in AGENTS.md or CLAUDE.md, whichever holds the rules (rule | enforced by), delete the memory the check replaces. A rule already in the table that was broken again is a repeat: fix its check in the same run.

Reply with one line per class (rule, pointers, level, what was retired); write the full report to `__FW_AUDITS_DIR__/correct-<date>.md`.
