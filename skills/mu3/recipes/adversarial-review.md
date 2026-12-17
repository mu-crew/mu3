# Adversarial review

Use when a unit's commits must be checked by someone other than their author before they count.

1. **Criteria first**, as a `brief` event on the unit: requirements, risky behaviour
   needing coverage, files that must not change.
2. **Pin the subject.** The reviewed commit is the work run's `head_sha`
   (`mu3 run list --ws <ws> --unit <id> --kind work`). Review verdicts bind to it.
3. **Reserve a review run, another model family** ([models](models.md)):

   ```bash
   mu3 run reserve --ws <ws> --unit <id> --kind review --subject-sha <head_sha> \
     --harness <h> --model <other-family-model>
   ```

   Delegate with `clientRequestId = run.id`, `role: "review"`, `isolation: "shared"`, a read-only
   [brief](brief.md): diff range `base_sha..head_sha`, criteria, no author reasoning.
4. **Reviewer brief:** reproduce claimed failures; report unmet requirements, untested or
   broken behaviour, scope creep, unsupported evidence — each with `file:line` and a command;
   `UNVERIFIED` for what it could not check. Flag unneeded code, guards, or low-value tests
   (say whether to delete, trim, or fold). Only ask for a permanent test if you name the
   realistic regression and why existing checks miss it. Findings, not style.
5. **Triage findings yourself** before settling. A bare "add a test", a rare edge case, or an
   untouched path is a **nit** no matter how the reviewer labeled it. Decline nits in one
   line; if only nits survive, settle `--verdict pass` (note declined nits in `--summary`).
   If review fixes start growing the diff meaningfully, **stop the loop** and log
   `mu3 log add --ws <ws> --kind human_needed --body "review fixes growing diff"`.
6. **Settle with a typed verdict** after reading its report:
   - ACCEPT: `mu3 run settle <rev> --status done --verdict pass --evidence "<command it ran>: <result>"`
   - REJECT: `--status done --verdict fail --summary "<n> findings: <ids>"`; each surviving
     real issue becomes a unit ([findings](findings.md)).
7. **Act.** `pass`: land. `fail`:
   - **Non-trivial fix:** reserve a follow-up `work` run on the same unit (`run bind` inherits
     the existing worktree automatically), then reserve a fresh review run against the new `head_sha`
     (a later `pass` supersedes the `fail`).
   - **Small fix applied directly by the orchestrator:** commit/amend in the unit's worktree and
     run `mu3 run reobserve <work_run_id>` to advance `head_sha` cleanly (preserving `base_sha`
     and logging an audit event), then reserve a fresh review run against the new `head_sha`.
   - **Early stop:** if follow-up edits only touch docs, comments, formatting, or deleting
     redundant tests, skip another review round and settle `pass` after re-running checks.
8. **Two `fail` verdicts on one unit end the loop**: split it ([split](split.md)), change the
   criteria, or `human_needed`.

- **Parallel review waves (`--wave review`):** fix known issues and run checks before
  dispatching the wave. Verify findings against the code as each reviewer settles, but do not
  edit files until every reviewer in the wave finishes so `subject_sha` stays pinned.
- A review that ran no command is no verdict: settle `--status failed` and re-run it.
- Only `UNVERIFIED` items is a report to the human, not a `fail`.
- An un-superseded `fail`/`refuted` matching a unit's current `work` run `head_sha` blocks
  `unit state done` (so a `deliverable: none` review-only goal is not deadlocked by its own
  `fail` review).
