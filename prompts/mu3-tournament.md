---
description: "Tournament with mu3: competing attempts in one wave, judged in pairs against a rubric"
argument-hint: "<what to choose or build>"
---
Run a tournament with mu3. Load the mu3 skill, then read its `recipes/split.md`
(Wave) in full. Ask me for the rubric first if the task does not imply one.
Reserve every arm in one turn: `mu3 run reserve --unit <u> --wave <label>
--kind work` (code) or `--kind explore` (advice), different models, each brief
naming the options it rejects. Judge pairs with `--kind review --wave <label>`
(omit `--subject-sha` on a multi-arm pair judge, or bind `--subject-sha` to the
winning arm's head; swap order on a close call). Then `mu3 run dispose` every
arm: exactly one `kept` code arm (the typed winner record), the rest
`dropped|deferred --reason`. Wild divergence means an under-specified brief:
reframe and re-run as a new wave.

Task: $@
