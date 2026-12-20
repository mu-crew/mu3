# Split: subtasks or a wave

Only **two** ways to split. Pick by one question: *must every part ship?*

| | **Subtasks** (DAG) | **Wave** (`--wave <label>`) |
|---|---|---|
| Shape | `units` with `unit edge` | `runs` sharing a label on one unit |
| Meaning | all required; they block their parent | arms are alternatives, advice or exploration |
| Settles as | each unit → `done`, landed | each arm → `run dispose kept|dropped|deferred` |
| Use for | decomposed work, sweeps, fix batches | tournaments, hypotheses, research angles, judge panels |

A check (refute, review, judge) is neither: it is a `review|refute` **run** bound to a unit or arm.

## Subtasks

```bash
mu3 unit add --ws <ws> s1 "<part 1>" --before goal   # kind work, deliverable code (inline edge)
mu3 unit add --ws <ws> s2 "<part 2>" --before goal --after s1   # --after only if s2 needs s1
# or wire edges separately with: mu3 unit edge --ws <ws> <blocker> <blocked>
```

Then dispatch per [orchestrator-loop](orchestrator-loop.md): one run per ready unit, up to the
ceiling; the rest wait. `unit edge` refuses cycles (exit 2); `unit unedge --reason` removes one.

## Wave

```bash
mu3 run reserve --ws <ws> --unit <id> --wave <label> --kind work    --harness <h> --model <m>   # code arms (tournament)
mu3 run reserve --ws <ws> --unit <id> --wave <label> --kind explore --harness <h> --model <m>   # advice/research arms
```

- Reserve every arm in **one turn**; delegate each with `clientRequestId = run.id`; cap to the ceiling.
- Code arms run in separate worktrees; at most one `kept` `work` run per unit, and keeping it
  sets `units.current_run_id`. `explore` arms are never promoted.
- Judging: `run reserve --kind review --wave <label>` per pair (omit `--subject-sha` on a
  multi-arm pair judge, or bind `--subject-sha` to the winning arm's head; swap order when
  close), settled with `--verdict pass|fail`. `run dispose <winner> kept` is the typed winner record.
- **Join** when all arms settled: `mu3 next --ws <ws>` lists `undisposed_arm` items; dispose each
  (`mu3 run dispose <run> kept|dropped|deferred --reason "<why>"`) — see [visuals](visuals.md#join).
  Close Guard refuses a `done` unit with an undisposed arm: **no implicit drops**.
- Kept/deferred code arms need a clean worktree at their `head_sha` (`--allow-dirty` overrides).
- Wild divergence between arms means an under-specified brief: reframe and re-run as a new wave.
- **Hypothesis debugging:** one `--kind explore` arm per independent hypothesis in `--wave hypotheses`, each reading separate evidence and ending in `PREDICTS:`; refute each survivor before fixing only the hypothesis that holds.
- **Deep research:** one `--kind explore` arm per angle in `--wave research`, each claim as `CLAIM:` with source and quote; refute each claim with a typed `--verdict`, keep only `confirmed` claims in the main report, and list `unverified` ones separately.

## Sweeps

Enumerate the sites by command (`grep -rl`, a lint list), then one subtask unit per site, a
shared brief on the goal's `brief` event, and a stop rule that re-runs the same command to zero.
Use the `cheap` model tier ([models](models.md)) for mechanical per-site edits and fan out up
to `CONCURRENCY`. If the sweep ends with a final cleanup or deletion unit (e.g. removing the
deprecated API definition after all call sites migrate), add a trailing unit blocked by every
site unit (`mu3 unit edge --ws <ws> <site> <cleanup>`) and land the site units before
dispatching it.
