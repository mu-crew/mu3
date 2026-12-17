# Slash prompts and recipes

`mu3 init` installs the embedded Agent Skill (`skills/mu3/` into `~/.agents/skills/mu3` and detected harness skill dirs) and all 14 slash prompts (`prompts/mu3-*.md`): native slash files for `pi`, `claude`, and `codex`; on **Grok** and **Muse**, each prompt is also a user-invoked skill (`~/.grok/skills/mu3-<name>/SKILL.md`, `~/.muse/skills/mu3-<name>/SKILL.md`) with `disable-model-invocation`, matching terminal `mu`'s Grok pattern. `mu3 doctor` verifies the shared skill and, for every harness whose config directory exists, those harness-specific copies and prompts.

## Slash prompts

| Prompt | What it does |
|---|---|
| `/mu3-ultracode` | Full DAG, parallel `delegate_task` worktrees, cross-family review gates, merge batch, 4-rung land |
| `/mu3-review` | Multi-model review or find-refute-synthesize audit panel with typed verdicts |
| `/mu3-debug` | Parallel root-cause hypotheses |
| `/mu3-research` | Cited, claim-checked research |
| `/mu3-tournament` | Competing arms in one `--wave`, judged, every arm disposed |
| `/mu3-sweep` | One unit per site across a codebase |
| `/mu3-until` | Loop until a verification check is clean |
| `/mu3-status` | Inline workstream board and interactive SVG DAG |
| `/mu3-next` | Cross-workstream attention triage |
| `/mu3-split` | Plan subtasks (DAG) or a wave, preview, then launch |
| `/mu3-join` | Side-by-side wave/finding triage with a **Copy reply** handoff |
| `/mu3-land` | 4-rung landing ladder and Close Guard checklist |
| `/mu3-catch-up` | Re-enter old work: DROP or CONTINUE, modernize if needed, ELI5 handoff |
| `/mu3-cleanup` | Post-workstream teardown (worktrees, `/tmp` scratch, caches, remote workspaces, refs, T3 state) |

## Skill & recipes

| File | Use |
|---|---|
| `skills/mu3/SKILL.md` | Keep-driving contract, Reserve → Delegate → Settle, `mu3 guide` pointer |
| `recipes/orchestrator-loop.md` | Dispatch, wake-on-settle, settle, land |
| `recipes/brief.md` | Writing self-contained `delegate_task` briefs |
| `recipes/models.md` | Picking provider, model, and effort per role |
| `recipes/adversarial-review.md` | Cross-family review gates and typed verdicts |
| `recipes/findings.md` | Triage reported findings as blocking units |
| `recipes/merge.md` | Merge batches, `land check`/`record`, Close Guard |
| `recipes/test-health.md` | Gate discipline and pinned-tip verification |
| `recipes/split.md` | Subtasks (DAG) vs waves (`--wave`) |
| `recipes/course-correct.md` | Reshaping an active workstream; stale-work MODERNIZE/REWORK/CLOSE |
| `recipes/catch-up.md` | Re-enter old work (DROP/CONTINUE + ELI5); not teardown |
| `recipes/remote-workers.md` | Remote workspaces (`mule`), Linked Environments, `run fetch` |
| `recipes/recovery.md` | `plugin reconcile` and `effect resolve` |
| `recipes/cleanup.md` | Post-close teardown (T3 tools, `ws archive`, remote workspaces, caches) |
| `recipes/visuals.md` | Inline T3 boards via `html_preview` + `html_render` |
