---
description: "Re-enter old work: decide DROP or CONTINUE, modernize if needed, ELI5 handoff — not post-close teardown"
argument-hint: "[thread|ws|pr]"
---
Load the mu3 skill and read `recipes/catch-up.md` in full, then catch the user up on:
${@:-this thread / its linked PR / the most relevant open workstream (`mu3 ws list`)}.

Decide DROP or CONTINUE from live evidence (forge + default branch + mu3 status if a
ws is involved). On DROP: close only our PRs/issues, notify a teammate if handing off,
clean by recorded handle, settle the thread. On CONTINUE: run course-correct's stale-work
gate, then leave an unsettled ELI5 (What this is / Where it's at / What's left / Next step).
Do not jump to `recipes/cleanup.md` before deciding DROP (or unless the workstream is already closed).
