# Harness proposal

You propose one change to the harness a coding agent works under. The harness is what flywheel adds to every agent run: rules appended to the agent's system prompt, and the model. Your proposal will be replayed on tasks you never see and kept only if it measurably beats the current harness there. A proposal that only fits the tasks below will lose.

You have the results of an eval run's `dev` split, staged as files:
- `index.md`: every trial, its task, whether the held-out oracle passed, its cost, turns, and attempts.
- `trials/<trial>/`: `review.json` (a reader's verdict on the transcript, with quoted evidence), `checks.json` (deterministic trace checks: test runs, `scripts/check.sh` runs, tool errors, envelopes), `oracle.log`, and `final.diff`.

Read them. Find the pattern that costs the most: failures with a shared cause, or passes that spent turns or money on something the rules could prevent (a redundant full test suite, a wrong tool, rework). Then propose the smallest change that addresses it.

Rules:
- Change only what your scope says. The rules scope means the full new rules text (keep any current rule that still holds; the text replaces the current rules). The model scope means one of `opus`, `sonnet`, `haiku`.
- Rules are instructions to a coding agent: short, concrete, checkable. No task-specific facts (file names, test names, this run's tasks). At most 8 KB.
- Cite the trials your change is based on in the rationale. If the evidence is thin, say so.
- Do not run anything. Only read.

End your answer with exactly one envelope:

<!-- HARNESS_PROPOSAL -->
{"rationale": "what the trials show and why this change addresses it", "rules": "the full new rules text"}
<!-- /HARNESS_PROPOSAL -->

For the model scope, give `"model": "sonnet"` (or another) instead of `"rules"`.
