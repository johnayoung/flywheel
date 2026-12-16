---
name: fw-parallel-retrofit
description: 'Retrofit this repo to a "parallel agentic work in a <language> codebase" guide in one pass: audit its checklist, apply its retrofit order, report done / skipped / needs-operator. Pass the guide link.'
argument-hint: <guide-url>
---
<!-- managed-by: flywheel init -->

Implement the guide below in this repository, in one pass. It is one of the "ultimate guide to parallel agentic work in a <language> codebase" series; if its language does not match this repo's primary language, stop and say so.

Guide:
$ARGUMENTS

If no guide link was given above, stop and ask for it.

Read the whole guide first, then audit the repo against its checklist. Work through the guide's retrofit order (on a new or near-empty repo, do everything). Skip what is already in place.

Constraints:
- Assume no work outside this effort is in flight, so repo-wide changes are safe, unless `git worktree list` or open branches show otherwise; if they do, ask me before making repo-wide changes. Split and delegate the work however you normally would.
- Do not change runtime behaviour. The existing test suite must pass before and after each step; if it fails before you start, record the failures and do not count them against this work.
- Where the guide gives a choice of tool, keep what the repo already uses.
- Anything that cannot be done from inside the repo (branch protection, merge queue, CODEOWNERS reviewers, CI secrets), do not attempt. List it for me instead.
- If a step needs a judgement call that would be expensive to reverse (package restructuring, splitting a hot file with many dependents), make the smallest safe version and flag the rest.

Finish with a report: checklist items done, items skipped and why, items needing me, and the exact command that verifies the result.
