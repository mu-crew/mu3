# Remote workers

`mu3` has no transport. Placements are bookkeeping; **T3 Code** runs every agent loop (local
`delegate_task` or a T3 Linked Environment) and an optional registered plugin moves workspace bytes.
The DB always lives locally. Pick per unit (`unit add --placement …`) or per run
(`run reserve --placement …`); placements mix freely in one workstream.

| Placement | Who runs the loop / the code | Execution path |
|---|---|---|
| `local` | local / local | `delegate_task` (`isolation: "worktree"`) |
| `remote_loop` (**preferred for remote**) | remote / remote (T3 Linked Env) | `delegate_task` with `target: { environmentId, ... }` (`isolation: "worktree"`) — works natively with *any* provider, no custom remote provider needed |
| `remote_workspace` (plain SSH host) | local harness / remote host via `mule` | `delegate_task` (`isolation: "shared"`) + `mu3-plugin-mule` (`workspace`+`link` seams) for SSH hosts not running T3 Code |

All paths: **reserve first, `clientRequestId = run.id`**.

## Linked Environment (`remote_loop`, T3-native)

```bash
mu3 run reserve --ws <ws> --unit <id> --placement remote_loop --env-id <environmentId> --harness <h> --model <m>
# delegate_task { clientRequestId: run.id, target: { environmentId, ... }, isolation: "worktree", task: <brief> }
mu3 run bind <run.id> --external-thread-id <thread> --session-ref <thread>
```

The brief must tell the child to **commit and report its branch and head sha**. After settle,
collect the commit into the local repo: `mu3 run fetch <run>` needs a registered plugin with a
`link` seam (the run's host or workspace names it); without one `land check` reports `STATUS_UNOBSERVABLE` / `REMOTE_UNCOLLECTED`:
register one, or have the child push a branch you fetch with plain git and then attest.

## `remote_workspace` via `mule` (plain SSH hosts)

When the remote host does **not** run T3 Code (no Linked Environment), the agent loop stays
local (`delegate_task` with `isolation: "shared"` — isolation lives in the remote git worktree)
and `mu3-plugin-mule` manages the remote checkout and commit collection:

```bash
mu3 plugin add mule -- /abs/path/to/mu3-plugin-mule
mu3 host add build --plugin mule --host-ref build --repo /remote/path/to/repo
# or for an ephemeral plugin-provisioned host:
# mu3 host acquire build --plugin <plugin> [--repo <repo>] [--params-json <json>] --request-id <id>
mu3 host check build
mu3 workspace prepare --ws <ws> --plugin mule --host build --repo /remote/path/to/repo --base-sha <sha> [--branch B] --request-id <id>
mu3 run reserve --ws <ws> --unit <id> --placement remote_workspace --host build --workspace-id <ws-id> --harness claude
```

`mu3 workspace status <id>` (plugin `workspace.status`) is how mu3 observes `head_sha` for these runs.
`mu3 workspace remove <id>` deletes the remote worktree directory (leaving its remote branch ref intact unless pruned).
Plugin changed on disk → `PLUGIN_DIGEST_CHANGED`; review the binary, then `mu3 plugin add <name> --update -- …`.

## Collecting remote heads (`mu3 run fetch`)

For any remote run whose host/workspace is plugin-backed, `mu3 run fetch <run>` collects the head
via `link.fetch` (lands only in `refs/mu3/<run_id>`, verified against `runs.head_sha`).

## Rules

- A host SSH master needing a hardware-key tap is **exit 3**: `human_needed` and stop; never retry.
- `host drain` before `host release`; `host release` mutates remote state, so pass `--request-id`.
- Heavy gates on remote hosts still queue through `muzzle` there ([test-health](test-health.md)).
- `session_ref` (T3 thread id or `.jsonl` path) is what `museum` indexes; always set it.
- **Provider locality:** when orchestrating in a remote-worktree/`mule` thread, keep cross-family
  delegates on the same remote provider instance (e.g. `pi_pi_linuxpc`) so they share the remote
  repo and auth ([models](models.md)).
- Failed/`unknown` plugin effect: [recovery](recovery.md), never a blind re-run.
