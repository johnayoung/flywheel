//! `fw hub map [WORKSPACE]`: the living map in a terminal (see
//! [`crate::map`]): a repo's components by layer, the work in flight on
//! each (witnessed stage, session), import cycles, and components two
//! sessions change at once. `--replay N` derives the map at each of the
//! last N commits of a local repo, and `--diff BASE` what HEAD did to the
//! structure since it left BASE, failing on a new import cycle (both need
//! no hub).

use crate::endpoint::{Endpoint, EndpointArgs};
use crate::script::{query_escape, resolve};
use crate::util::Canonical;
use crate::util::{fail, print_json, str_field};
use serde_json::Value;
use std::io::Write;
use std::path::PathBuf;

#[derive(Debug, clap::Args)]
pub(crate) struct MapArgs {
    /// The workspace (id, unique id prefix, or name). Default: the one
    /// with a folder holding the current directory.
    workspace: Option<String>,
    /// Which of its folders (0-based). Default: the one holding the
    /// current directory, else the first.
    #[arg(long, value_name = "N")]
    folder: Option<usize>,
    /// Every component, not only the ones with work on them.
    #[arg(long, conflicts_with = "replay")]
    all: bool,
    /// Derive the map at each of the last N commits of the repo at --dir
    /// (default: here), oldest first: what each changed structurally, and
    /// that every path it changed is on the map. Needs no hub.
    #[arg(long, value_name = "N", conflicts_with = "workspace")]
    replay: Option<usize>,
    /// What HEAD did to the structure since it left BASE (their merge
    /// base): components and imports added or removed, import cycles it
    /// made, modules that joined one. Exit 1 on a new cycle (a drift check
    /// for `verify`). Needs no hub.
    #[arg(long, value_name = "BASE", conflicts_with_all = ["workspace", "replay", "all"])]
    diff: Option<String>,
    /// With --replay or --diff: the repo (default: here).
    #[arg(long, value_name = "DIR")]
    dir: Option<PathBuf>,
    /// Print JSON instead of text.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    endpoint: EndpointArgs,
}

pub(crate) fn map(args: &MapArgs, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    match run(args, out) {
        Ok(code) => code,
        Err(message) => fail(err, &message),
    }
}

fn run(args: &MapArgs, out: &mut dyn Write) -> Result<i32, String> {
    let dir = || match &args.dir {
        Some(dir) => Ok(dir.clone()),
        None => std::env::current_dir().map_err(|e| e.to_string()),
    };
    if args.dir.is_some() && args.replay.is_none() && args.diff.is_none() {
        return Err("--dir goes with --replay or --diff".to_owned());
    }
    if let Some(base) = &args.diff {
        let drift = crate::hub::map::drift_of(&dir()?, base, "HEAD")?;
        if args.json {
            print_json(
                out,
                &serde_json::to_value(&drift).map_err(|e| e.to_string())?,
            );
        } else {
            print_drift(out, base, &drift);
        }
        return Ok(i32::from(!drift.new_cycles.is_empty()));
    }
    if let Some(count) = args.replay {
        let dir = dir()?;
        let steps = crate::hub::map::replay(&dir, count)?;
        if args.json {
            print_json(
                out,
                &serde_json::to_value(&steps).map_err(|e| e.to_string())?,
            );
        } else {
            print_replay(out, &steps);
        }
        // Off the map is the failure this checks for.
        return Ok(i32::from(steps.iter().any(|s| !s.unplaced.is_empty())));
    }
    let conn = Endpoint::resolve(&args.endpoint)?;
    let workspaces = conn.blocking_workspaces()?;
    let (id, folder) = match &args.workspace {
        Some(query) => {
            let workspace = resolve(&workspaces, query, "workspace")?;
            (
                str_field(workspace, "id").to_owned(),
                holding(workspace).map(|(_, i)| i),
            )
        }
        None => here(&workspaces)?,
    };
    let folder = args.folder.or(folder).unwrap_or(0);
    let view = conn.blocking_call(
        "GET",
        &format!("/api/map?workspace={}&folder={folder}", query_escape(&id)),
        None,
    )?;
    if args.json {
        print_json(out, &view);
    } else {
        print_map(out, &view, args.all);
    }
    Ok(0)
}

/// The workspace with the innermost folder holding the current directory,
/// and that folder's index.
pub(crate) fn here(workspaces: &[Value]) -> Result<(String, Option<usize>), String> {
    workspaces
        .iter()
        .filter_map(|w| {
            let (depth, index) = holding(w)?;
            Some((depth, str_field(w, "id").to_owned(), index))
        })
        .max()
        .map(|(_, id, index)| (id, Some(index)))
        .ok_or_else(|| "no workspace holds this directory: name one (fw hub ws ls)".to_owned())
}

/// The innermost of `workspace`'s folders holding the current directory:
/// (its path's length, its index).
fn holding(workspace: &Value) -> Option<(usize, usize)> {
    let cwd = std::env::current_dir().ok()?;
    let cwd = cwd.canonical().unwrap_or(cwd);
    workspace["folders"]
        .as_array()?
        .iter()
        .enumerate()
        .filter_map(|(i, f)| Some((f["path"].as_str()?, i)))
        .filter(|(p, _)| cwd.starts_with(p))
        .map(|(p, i)| (p.len(), i))
        .max()
}

fn print_map(out: &mut dyn Write, view: &Value, all: bool) {
    let empty = Vec::new();
    let components = view["components"].as_array().unwrap_or(&empty);
    let work = view["work"].as_array().unwrap_or(&empty);
    let cycles = view["cycles"].as_array().unwrap_or(&empty);
    let head: String = str_field(view, "head").chars().take(10).collect();
    let _ = writeln!(
        out,
        "{} @ {head}: {} components, {} imports, {} cycle(s), {} session(s) at work",
        str_field(view, "repo"),
        components.len(),
        view["edges"].as_array().map_or(0, Vec::len),
        cycles.len(),
        work.len()
    );
    let mut layers: Vec<(&str, Vec<&Value>)> = Vec::new();
    for c in components {
        match layers.last_mut() {
            Some((name, list)) if *name == str_field(c, "layer") => list.push(c),
            _ => layers.push((str_field(c, "layer"), vec![c])),
        }
    }
    let mut quiet_layers = 0usize;
    for (layer, list) in &layers {
        let busy: Vec<&&Value> = list
            .iter()
            .filter(|c| all || str_field(c, "stage") != "on-main")
            .collect();
        if busy.is_empty() {
            quiet_layers += 1;
            continue;
        }
        let _ = writeln!(out, "{layer}");
        for c in &busy {
            let names: Vec<String> = c["work"]
                .as_array()
                .unwrap_or(&empty)
                .iter()
                .filter_map(Value::as_str)
                .map(|id| {
                    work.iter()
                        .find(|w| str_field(w, "session") == id)
                        .map_or_else(|| id.to_owned(), |w| str_field(w, "name").to_owned())
                })
                .collect();
            let _ = writeln!(
                out,
                "  {:<24} {:<9} {:>6} lines  {}",
                str_field(c, "name"),
                str_field(c, "stage"),
                c["lines"].as_u64().unwrap_or(0),
                names.join(", ")
            );
        }
        if busy.len() < list.len() {
            let _ = writeln!(out, "  ({} more on main)", list.len() - busy.len());
        }
    }
    if quiet_layers > 0 {
        let _ = writeln!(
            out,
            "({quiet_layers} layer(s) with no work; --all lists them)"
        );
    }
    if !work.is_empty() {
        let _ = writeln!(out, "\nwork:");
        for w in work {
            let boxes: Vec<&str> = w["components"]
                .as_array()
                .unwrap_or(&empty)
                .iter()
                .filter_map(Value::as_str)
                .collect();
            let _ = writeln!(
                out,
                "  {:<20} {:<9} {:<8} {}{}{}",
                str_field(w, "name"),
                str_field(w, "stage"),
                str_field(w, "state"),
                if w["shared"].as_bool() == Some(true) {
                    "(shared checkout) "
                } else {
                    ""
                },
                if boxes.is_empty() {
                    "(no change yet)".to_owned()
                } else {
                    boxes.join(", ")
                },
                w["doing"]
                    .as_str()
                    .map(|d| format!("  -- {d}"))
                    .unwrap_or_default()
            );
        }
    }
    for c in view["contested"].as_array().unwrap_or(&empty) {
        let _ = writeln!(
            out,
            "contested: {} is changed by {} sessions at once",
            str_field(c, "component"),
            c["sessions"].as_array().map_or(0, Vec::len)
        );
    }
    for cycle in cycles {
        let names: Vec<&str> = cycle
            .as_array()
            .unwrap_or(&empty)
            .iter()
            .filter_map(Value::as_str)
            .collect();
        // A crate root that re-exports joins most of its modules in one.
        let shown = names.len().min(6);
        let more = if names.len() > shown {
            format!(" <-> ... ({} components)", names.len())
        } else {
            String::new()
        };
        let _ = writeln!(out, "cycle: {}{more}", names[..shown].join(" <-> "));
    }
}

fn print_drift(out: &mut dyn Write, base: &str, drift: &crate::map::Drift) {
    if drift.is_empty() {
        let _ = writeln!(out, "no structural change since {base}");
        return;
    }
    let list = |out: &mut dyn Write, sign: &str, items: &[String]| {
        for item in items {
            let _ = writeln!(out, "  {sign} {item}");
        }
    };
    let _ = writeln!(
        out,
        "since {base}: components +{} -{}, imports +{} -{}",
        drift.added_components.len(),
        drift.removed_components.len(),
        drift.added_edges.len(),
        drift.removed_edges.len()
    );
    list(out, "+", &drift.added_components);
    list(out, "-", &drift.removed_components);
    list(out, "+", &drift.added_edges);
    list(out, "-", &drift.removed_edges);
    if !drift.joined_cycles.is_empty() {
        let _ = writeln!(
            out,
            "joined an existing cycle: {}",
            drift.joined_cycles.join(", ")
        );
    }
    for cycle in &drift.new_cycles {
        let _ = writeln!(out, "NEW CYCLE: {}", cycle.join(" <-> "));
    }
}

fn print_replay(out: &mut dyn Write, steps: &[crate::hub::map::ReplayStep]) {
    let mut structural = 0usize;
    let mut unplaced = 0usize;
    let mut slowest = 0u64;
    for step in steps {
        slowest = slowest.max(step.millis);
        unplaced += step.unplaced.len();
        if step.added.is_empty() && step.removed.is_empty() {
            continue;
        }
        structural += 1;
        let _ = writeln!(
            out,
            "{} {:<60} +{} -{}  ({} components, {} imports, {} ms)",
            step.commit,
            step.subject.chars().take(60).collect::<String>(),
            step.added.len(),
            step.removed.len(),
            step.components,
            step.edges,
            step.millis
        );
        for p in &step.unplaced {
            let _ = writeln!(out, "  OFF THE MAP: {p}");
        }
    }
    let _ = writeln!(
        out,
        "{} commit(s): {structural} changed the structure; {unplaced} changed path(s) off the map; slowest derive {slowest} ms",
        steps.len()
    );
}
