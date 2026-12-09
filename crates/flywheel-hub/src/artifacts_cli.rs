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
    /// whether its session is live, removed, or unknown, newest write.
    /// With DIR, what is inside that one, largest first.
    Ls(LsArgs),
    /// Delete artifacts dirs (id, unique id prefix, or session name); a
    /// live session's only with --scratch. With --path, only those paths
    /// inside one ended session's dir. Run `ls` first: nothing else
    /// deletes paperwork.
    Rm(RmArgs),
}

#[derive(Debug, clap::Args)]
struct LsArgs {
    /// One dir to look inside (id, unique id prefix, or session name).
    #[arg(value_name = "DIR")]
    target: Option<String>,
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
    #[arg(long, conflicts_with = "paths")]
    scratch: bool,
    /// Delete only this path inside the dir (relative, no `..`, never
    /// through a symlink), keeping the rest; repeatable. Takes one DIR,
    /// whose session has ended.
    #[arg(long = "path", value_name = "SUBPATH")]
    paths: Vec<String>,
    /// Print JSON instead of text.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    endpoint: EndpointArgs,
}

impl RmArgs {
    fn calls(&self) -> Result<Vec<(String, String)>, String> {
        let dir = |target: &str| format!("/api/artifacts/{}", query_escape(target));
        if self.paths.is_empty() {
            let scratch = if self.scratch { "?scratch=true" } else { "" };
            return Ok(self
                .targets
                .iter()
                .map(|t| (t.clone(), format!("{}{scratch}", dir(t))))
                .collect());
        }
        let [target] = &self.targets[..] else {
            return Err("--path deletes inside one dir: name exactly one DIR".to_owned());
        };
        Ok(self
            .paths
            .iter()
            .map(|p| {
                (
                    format!("{target}: {p}"),
                    format!("{}?path={}", dir(target), query_escape(p)),
                )
            })
            .collect())
    }
}

pub(crate) fn artifacts(args: &ArtifactsArgs, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    match &args.command {
        ArtifactsCommand::Ls(ls) => {
            let url = ls.target.as_deref().map_or_else(
                || "/api/artifacts".to_owned(),
                |t| format!("/api/artifacts/{}", query_escape(t)),
            );
            let view = Endpoint::resolve(&ls.endpoint)
                .and_then(|conn| conn.blocking_call("GET", &url, None));
            match view {
                Ok(view) if ls.json => {
                    print_json(out, &view);
                    0
                }
                Ok(view) if ls.target.is_some() => {
                    print_entries(out, &view);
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
            let calls = match rm.calls() {
                Ok(calls) => calls,
                Err(message) => return fail(err, &message),
            };
            let conn = match Endpoint::resolve(&rm.endpoint) {
                Ok(conn) => conn,
                Err(message) => return fail(err, &message),
            };
            let mut code = 0;
            let mut done = Vec::new();
            for (target, path) in &calls {
                match conn.blocking_call("DELETE", path, None) {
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
    let what = match removed["path"].as_str() {
        Some(path) => format!("{path} of"),
        None if removed["scratch_only"] == true => "scratch of".to_owned(),
        None => "artifacts of".to_owned(),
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

fn print_entries(out: &mut dyn Write, view: &Value) {
    let entries = view["entries"].as_array().map_or(&[][..], Vec::as_slice);
    let _ = writeln!(
        out,
        "{} ({}, {}): {} in {} files",
        str_field(view, "dir"),
        label(view),
        str_field(view, "held"),
        human_bytes(view["bytes"].as_u64().unwrap_or(0)),
        view["files"].as_u64().unwrap_or(0),
    );
    for entry in entries {
        let kind = str_field(entry, "kind");
        let _ = writeln!(
            out,
            "{:<10} {:>8}  {}{}",
            human_bytes(entry["bytes"].as_u64().unwrap_or(0)),
            entry["files"].as_u64().unwrap_or(0),
            str_field(entry, "path"),
            match kind {
                "dir" => "/",
                "link" => "  (symlink, not followed)",
                _ => "",
            },
        );
    }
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
        let removed = json!({"id": "0123456789abcdef", "name": null, "scratch_only": false,
                             "path": "tape", "freed_bytes": 2048});
        assert_eq!(
            removed_line(&removed),
            "deleted tape of - (01234567), 2.0 KiB"
        );
    }

    fn rm(args: &[&str]) -> Result<RmArgs, clap::Error> {
        #[derive(clap::Parser)]
        struct Cli {
            #[command(flatten)]
            rm: RmArgs,
        }
        use clap::Parser;
        Cli::try_parse_from(std::iter::once("rm").chain(args.iter().copied())).map(|c| c.rm)
    }

    #[test]
    fn rm_with_paths_calls_one_delete_per_path_inside_one_dir() {
        let calls = rm(&["b71c", "--path", "tape", "--path", "tape 2/x"])
            .unwrap()
            .calls()
            .unwrap();
        assert_eq!(
            calls,
            [
                (
                    "b71c: tape".to_owned(),
                    "/api/artifacts/b71c?path=tape".to_owned()
                ),
                (
                    "b71c: tape 2/x".to_owned(),
                    "/api/artifacts/b71c?path=tape%202%2Fx".to_owned()
                ),
            ]
        );
        let calls = rm(&["a", "b", "--scratch"]).unwrap().calls().unwrap();
        assert_eq!(calls[1].1, "/api/artifacts/b?scratch=true");
        assert!(rm(&["a", "b", "--path", "x"]).unwrap().calls().is_err());
        assert!(rm(&["a", "--path", "x", "--scratch"]).is_err());
    }

    #[test]
    fn a_dir_listing_prints_its_entries_largest_first() {
        let view = json!({
            "id": "b71c2e32b71c2e32b71c2e32b71c2e32", "name": "filler", "held": "removed",
            "bytes": 8700000000u64, "files": 12, "dir": "/s/artifacts/b71c",
            "entries": [
                {"path": "tape2", "kind": "dir", "bytes": 5000000000u64, "files": 10},
                {"path": "RESULT-1.txt", "kind": "file", "bytes": 900, "files": 1},
                {"path": "out", "kind": "link", "bytes": 0, "files": 0}
            ]
        });
        let mut out = Vec::new();
        print_entries(&mut out, &view);
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4, "{text}");
        assert!(
            lines[0].starts_with("/s/artifacts/b71c (filler, removed): 8.1 GiB in 12 files"),
            "{text}"
        );
        assert!(lines[1].ends_with("tape2/"), "{text}");
        assert!(lines[2].ends_with(" RESULT-1.txt"), "{text}");
        assert!(lines[3].ends_with("out  (symlink, not followed)"), "{text}");
    }
}
