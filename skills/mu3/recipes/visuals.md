# Visuals

Inline boards for `/mu3-status` and `/mu3-next` (plus on-demand `split`, `join`, and `land` layouts), rendered in
T3 Code with `html_preview` (check) then `html_render` (show). Every layout below is a **loose
starting point**: reshape, drop panels, or drill in when asked. Never rebuild a transcript viewer;
link the T3 thread instead (`runs.external_thread_id`).

## Rendering rules

- Inline SVG + vanilla JS in one self-contained HTML string; no CDN, no `fetch`.
- Transparent `html`/`body`; no outer card, banner or title (T3 supplies the gutter).
- Theme variables only: `--card --foreground --muted-foreground --primary --success --warning --info
  --destructive --border --radius --font-mono --chart-1…6`; dividers via `color-mix(in srgb, var(--border) 60%, transparent)`.
- `tabular-nums` and `white-space: nowrap` on numeric cells. Fixed pixel chart heights; height < 2000 px.
- Responsive: SVG gets a `viewBox` and `width:100%`; check `html_preview` at **728 px and 360 px**,
  then `html_render` with `height = contentHeight`.
- Short IDs on every actionable item (`#1`, unit local_id, run label) so one-line replies work.
- **Sandboxed: a visual cannot run `mu3`.** All mutation goes back through chat. Multi-item
  review sets stage choices client-side and offer a **Copy reply** button
  (`navigator.clipboard.writeText(reply)`; also show the text in a `<pre>` as a fallback).

## Data (progressive disclosure — fetch only the chunks you draw)

| Need | Command |
|---|---|
| compact overview + drilldown hints | `mu3 status --ws <ws>` → `workstream, counts, units[{local_id,title,kind,deliverable,status,blockers,latest_work,latest_review,latest_landing}], sections` + `next` hints to non-empty slices |
| targeted status chunk(s) | `mu3 status --ws <ws> --section <summary\|units\|dag\|runs\|waves\|human\|next\|all>` (repeatable; e.g. `--section dag` for a DAG visual, `--section runs` for timelines) |
| review / model / landing metrics | `mu3 ws stats <ws>` → `units, runs, reviews{total,pass,fail,first_pass_rate,avg_rounds_per_unit,rounds_by_unit}, landings, models` |
| all workstreams | `mu3 ws list` (add `--all` for archived), then `mu3 status --ws <w>` per live one |
| attention queue | `mu3 next [--ws <ws>]` → `items[{category,priority,workstream,unit,run_id,summary,hint}]` |
| landing proof | `mu3 land check --ws <ws> <unit>` → `check.rung, solid, source_sha, base_sha, target_ref, last_recorded` |
| guard preview | `mu3 unit state --ws <ws> <unit> done --dry-run`, `mu3 ws close <ws> --dry-run` (exit 2 lists violations) |
| events | `mu3 log list --ws <ws> --limit 50` |
| anything else | `mu3 sql "<SELECT>" --all` (row cap 500 → 10,000) |

Start with `mu3 status --ws <ws>` (and `mu3 ws stats <ws>` for KPI/ROI panels), then follow its
`next` hints to pull only the `--section` chunks your layout needs. Embed the JSON as a literal
`const DATA = {...}` (trim fields you don't draw).

## status

Data: `mu3 status --ws <ws>` for KPIs + compact units, plus `mu3 status --ws <ws> --section dag --section runs` when drawing the DAG and active runs strip (and `mu3 ws stats <ws>` for review/model metrics).

Four panels: (1) KPI strip (units by status, runs in flight, human-needed) + stacked status bar;
tab toggle to the event log. (2) Left-to-right SVG DAG; click a node to highlight its chain and
fill an inspector (title, kind, deliverable, runs, latest landing). (3) Active runs strip: harness,
model, status, link to the T3 thread. (4) Filterable, sortable unit table.

```js
// col = longest blocker chain; edges: blocker -> blocked
const incoming = Object.create(null); for (const e of DATA.edges) (incoming[e.blocked] ??= []).push(e.blocker);
const col = Object.create(null); const c = id => col[id] ??= 1 + Math.max(-1, ...(incoming[id] ?? []).map(c));
const rows = {}; // per col: index -> y
// node (x = col*190, y = row*56); edge: M x1,y1 C x1+60,y1 x2-60,y2 x2,y2
```

Colour by status (`done` success, `active` info, `parked` warning, `rejected|wontfix` muted, `open` border).
Handoff: `drill <id>`, `join <wave>`, `land <unit>`.

## next

Priority-grouped queue from `mu3 next`; **one card per undisposed wave, not per arm**. Groups:
1 human needed · 2 undisposed arms · 3 stale/unknown/stuck runs · 4 ready to land/close · 5 ready work.
Card: `#n`, workstream, age, summary, suggested action (the item's `hint.argv`). Collapse empty groups.
Handoff: `drill #2` (status), `join #1`, `answer #3: <text>` (you run `mu3 log add --ws <ws> --kind human_resolved --ref-seq <seq> --body "<text>"`),
`go #5` (you run the hint).

## split

Plan preview **before** launching; the user adjusts, then you reserve and delegate (see [split](split.md)).
Subtasks: proposed DAG, nodes with model + one-line brief, mark what blocks the goal. Wave: arm cards
with kind (`work|explore`), model, worktree, judge plan. Handoff: `launch`, `drop #2`, `model #3 = <m>`.
After launch, point to join.

## join

For a finished wave, tournament or finding set needing keep/drop/defer. Data: `mu3 run list --ws <ws> --wave <label>`
(or `--unit` / finding units + their refute runs), each arm's `summary`, `verdict`, `head_sha`, `worktree_path`;
for code arms check cleanliness: `git -C <worktree> status --porcelain --untracked-files=all`.
Layout: compact roster (short id, status, verdict badge, summary length, dirty flag); two pinned
side-by-side previews (click a row to swap one); per-row Keep/Drop/Defer toggles + rationale input;
**Copy reply**.

Invariants: every arm gets a disposition (no implicit drops); a dirty worktree is flagged and refused
unless the user overrides; at most one `kept` work arm per unit. Findings: `keep` = add a blocking fix
unit, `drop` = `rejected`, `defer` = `unedge`.

Handoff reply: `keep 1, drop 2, defer 3: <why>`. You then run, per arm,
`mu3 run dispose <run> kept|dropped|deferred --reason "<why>" [--allow-dirty]` and read each result;
then offer [land](#land). A decision merges nothing.

## land

Per-unit ladder table (unit, completion, ref/sha, rung badge, flags) above a Close Guard checklist.
Rungs: **landed** and **attested** drawn solid; **patch** and **unverified** dashed (a hint, never proof).
Checklist = the `violations` from `unit state … done --dry-run` / `ws close --dry-run`
(open blockers, in-flight runs, undisposed arms, failing review verdicts, non-solid landing).
Handoff: `attest <unit> as <sha> on <branch>` (you run `mu3 land record --ws <ws> <unit> --landed-sha <sha>
--landed-base-sha <base>`), `close <unit|ws>` (you run the done/close verb; never `--force` without a reason from the human).
