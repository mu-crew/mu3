---
description: "Post-workstream teardown: worktrees, scratch areas, /tmp files, remote workspaces, refs, and T3 state"
argument-hint: "[ws]"
---
Load the mu3 skill and read `recipes/cleanup.md` in full, then run teardown for:
${@:-the most recently closed or open workstream (`mu3 ws list`)}.

Execute safe cleanups (`mu3 wt prune`, `ws archive` if closed, session `/tmp`
scratch & repo caches) after previewing non-managed paths. Reconcile
squash-merged PRs automatically: if a worktree is clean (`git status --short`
empty) and its branch has a verified `MERGED` PR whose `head.sha` matches the
worktree `HEAD` (or whose commits are ancestors of `origin/main`), remove it
(`mu3 wt rm --force --reason "PR #<n> merged"`), delete the local branch
(`git branch -D`), and once all units are terminal or verified-merged, close
and archive the workstream (`mu3 ws close --force` + `mu3 ws archive`). Pause
and ask only before force-removing a dirty worktree, truly unmerged/unpushed
commits, or an open workstream with unfinished work. Report what was removed,
what was skipped (and why), and confirm `git status --short` is clean.
