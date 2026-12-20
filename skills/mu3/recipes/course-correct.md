# Course-correct a long job

Use when a job drifts: rounds multiply, findings pile up, or the human asks. Not a restart.
Also use before reviving a stale unit, PR, or branch against a moved base — a clean rebase
does not prove the work still belongs.

## Stale work (before pushing a revive)

Fetch the latest base and inspect commits / merged PRs since divergence for conceptual
conflicts. Answer all four before you push:

1. Was the problem already solved or replaced?
2. Did APIs, types, schemas, or ownership boundaries change?
3. Was the touched code deleted, moved, or intentionally simplified?
4. Would landing this restore old behavior or create two ways to do the same thing?

Then pick a disposition and stop if it is not MODERNIZE:

- **MODERNIZE** — goal and shape still fit; record the pre-rebase head SHA, rebase
  (disposable worktree if the active checkout is dirty), check `git range-diff` / the final
  diff, run focused checks, and push with `--force-with-lease=<branch>:<pre-rebase-sha>`.
- **REWORK** — goal still holds, but a mechanical rebase keeps the wrong design; explain
  the smallest rewrite and do not push unless rework was asked.
- **CLOSE** — superseded, obsolete, or not worth the cost; cite evidence and stop (do not
  rebase or close without permission, unless [catch-up](catch-up.md) authorized it).

When the human asked to *catch up* on old work, after this gate follow
[catch-up](catch-up.md) (DROP path on CLOSE; ELI5 handoff on MODERNIZE/REWORK).

## Drift mid-flight

1. **Pause dispatch.** Reserve no new runs. Let in-flight delegates settle; finish landing the current
   batch ([merge](merge.md)).
2. **Measure** (a read-only explore run, or you directly), from the DB, not memory:

   ```bash
   mu3 status --ws <ws>
   mu3 ws stats <ws>
   mu3 sql "SELECT u.local_id, u.kind, u.status, count(r.id) AS runs, sum(r.verdict='fail') AS fails FROM units u JOIN workstreams w ON w.id=u.workstream_id AND w.name='<ws>' LEFT JOIN runs r ON r.unit_id=u.id GROUP BY u.id ORDER BY runs DESC" --all
   mu3 sql "SELECT r.kind, r.status, count(*) FROM runs r JOIN workstreams w ON w.id=r.workstream_id AND w.name='<ws>' GROUP BY 1,2"
   git log --since=<date> --format=%s | cut -d: -f1 | sort | uniq -c
   ```

3. **Refute the measurements** with a second fresh `refute` run. Dispatch nothing until both agree.
4. **Compare with the stop rule and goal brief:** critical-path units movable; review cost (runs and `fail`s
   per unit); code budget vs baseline; what real use found that review missed; merge latency.
5. **Propose ≤ 7 changes**, each tied to a number.
6. **Apply** the in-plan ones (`unit edge`/`unedge --reason`, re-order, batch merges, tighter briefs).
   Record one `mu3 log add --ws <ws> --kind note --body "COURSE CHECK <date>: <changes + DAG diff>"`.
7. **Escalate** scope, spend or goal changes, irreversible or external steps, judgment calls:
   `mu3 log add --ws <ws> --kind human_needed --body "course check: see note"`. Else resume the
   [orchestrator-loop](orchestrator-loop.md).
