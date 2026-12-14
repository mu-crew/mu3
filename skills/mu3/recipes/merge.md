# Merge

Use when finished, reviewed units are ready to land on the workstream's `target_ref`.

`mu3` never merges; it **verifies**. You (or a merge unit's delegate) do the git work in the
repo, then `mu3` proves it landed with read-only git.

## Inline

Cherry-pick / merge new commits as units settle `done`. Gate one pinned batch
([test-health](test-health.md)), push the verified tree, then prove it:

```bash
mu3 land check --ws <ws> <unit>                  # data.check.rung: landed | attested | patch | unverified
mu3 land check --ws <ws> <unit> --record --close # one-shot: verify solid + record + Close Guard done
# squash, rebase or cherry-pick: attest the landed commit, then close
mu3 land record --ws <ws> <unit> --landed-sha <sha-on-target> --landed-base-sha <its-parent-before-merge>
mu3 unit state --ws <ws> <unit> done
```

- **Local-first landing before push approval:** `ws init` defaults `target_ref` to
  `refs/remotes/origin/<base>` when `origin` exists, which blocks `land check` until you push.
  When pushing requires human approval, pass `--target-ref refs/heads/main` at `ws init` so you
  can verify and close units locally, then push after human confirmation.

- **Rungs.** `landed` (source commit is an ancestor of `target_ref`) and `attested`
  (patch-id of `base..source` equals `landed_base..landed`) are **solid** and satisfy the Close
  Guard. `patch` (git cherry hint) and `unverified` are dashed: not proof. For a squash or
  cherry-pick, `land check` reports `unverified` until you attest it with
  `land record --landed-sha <sha> --landed-base-sha <parent>`.
- **Prefer `--no-ff` merge or fast-forward** over cherry-pick when parallel units touch
  neighbouring lines of the same file (cherry-pick context shifts can break patch-id attestation).
- `REMOTE_UNCOLLECTED`: run `mu3 run fetch <run>` (collects into `refs/mu3/<run_id>`) first.
- `SHALLOW_REPO` / `PARTIAL_REPO`: deepen or fetch fully; mu3 refuses to guess.
- Accept evidence, not summaries: rerun the check on the tip.
- Chain units that edit the same files (`unit edge`) so picks never conflict.

## Merge unit

Past ~4 delegates, or when gate logs crowd your context, hand each batch to a `merge` unit:

```bash
mu3 unit add --ws <ws> m1 "merge: a b c" --kind merge
mu3 unit edge --ws <ws> a m1; mu3 unit edge --ws <ws> b m1; mu3 unit edge --ws <ws> c m1
```

Delegate it (`isolation: "worktree"`) with this brief: cherry-pick `<sha>…` onto `<base>` in
order; resolve only append-only conflicts (test tails, counts, import unions), otherwise stop
and report the files; run the slow gate once on the tip and report the `GATE:` record with
the tip sha; never push. Settle it `done`; its `head_sha` is what you land.

- Check the GATE record names the tip, then push that sha fast-forward only. You alone push `<base>`.
- Red CI is a [finding](findings.md) with review, never a fix inside the merge unit.
- Don't steer running delegates to rebase; give each its next brief on the new base.
