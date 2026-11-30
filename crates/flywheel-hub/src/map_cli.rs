//! `fw hub map [WORKSPACE]`: the living map in a terminal (see
//! [`crate::map`]): a repo's components by layer, the work in flight on
//! each (witnessed stage, session), import cycles, and components two
//! sessions change at once. `--replay N` derives the map at each of the
//! last N commits of a local repo (no hub needed).

use crate::endpoint::{Endpoint, EndpointArgs};
use crate::script::{query_escape, resolve};
use crate::util::{fail, print_json, str_field};
use serde_json::Value;
use std::io::Write;
use std::path::PathBuf;

#[derive(Debug, clap::Args)]
pub(crate) struct MapArgs {
    /// The workspace (id, unique id prefix, or name). Default: the one
    /// with a folder holding the current directory.
    workspace: Option<String>,
    /// Which of its folders (0-based).
    #[arg(long, value_name = "N", default_value_t = 0)]
    folder: usize,
    /// Every component, not only the ones with work on them.
    #[arg(long, conflicts_with = "replay")]
    all: bool,
    /// Derive the map at each of the last N commits of the repo at --dir
    /// (default: here), oldest first: what each changed structurally, and
    /// that every path it changed is on the map. Needs no hub.
    #[arg(long, value_name = "N", conflicts_with = "workspace")]
    replay: Option<usize>,
    /// With --replay: the repo.
    #[arg(long, value_name = "DIR", requires = "replay")]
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
    if let Some(count) = args.replay {
        let dir = match &args.dir {
            Some(dir) => dir.clone(),
            None => std::env::current_dir().map_err(|e| e.to_string())?,
        };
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
    let id = match &args.workspace {
        Some(query) => str_field(resolve(&workspaces, query, "workspace")?, "id").to_owned(),
        None => here(&workspaces)?,
    };
    let view = conn.blocking_call(
        "GET",
        &format!(
            "/api/map?workspace={}&folder={}",
            query_escape(&id),
            args.folder
        ),
        None,
    )?;
    if args.json {
        print_json(out, &view);
    } else {
        print_map(out, &view, args.all);
    }
    Ok(0)
}

/// The workspace with a folder holding the current directory.
fn here(workspaces: &[Value]) -> Result<String, String> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let cwd = cwd.canonicalize().unwrap_or(cwd);
    workspaces
        .iter()
        .filter_map(|w| {
            let depth = w["folders"]
                .as_array()?
                .iter()
                .filter_map(|f| f["path"].as_str())
                .filter(|p| cwd.starts_with(p))
                .map(str::len)
                .max()?;
            Some((depth, str_field(w, "id").to_owned()))
        })
        .max()
        .map(|(_, id)| id)
        .ok_or_else(|| "no workspace holds this directory: name one (fw hub ws ls)".to_owned())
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
    let mut layer = "";
    let mut quiet = 0usize;
    for c in components {
        let busy = str_field(c, "stage") != "on-main";
        if str_field(c, "layer") != layer {
            if quiet > 0 {
                let _ = writeln!(out, "  ({quiet} more on main)");
            }
            quiet = 0;
            layer = str_field(c, "layer");
            let _ = writeln!(out, "{layer}");
        }
        if !busy && !all {
            quiet += 1;
            continue;
        }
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
    if quiet > 0 {
        let _ = writeln!(out, "  ({quiet} more on main)");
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
                "  {:<20} {:<9} {:<8} {}{}",
                str_field(w, "name"),
                str_field(w, "stage"),
                str_field(w, "state"),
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
        let _ = writeln!(out, "cycle: {}", names.join(" <-> "));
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
