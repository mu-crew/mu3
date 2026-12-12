---
description: "Landing ladder and Close Guard for a unit or workstream"
argument-hint: "<ws> [unit]"
---
Load the mu3 skill, read `recipes/visuals.md` (rendering rules and the **land**
section) and `recipes/merge.md` in full. For each done unit run
`mu3 land check --ws <ws> <unit>`; preview the guard with
`mu3 unit state --ws <ws> <unit> done --dry-run` (and `mu3 ws close <ws> --dry-run`).
Render the ladder (solid = landed/attested, dashed = patch/unverified) and the guard
checklist. On `attest <unit> as <sha>` run `mu3 land record`; on `close`, run the
done/close verb; never use `--force` unless I give a reason.

Target: $@
