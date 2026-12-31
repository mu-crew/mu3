use super::*;

// ===========================================================================
// Queries
// ===========================================================================

pub(crate) fn next_cmd(ctx: &Ctx, a: &NextArgs) -> Result<Out> {
    let items = ops::next_queue(&ctx.conn, a.ws.as_deref())?;
    let next: Vec<NextHint> = items.iter().take(20).map(|i| i.hint.clone()).collect();
    ok(json!({ "items": items, "count": items.len() }), next)
}

pub(crate) fn status_cmd(ctx: &Ctx, a: &StatusArgs) -> Result<Out> {
    // Wrap all status reads in one DEFERRED read transaction so WAL snapshots stay consistent
    // between `next_queue` and the section queries.
    let tx = ctx.conn.unchecked_transaction()?;
    let items = ops::next_queue(&tx, Some(&a.ws))?;
    let mut out = ops::status_header(&tx, &a.ws, items.len())?;
    let counts = out["counts"].clone();

    let add_drilldown_hints =
        |next: &mut Vec<NextHint>, included: &std::collections::HashSet<StatusSection>| {
            if !included.contains(&StatusSection::Runs)
                && counts["runs_total"].as_u64().unwrap_or(0) > 0
            {
                next.push(hint!(
                    "Fetch full run history";
                    "status", "--ws", &a.ws, "--section", "runs"
                ));
            }
            if !included.contains(&StatusSection::Dag) && counts["edges"].as_u64().unwrap_or(0) > 0
            {
                next.push(hint!(
                    "Fetch DAG edges for visualization";
                    "status", "--ws", &a.ws, "--section", "dag"
                ));
            }
            if !included.contains(&StatusSection::Waves)
                && counts["open_waves"].as_u64().unwrap_or(0) > 0
            {
                next.push(hint!(
                    "Fetch open waves awaiting disposition";
                    "status", "--ws", &a.ws, "--section", "waves"
                ));
            }
            if !included.contains(&StatusSection::Human)
                && counts["human_needed"].as_u64().unwrap_or(0) > 0
            {
                next.push(hint!(
                    "Fetch pending human_needed items";
                    "status", "--ws", &a.ws, "--section", "human"
                ));
            }
            if !included.contains(&StatusSection::Next) && !items.is_empty() {
                next.push(hint!(
                    "Fetch full prioritized action queue";
                    "status", "--ws", &a.ws, "--section", "next"
                ));
            }
            next.push(hint!(
                "Fetch aggregated review/model/landing stats";
                "ws", "stats", &a.ws
            ));
        };

    if a.section.is_empty() {
        let mut next: Vec<NextHint> = items.iter().take(5).map(|i| i.hint.clone()).collect();
        let included =
            std::collections::HashSet::from([StatusSection::Summary, StatusSection::Units]);
        add_drilldown_hints(&mut next, &included);
        out.insert("units".into(), json!(ops::status_units(&tx, &a.ws)?));
        return ok(Value::Object(out), next);
    }

    let requested: std::collections::HashSet<StatusSection> = a.section.iter().copied().collect();
    if requested.contains(&StatusSection::All) {
        let mut snap = ops::status_snapshot(&tx, &a.ws)?;
        if let Value::Object(m) = &mut snap {
            m.insert("counts".into(), counts);
            m.insert("next_items".into(), json!(items));
        }
        let next: Vec<NextHint> = items.iter().take(20).map(|i| i.hint.clone()).collect();
        return ok(snap, next);
    }

    // Load only what the requested sections print: run `summary`/`evidence` can be 16 KiB each.
    out.insert(
        "requested_sections".into(),
        json!(a
            .section
            .iter()
            .map(StatusSection::as_str)
            .collect::<Vec<_>>()),
    );
    if !requested.contains(&StatusSection::Summary) {
        out.remove("sections");
    }
    if requested.contains(&StatusSection::Units) || requested.contains(&StatusSection::Dag) {
        out.insert("units".into(), json!(ops::status_units(&tx, &a.ws)?));
    }
    if requested.contains(&StatusSection::Dag) {
        out.insert("edges".into(), json!(ops::edge_list(&tx, &a.ws)?));
    }
    if requested.contains(&StatusSection::Runs) {
        let runs = ops::run_list(&tx, &a.ws, &RunFilter::default())?;
        out.insert("runs".into(), json!(runs));
    }
    if requested.contains(&StatusSection::Waves) {
        out.insert(
            "open_waves".into(),
            json!(ops::status_open_waves(&tx, &a.ws)?),
        );
    }
    if requested.contains(&StatusSection::Human) {
        out.insert(
            "human_needed".into(),
            json!(ops::status_human_needed(&tx, &a.ws)?),
        );
    }
    if requested.contains(&StatusSection::Next) {
        out.insert("next_items".into(), json!(items));
    }
    let mut next = Vec::new();
    add_drilldown_hints(&mut next, &requested);
    ok(Value::Object(out), next)
}

pub(crate) fn sql_cmd(ctx: &Ctx, a: &SqlArgs) -> Result<Out> {
    let out = db::query_readonly_sql(&ctx.db_path, &a.query, a.all)?;
    let count = out.rows.len();
    let next = if out.truncated && !a.all {
        vec![hint!("Row cap hit; raise it to 10,000"; "sql", &a.query, "--all")]
    } else {
        vec![]
    };
    ok(
        json!({ "rows": out.rows, "row_count": count, "truncated": out.truncated }),
        next,
    )
}

pub(crate) fn init_cmd(a: &InitArgs) -> Result<Out> {
    let home = assets::home_dir()?;
    let detected = assets::detect_harnesses(&home);
    let requested = assets::parse_harnesses(&a.harness)?;
    // Detected harnesses plus explicitly requested ones, in canonical order.
    let harnesses: Vec<&str> = assets::HARNESSES
        .iter()
        .copied()
        .filter(|h| detected.contains(h) || requested.contains(h))
        .collect();
    let files = assets::plan(&home, &harnesses);
    let mut rep = assets::install(&files, a.dry_run)?;
    let retired = assets::retired_paths(&home, &harnesses);
    assets::prune(&retired, a.dry_run, &mut rep)?;
    let paths = |v: &[PathBuf]| {
        v.iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
    };
    let mut next = Vec::new();
    if detected.is_empty() && requested.is_empty() {
        next.push(hint!("No harness config dir found under $HOME; install for every harness"; "init", "--harness", "all"));
    }
    if a.dry_run {
        if !rep.would_write.is_empty()
            || !rep.would_update.is_empty()
            || !rep.would_remove.is_empty()
        {
            let mut argv = vec!["init".to_string()];
            if !a.harness.is_empty() {
                argv.push("--harness".into());
                argv.push(a.harness.join(","));
            }
            next.push(NextHint::new(
                std::iter::once("mu3".to_string()).chain(argv),
                "Apply the planned changes",
            ));
        }
    } else {
        next.push(hint!("Verify the installation"; "doctor"));
    }
    ok(
        json!({
            "dry_run": a.dry_run,
            "home": home.display().to_string(),
            "detected_harnesses": detected,
            "harnesses": harnesses,
            "written": paths(&rep.written),
            "updated": paths(&rep.updated),
            "removed": paths(&rep.removed),
            "would_write": paths(&rep.would_write),
            "would_update": paths(&rep.would_update),
            "would_remove": paths(&rep.would_remove),
            "unchanged_count": rep.unchanged,
        }),
        next,
    )
}

pub(crate) fn doctor_cmd(ctx: &Ctx, a: &DoctorArgs) -> Result<Out> {
    let home = assets::home_dir().ok();
    let rep = doctor::run(&ctx.conn, a.deep, home.as_deref())?;
    ok(
        json!({
            "healthy": rep.healthy(),
            "deep": a.deep,
            "checks": rep.checks,
            "issues": rep.issues,
            "warnings": rep.warnings,
        }),
        rep.next,
    )
}

fn format_arg_token(arg: &Arg) -> String {
    let vals: Vec<String> = arg
        .get_possible_values()
        .into_iter()
        .filter(|v| !v.is_hide_set())
        .map(|v| v.get_name().to_string())
        .collect();
    let placeholder = if !vals.is_empty() {
        vals.join("|")
    } else if let Some(names) = arg.get_value_names() {
        names
            .iter()
            .map(|n| n.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        arg.get_id().as_str().to_uppercase()
    };
    let is_flag_only = matches!(
        arg.get_action(),
        ArgAction::SetTrue | ArgAction::SetFalse | ArgAction::Count
    );
    if let Some(long) = arg.get_long() {
        if is_flag_only {
            format!("--{long}")
        } else {
            format!("--{long} <{placeholder}>")
        }
    } else if let Some(short) = arg.get_short() {
        if is_flag_only {
            format!("-{short}")
        } else {
            format!("-{short} <{placeholder}>")
        }
    } else if arg.is_last_set() {
        format!("-- <{placeholder}...>")
    } else {
        format!("<{placeholder}>")
    }
}

pub(crate) fn format_arg(arg: &Arg) -> String {
    let token = format_arg_token(arg);
    if arg.is_required_set() {
        token
    } else {
        format!("[{token}]")
    }
}

pub(crate) fn collect_commands(
    cmd: &Command,
    prefix: &[String],
    out: &mut Vec<(String, String, String)>,
) {
    let subs: Vec<&Command> = cmd
        .get_subcommands()
        .filter(|s| s.get_name() != "help" && !s.is_hide_set())
        .collect();
    if subs.is_empty() {
        let mut parts: Vec<String> = Vec::new();
        let groups: Vec<_> = cmd.get_groups().filter(|g| g.is_required_set()).collect();
        let mut rendered_groups = std::collections::HashSet::new();
        for arg in cmd.get_arguments() {
            let id = arg.get_id().as_str();
            if id == "help" || id == "version" || arg.is_global_set() || arg.is_hide_set() {
                continue;
            }
            if let Some(group) = groups
                .iter()
                .find(|g| g.get_args().any(|id| id == arg.get_id()))
            {
                if rendered_groups.insert(group.get_id()) {
                    let choices = group
                        .get_args()
                        .filter_map(|id| cmd.get_arguments().find(|arg| arg.get_id() == id))
                        .filter(|arg| !arg.is_hide_set())
                        .map(format_arg_token)
                        .collect::<Vec<_>>();
                    parts.push(format!("<{}>", choices.join("|")));
                }
            } else {
                parts.push(format_arg(arg));
            }
        }
        let path = prefix.join(" ");
        let usage = if parts.is_empty() {
            path.clone()
        } else {
            format!("{path} {}", parts.join(" "))
        };
        let about = cmd.get_about().map(|a| a.to_string()).unwrap_or_default();
        out.push((path, usage, about));
        return;
    }
    for sub in subs {
        let mut next = prefix.to_vec();
        next.push(sub.get_name().to_string());
        collect_commands(sub, &next, out);
    }
}

pub(crate) fn guide_payload() -> Value {
    let root = Cli::command();
    let global_flags: Vec<String> = root
        .get_arguments()
        .filter(|a| a.is_global_set() && !a.is_hide_set())
        .map(format_arg)
        .collect();
    let mut cmds = Vec::new();
    collect_commands(&root, &[], &mut cmds);
    let cheatsheet = cmds
        .iter()
        .map(|(_, usage, _)| usage.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let commands: Vec<Value> = cmds
        .into_iter()
        .map(|(cmd, usage, about)| json!({ "command": cmd, "usage": usage, "about": about }))
        .collect();
    json!({
        "global_flags": global_flags,
        "db_default": "$MU3_DB else $XDG_STATE_HOME/mu3/mu3.db else ~/.local/state/mu3/mu3.db",
        "exit_codes": {
            "0": "ok",
            "1": "runtime / plugin / unknown-effect error",
            "2": "guard or invariant refused",
            "3": "human action required (human_needed)",
            "5": "CLI usage / parse error"
        },
        "cheatsheet": cheatsheet,
        "commands": commands
    })
}
