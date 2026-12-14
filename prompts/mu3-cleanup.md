---
description: "Post-workstream teardown: worktrees, scratch areas, /tmp files, remote workspaces, refs, and T3 state"
argument-hint: "[ws]"
---
Load the mu3 skill and read `recipes/cleanup.md` in full, then run teardown for:
${@:-the most recently closed or open workstream (`mu3 ws list`)}.

Execute safe cleanups (`mu3 wt prune`, `ws archive` if closed, session `/tmp`
scratch & repo caches) after previewing non-managed paths; pause and ask before
force-removing dirty/unlanded worktrees, unmerged branches, or an open
workstream. Report what was removed, what was skipped (and why), and confirm
`git status --short` is clean.
