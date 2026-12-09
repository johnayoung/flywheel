use crate::endpoint::{Endpoint, EndpointArgs};
use crate::script::query_escape;
use crate::util::{fail, human_bytes, print_json, str_field};
use serde_json::Value;
use std::io::Write;

#[derive(Debug, clap::Args)]
pub(crate) struct ArtifactsArgs {
    #[command(subcommand)]
    command: ArtifactsCommand,
}

#[derive(Debug, clap::Subcommand)]
enum ArtifactsCommand {
    /// Every session's artifacts dir, largest first: size, scratch share,
    /// whether its session is live, removed, or unknown, newest write
    Ls(LsArgs),
    /// Delete artifacts dirs (id, unique id prefix, or session name); a
    /// live session's only with --scratch. Run `ls` first: nothing else
    /// deletes paperwork.
    Rm(RmArgs),
}

#[derive(Debug, clap::Args)]
struct LsArgs {
    /// Print JSON instead of text.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    endpoint: EndpointArgs,
}

#[derive(Debug, clap::Args)]
struct RmArgs {
    /// The dirs to delete.
    #[arg(required = true, value_name = "DIR")]
    targets: Vec<String>,
    /// Delete only each dir's scratch/ (throwaway data), keeping its
    /// paperwork.
    #[arg(long)]
    scratch: bool,
    /// Print JSON instead of text.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    endpoint: EndpointArgs,
}

pub(crate) fn artifacts(args: &ArtifactsArgs, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    match &args.command {
        ArtifactsCommand::Ls(ls) => {
            let view = Endpoint::resolve(&ls.endpoint)
                .and_then(|conn| conn.blocking_call("GET", "/api/artifacts", None));
            match view {
                Ok(view) if ls.json => {
                    print_json(out, &view);
                    0
                }
                Ok(view) => {
                    print_dirs(out, &view);
                    0
                }
                Err(message) => fail(err, &message),
            }
        }
        ArtifactsCommand::Rm(rm) => {
            let conn = match Endpoint::resolve(&rm.endpoint) {
                Ok(conn) => conn,
                Err(message) => return fail(err, &message),
            };
            let mut code = 0;
            let mut done = Vec::new();
            for target in &rm.targets {
                let path = format!(
                    "/api/artifacts/{}{}",
                    query_escape(target),
                    if rm.scratch { "?scratch=true" } else { "" }
                );
                match conn.blocking_call("DELETE", &path, None) {
                    Ok(removed) => {
                        if !rm.json {
                            let _ = writeln!(out, "{}", removed_line(&removed));
                        }
                        done.push(removed);
                    }
                    Err(message) => code = fail(err, &format!("{target}: {message}")),
                }
            }
            if rm.json {
                print_json(out, &Value::Array(done));
            }
            code
        }
    }
}

fn label(dir: &Value) -> String {
    dir["name"]
        .as_str()
        .map_or_else(|| "-".to_owned(), str::to_owned)
}

fn removed_line(removed: &Value) -> String {
    let id = str_field(removed, "id");
    let what = if removed["scratch_only"] == true {
        "scratch of"
    } else {
        "artifacts of"
    };
    format!(
        "deleted {what} {} ({}), {}",
        label(removed),
        id.get(..8).unwrap_or(id),
        human_bytes(removed["freed_bytes"].as_u64().unwrap_or(0))
    )
}

fn when(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map_or_else(
        || "-".to_owned(),
        |t| {
            t.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        },
    )
}

fn print_dirs(out: &mut dyn Write, view: &Value) {
    let dirs = view["dirs"].as_array().map_or(&[][..], Vec::as_slice);
    let warn = view["warn_bytes"].as_u64().unwrap_or(0);
    let measured = view["measured_at"].as_i64().map_or_else(
        || "not yet measured".to_owned(),
        |ms| format!("measured {}", when(ms)),
    );
    let _ = writeln!(
        out,
        "{}: {} in {} dirs; flagged past {}; {measured}",
        str_field(view, "dir"),
        human_bytes(view["bytes"].as_u64().unwrap_or(0)),
        dirs.len(),
        human_bytes(warn),
    );
    if dirs.is_empty() {
        return;
    }
    let _ = writeln!(
        out,
        "{:<10} {:<10} {:<8} {:<16} {:<8} {:>8}  NAME",
        "SIZE", "SCRATCH", "HELD", "NEWEST", "ID", "FILES"
    );
    for dir in dirs {
        let id = str_field(dir, "id");
        let _ = writeln!(
            out,
            "{:<10} {:<10} {:<8} {:<16} {:<8} {:>8}  {}{}",
            human_bytes(dir["bytes"].as_u64().unwrap_or(0)),
            human_bytes(dir["scratch_bytes"].as_u64().unwrap_or(0)),
            str_field(dir, "held"),
            when(dir["newest"].as_i64().unwrap_or(0)),
            id.get(..8).unwrap_or(id),
            dir["files"].as_u64().unwrap_or(0),
            label(dir),
            if dir["warn"] == true { "  (large)" } else { "" },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_listing_prints_one_row_per_dir_and_flags_large_ones() {
        let view = json!({
            "dir": "/s/artifacts",
            "warn_bytes": 1024,
            "measured_at": null,
            "bytes": 4096,
            "dirs": [
                {"id": "0123456789abcdef0123456789abcdef", "name": "equities", "held": "live",
                 "bytes": 4000, "files": 3, "scratch_bytes": 2000, "newest": 0, "warn": true},
                {"id": "fedcba9876543210fedcba9876543210", "name": null, "held": "orphan",
                 "bytes": 96, "files": 1, "scratch_bytes": 0, "newest": 0, "warn": false}
            ]
        });
        let mut out = Vec::new();
        print_dirs(&mut out, &view);
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4, "{text}");
        assert!(lines[0].contains("4.0 KiB in 2 dirs; flagged past 1.0 KiB; not yet measured"));
        assert!(lines[2].contains("01234567") && lines[2].ends_with("equities  (large)"));
        assert!(lines[3].contains("orphan") && lines[3].ends_with("  -"));
        let removed = json!({"id": "0123456789abcdef", "name": "x", "scratch_only": true, "freed_bytes": 2048});
        assert_eq!(
            removed_line(&removed),
            "deleted scratch of x (01234567), 2.0 KiB"
        );
    }
}
