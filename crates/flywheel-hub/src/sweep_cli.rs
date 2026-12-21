use crate::endpoint::{Endpoint, EndpointArgs};
use crate::util::{fail, human_bytes, print_json, str_field};
use serde_json::{Value, json};
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

const SWEEP_TIMEOUT: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, clap::Args)]
pub(crate) struct SweepArgs {
    /// List what would go and what is kept, and why; delete nothing.
    #[arg(long)]
    dry_run: bool,
    /// Every eligible dir, whatever the disk use (default: only on a
    /// filesystem past the high watermark, down to the low one).
    #[arg(long)]
    all: bool,
    /// Print JSON instead of text.
    #[arg(long)]
    json: bool,
    /// Write a keep marker (`.fw-keep-build`) at the root of the worktree
    /// PATH instead of sweeping: neither it nor its `target/` is swept
    /// while the marker holds.
    #[arg(long, value_name = "PATH", conflicts_with_all = ["dry_run", "all"])]
    keep: Option<PathBuf>,
    /// With --keep: the marker expires at TIME (RFC 3339, or a span from
    /// now: 12h, 3d).
    #[arg(long, value_name = "TIME", requires = "keep")]
    until: Option<String>,
    #[command(flatten)]
    endpoint: EndpointArgs,
}

fn until_time(raw: &str) -> Result<chrono::DateTime<chrono::Utc>, String> {
    let now = chrono::Utc::now();
    if let Ok(at) = chrono::DateTime::parse_from_rfc3339(raw.trim()) {
        return Ok(at.with_timezone(&chrono::Utc));
    }
    let span = crate::activity::parse_age(raw)
        .map_err(|_| format!("--until {raw}: want an RFC 3339 time or a span like 12h, 3d"))?;
    Ok(now + span)
}

pub(crate) fn sweep(args: &SweepArgs, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    if let Some(path) = &args.keep {
        let until = match args.until.as_deref().map(until_time).transpose() {
            Ok(until) => until,
            Err(message) => return fail(err, &message),
        };
        return match crate::sweep::write_keep(path, until) {
            Ok(marker) => {
                if args.json {
                    print_json(
                        out,
                        &json!({ "marker": marker, "until": until.map(|t| t.to_rfc3339()) }),
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "kept {}{}",
                        marker.display(),
                        until.map_or_else(
                            || " (until the file is removed)".to_owned(),
                            |t| format!(" until {}", t.to_rfc3339())
                        )
                    );
                }
                0
            }
            Err(message) => fail(err, &message),
        };
    }
    let run = || -> Result<Value, String> {
        Endpoint::resolve(&args.endpoint)?
            .with_timeout(SWEEP_TIMEOUT)
            .blocking_call(
                "POST",
                "/api/sweep",
                Some(&json!({ "all": args.all, "dry_run": args.dry_run })),
            )
    };
    match run() {
        Ok(report) if args.json => {
            print_json(out, &report);
            0
        }
        Ok(report) => {
            print_report(out, &report);
            0
        }
        Err(message) => fail(err, &message),
    }
}

fn num(value: &Value, key: &str) -> u64 {
    value[key].as_u64().unwrap_or(0)
}

pub(crate) fn disk_line(disk: &Value) -> String {
    let at = disk["mount"]
        .as_str()
        .unwrap_or_else(|| str_field(disk, "path"));
    format!(
        "{at}: {:.0}% used, {} free of {}",
        disk["used_pct"].as_f64().unwrap_or(0.0),
        human_bytes(num(disk, "free_bytes")),
        human_bytes(num(disk, "total_bytes")),
    )
}

fn print_report(out: &mut dyn Write, report: &Value) {
    let list = |key: &str| report[key].as_array().map_or(&[][..], Vec::as_slice);
    for disk in list("disks") {
        let _ = writeln!(out, "disk {}", disk_line(disk));
    }
    let dry = report["dry_run"] == true;
    let candidates = list("candidates");
    if candidates.is_empty() {
        let _ = writeln!(out, "no candidates");
    } else {
        let _ = writeln!(out, "candidates (oldest first):");
    }
    for c in candidates {
        let mark = match (c["delete"] == true, dry) {
            (true, true) => "would delete",
            (true, false) => "picked",
            (false, _) => "left",
        };
        let _ = writeln!(
            out,
            "  {mark:<12} {}  {}, {} {}, untouched since {}",
            str_field(c, "target"),
            human_bytes(num(c, "bytes")),
            str_field(c, "kind"),
            str_field(c, "why"),
            str_field(c, "newest"),
        );
    }
    let kept = list("kept");
    if !kept.is_empty() {
        let _ = writeln!(out, "kept:");
    }
    for k in kept {
        let _ = writeln!(
            out,
            "  {}  {}: {}",
            str_field(k, "path"),
            str_field(k, "reason"),
            str_field(k, "detail")
        );
    }
    for (key, label) in [
        ("skipped", "kept by the check before deleting"),
        ("failed", "failed"),
    ] {
        for k in list(key) {
            let _ = writeln!(
                out,
                "{label}: {}  {}: {}",
                str_field(k, "path"),
                str_field(k, "reason"),
                str_field(k, "detail")
            );
        }
    }
    for d in list("deleted") {
        let _ = writeln!(
            out,
            "deleted {}  {} ({} {})",
            str_field(d, "target"),
            human_bytes(num(d, "bytes")),
            str_field(d, "kind"),
            str_field(d, "why"),
        );
    }
    for e in list("errors") {
        let _ = writeln!(out, "not looked at: {}", e.as_str().unwrap_or(""));
    }
    let opaque = num(report, "opaque_processes");
    if opaque > 0 {
        let _ = writeln!(
            out,
            "{opaque} processes not inspectable here were checked by command line and mounts"
        );
    }
    if print_worktrees(out, &report["worktrees"], dry).is_err() {
        return;
    }
    let picked: Vec<&Value> = candidates.iter().filter(|c| c["delete"] == true).collect();
    let mut by: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();
    let summary = if dry {
        for c in &picked {
            *by.entry(str_field(c, "kind").to_owned()).or_default() += num(c, "bytes");
        }
        format!(
            "would delete {} of {} dirs, {}",
            picked.len(),
            candidates.len(),
            human_bytes(picked.iter().map(|c| num(c, "bytes")).sum())
        )
    } else {
        if let Some(map) = report["reclaimed_by"].as_object() {
            for (kind, bytes) in map {
                by.insert(kind.clone(), bytes.as_u64().unwrap_or(0));
            }
        }
        format!(
            "deleted {} dirs, {}",
            list("deleted").len(),
            human_bytes(num(report, "reclaimed_bytes"))
        )
    };
    let _ = writeln!(out, "{summary}");
    for (kind, bytes) in &by {
        let _ = writeln!(out, "  {kind}: {}", human_bytes(*bytes));
    }
    if report["short"] == true {
        let _ = writeln!(
            out,
            "a disk stays past the high watermark: nothing more is eligible"
        );
    }
}

fn print_worktrees(out: &mut dyn Write, reap: &Value, dry: bool) -> std::io::Result<()> {
    let list = |key: &str| reap[key].as_array().map_or(&[][..], Vec::as_slice);
    let candidates = list("candidates");
    let kept = list("kept");
    if candidates.is_empty()
        && kept.is_empty()
        && list("forgotten").is_empty()
        && list("errors").is_empty()
    {
        return Ok(());
    }
    writeln!(
        out,
        "worktrees (removed when clean, merged, unused and idle {}):",
        str_field(reap, "idle")
    )?;
    for c in candidates {
        writeln!(
            out,
            "  {:<12} {}  branch {} merged into {} ({}), untouched since {}",
            if dry { "would remove" } else { "picked" },
            str_field(c, "path"),
            str_field(c, "branch"),
            str_field(c, "base"),
            str_field(&c["merged"], "state"),
            str_field(c, "newest"),
        )?;
    }
    for k in kept {
        writeln!(
            out,
            "  {:<12} {}  {}: {}",
            "kept",
            str_field(k, "path"),
            str_field(k, "reason"),
            str_field(k, "detail")
        )?;
    }
    for k in list("skipped") {
        writeln!(
            out,
            "kept by the check before removing: {}  {}: {}",
            str_field(k, "path"),
            str_field(k, "reason"),
            str_field(k, "detail")
        )?;
    }
    for r in list("removed") {
        writeln!(
            out,
            "removed worktree {}: {}",
            str_field(r, "path"),
            str_field(r, "detail")
        )?;
    }
    for f in list("forgotten") {
        writeln!(
            out,
            "{} change {}: {} is gone",
            if dry { "would forget" } else { "forgot" },
            str_field(f, "change"),
            str_field(f, "path")
        )?;
    }
    for e in list("errors") {
        writeln!(out, "not looked at: {}", e.as_str().unwrap_or(""))?;
    }
    writeln!(
        out,
        "{}",
        if dry {
            format!(
                "would remove {} of {} worktrees",
                candidates.len(),
                candidates.len() + kept.len()
            )
        } else {
            format!("removed {} worktrees", list("removed").len())
        }
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::print_worktrees;
    use serde_json::json;

    fn printed(reap: &serde_json::Value) -> String {
        let mut out = Vec::new();
        print_worktrees(&mut out, reap, true).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn reap_errors_print_even_when_no_worktree_was_looked_at() {
        let said = printed(&json!({
            "idle": "1d",
            "candidates": [],
            "kept": [],
            "removed": [],
            "skipped": [],
            "forgotten": [],
            "errors": ["/w/repo: git worktree list failed"],
        }));
        assert!(
            said.contains("not looked at: /w/repo: git worktree list failed"),
            "{said}"
        );
        let quiet = printed(&json!({"idle": "1d", "errors": []}));
        assert!(quiet.is_empty(), "{quiet}");
    }
}
