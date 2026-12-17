# Writing a brief

Use for every `delegate_task` `task`: work, reviewer, refuter, merge. The child starts with
**no parent history**, only this text. No secrets in it.

```text
Unit <id> in workstream <ws> (run <run.id>). Repo: <path>. Base: <base_ref>@<sha>.
GOAL: <one sentence>
CONTEXT: <only what differs from the goal's brief event; or "read: mu3 log list --ws <ws> --unit <id>">
FILES: <paths it may change>
DONE WHEN: <checkable, exhaustive criterion>
VERIFY: <exact targeted command(s)>
FINAL ACTION: commit on your worktree branch, then reply with:
SUMMARY: <what you did>
FILES: <changed paths>
EVIDENCE: <command>: <exit code / result>   (fast + slow gate records per test-health)
```

- **End on a criterion** both checkable and exhaustive: "every file in UNITS compiles under
  `npm run typecheck`", not "update the call sites".
- **Share once.** Common context goes in the goal's `brief` event; each unit brief holds the delta.
- **State the target, not the ban**: "edit only `src/auth/`".
- **Ask for evidence**: commands and exit codes, never "should work".
- **Refutation.** A brief naming a cause, fix, threshold or code fact needs a recorded
  `refute` run first ([findings](findings.md)); otherwise add `REFUTE-EXEMPT: <why>`.
- Reviewers/refuters/judges get the claim, paths and criteria, never the author's reasoning, and
  end with `VERDICT: pass|fail|confirmed|refuted|unverified <line>` + `EVIDENCE:` (3–6 lines).
  *You* then enter the verdict via `run settle --verdict`.

## Worker rules (what the child does)

- Your cwd is your worktree; don't `cd` out of it, don't create other checkouts.
- Commit before you finish: the orchestrator lands **commits**, not the working tree.
  An empty `base..head` diff on a code unit is refused at settle.
- Follow VERIFY and [test-health](test-health.md): fast while iterating, slow for your area
  before you finish; report both records, or why one is inapplicable. Prove fixes directly
  and delete temporary repro tests unless they clear the repo's permanent CI bar.
- Keep each tool call to minutes; a long silent call looks hung.
- A review or audit reports each problem with `file:line` + a command, one line each.
- Can't or won't do it: finish with `BLOCKED: <why>` (the orchestrator decides `wontfix`/split).
- Don't run `mu3` yourself unless told to; the orchestrator owns state.

## Quoting

Pass multi-line prose to `mu3` through a quoted heredoc so `$`, backticks and apostrophes stay literal:

```bash
mu3 log add --ws <ws> --unit <id> --kind brief --body "$(cat <<'EOF'
it's fine: $HOME stays literal
EOF
)"
```
