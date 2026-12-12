---
description: "Review wave/tournament/finding candidates side by side and record keep/drop/defer"
argument-hint: "<unit> [wave]"
---
Load the mu3 skill, read `recipes/visuals.md` (rendering rules and the **join**
section) and `recipes/split.md` in full. Data: `mu3 run list --ws <ws> --wave
<label>`. Render the roster with side-by-side previews, per-row Keep/Drop/Defer
staging and a **Copy reply** button. When I reply (`keep 1, drop 2, defer 3: why`), run
`mu3 run dispose <run> kept|dropped|deferred --reason "<why>"` for every arm, then offer
`/mu3-land`.

Target: $@
