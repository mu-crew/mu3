# Findings

Use when a review, audit or check reports problems.

**Mode.** Quick one-off review with no workstream: checkers answer with `FINDING:` lines and
you act directly. Inside a mu3 workstream (including standalone `/mu3-review` panels): record
every surviving problem as a `finding` unit below.

## Record

One `finding` unit per problem, blocking the goal. Findings carry no code (`deliverable none`).

```bash
mu3 unit add --ws <ws> f1 "high: PUT /user skips auth" --kind finding
mu3 unit edge --ws <ws> f1 goal
mu3 log add --ws <ws> --unit f1 --kind note \
  --body "src/api/user.ts:88 PUT skips the auth check. EVIDENCE: curl -X PUT returned 200"
```

Grade strictly in the title: `critical` needs a concrete path to data loss, breach or outage;
`high` a plausible bug; style is `low`. When unsure, lower.

## Triage

1. **Refute each** with a refute run (`kind refute`, bound to the finding unit), a fresh context:

   ```bash
   mu3 run reserve --ws <ws> --unit f1 --kind refute --harness <h> --model <m>
   # delegate_task, clientRequestId = run.id, role: "review", isolation: "shared"; brief ends in verdict + evidence
   mu3 run settle <run> --status done --verdict confirmed|refuted|unverified --evidence "<file:line or command + result>"
   ```

   Default: **one** `--kind refute` run per finding (for `high`/`critical`, use
   [another family](models.md)). Escalate to three refuters (accept at 2 `confirmed`) only for
   contested or subtle `high`/`critical` findings where a single repro is not decisive.
2. **Decide**; the state is the decision and `--reason` names the deciding evidence:
   - real, fix it: add a blocking work unit (`unit add … --kind work`, `unit edge --ws <ws> fix1 f1`)
     or `mu3 unit deliverable --ws <ws> f1 code` and work it to `done`; then `unit state f1 done`
   - real, review-only (no fix in scope): `mu3 unit state --ws <ws> f1 wontfix --reason "confirmed; review-only, no fix in scope"`
   - false: `mu3 unit state --ws <ws> f1 rejected --reason "<the guard that disproves it>"`
   - true, not worth it: `unit state … wontfix --reason "<cost vs impact>"`
   - defer: `mu3 unit unedge --ws <ws> f1 goal --reason "<why>"` (a merely `parked` blocker still blocks)
   - unchecked: stays open with a note `UNVERIFIED: <why>`, reported to the human; never `refuted`.
3. **Group** accepted findings sharing files into one fix unit; block each finding on it, close
   the rest `rejected --reason "duplicate of <id>"`.

`mu3 unit state goal done` waits for every finding to be `done|rejected|wontfix`.
