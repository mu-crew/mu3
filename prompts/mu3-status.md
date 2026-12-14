---
description: "Inline status board and DAG for a workstream (mu3 status → html_render)"
argument-hint: "[ws]"
---
Load the mu3 skill, read its `recipes/visuals.md` in full (rendering rules and
the **status** section), and render the board for: ${@:-the most recent open workstream (`mu3 ws list`)}.
Data: `mu3 status --ws <ws>` (plus `--section dag --section runs` and `mu3 ws stats <ws>` as needed). Preview with `html_preview` at 728 and 360 px,
then `html_render`.
