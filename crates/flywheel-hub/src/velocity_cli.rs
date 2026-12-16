use crate::endpoint::{Endpoint, EndpointArgs};
use crate::map_cli::{here, holding};
use crate::script::{query_escape, resolve};
use crate::util::{fail, print_json, str_field};
use serde_json::Value;
use std::io::Write;

#[derive(Debug, clap::Args)]
pub(crate) struct VelocityArgs {
    /// The workspace (id, unique id prefix, or name). Default: the one
    /// with a folder holding the current directory.
    #[arg(long, value_name = "W")]
    workspace: Option<String>,
    /// Which of its folders (0-based). Default: the one holding the
    /// current directory, else the first.
    #[arg(long, value_name = "N")]
    folder: Option<usize>,
    /// The last N days (at most 90).
    #[arg(long, value_name = "N", default_value_t = crate::velocity::DEFAULT_DAYS,
          value_parser = clap::value_parser!(u32).range(1..=i64::from(crate::velocity::MAX_DAYS)))]
    days: u32,
    /// Print JSON instead of text.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    endpoint: EndpointArgs,
}

pub(crate) fn velocity(args: &VelocityArgs, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let run = || -> Result<Value, String> {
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
        conn.blocking_call(
            "GET",
            &format!(
                "/api/velocity?workspace={}&folder={folder}&days={}",
                query_escape(&id),
                args.days
            ),
            None,
        )
    };
    match run() {
        Ok(page) if args.json => {
            print_json(out, &page);
            0
        }
        Ok(page) => {
            print_velocity(out, &page);
            0
        }
        Err(message) => fail(err, &message),
    }
}

fn num(value: &Value, key: &str) -> u64 {
    value[key].as_u64().unwrap_or(0)
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(10)]
}

pub(crate) fn print_velocity(out: &mut dyn Write, page: &Value) {
    let _ = writeln!(
        out,
        "{} on {} at {}: the last {} days (since {})",
        str_field(page, "repo"),
        str_field(page, "branch"),
        str_field(page, "tip"),
        num(page, "days"),
        str_field(page, "since")
    );
    let reverts = num(page, "reverts");
    let _ = writeln!(
        out,
        "shipping: {} landings, {} features, {} fixes{}",
        num(page, "landings"),
        num(page, "features"),
        num(page, "fixes"),
        if reverts > 0 {
            format!(
                " ({reverts} {} among them)",
                if reverts == 1 { "revert" } else { "reverts" }
            )
        } else {
            String::new()
        }
    );
    print_rules(out, page);
    if num(page, "features") == 0 && num(page, "fixes") == 0 {
        let _ = writeln!(out, "no feat:/fix: commits in window");
        return;
    }
    let matured = &page["matured"];
    let _ = writeln!(
        out,
        "staying in: escaped {} of {} matured features (a fix touched them more than 24h after landing); fixed within 24h only: {}",
        num(matured, "escaped"),
        num(matured, "features"),
        num(matured, "within_24h")
    );
    let _ = writeln!(
        out,
        "\n{:<12} {:>8} {:>8} {:>6} {:>7} {:>10}",
        "week of", "landings", "features", "fixes", "escaped", "within-24h"
    );
    for week in page["weeks"].as_array().map_or(&[][..], Vec::as_slice) {
        let flags: Vec<&str> = [("partial", "partial"), ("maturing", "maturing")]
            .into_iter()
            .filter(|(key, _)| week[*key].as_bool() == Some(true))
            .map(|(_, label)| label)
            .collect();
        let _ = writeln!(
            out,
            "{:<12} {:>8} {:>8} {:>6} {:>7} {:>10}{}",
            str_field(week, "start"),
            num(week, "landings"),
            num(week, "features"),
            num(week, "fixes"),
            num(week, "escaped"),
            num(week, "within_24h"),
            if flags.is_empty() {
                String::new()
            } else {
                format!("  {}", flags.join(", "))
            }
        );
    }
    let reworked = page["reworked"].as_array().map_or(&[][..], Vec::as_slice);
    if !reworked.is_empty() {
        let _ = writeln!(out, "\nreworked features:");
    }
    for feature in reworked {
        let _ = writeln!(
            out,
            "  {} {}{}",
            short(str_field(feature, "sha")),
            str_field(feature, "subject"),
            if feature["escaped"].as_bool() == Some(true) {
                "  [escaped]"
            } else {
                ""
            }
        );
        for fix in feature["fixes"].as_array().map_or(&[][..], Vec::as_slice) {
            let _ = writeln!(
                out,
                "      {} +{}h {:>4} lines{}  {}",
                short(str_field(fix, "sha")),
                num(fix, "lag_hours"),
                num(fix, "lines"),
                if fix["revert"].as_bool() == Some(true) {
                    " revert"
                } else {
                    ""
                },
                str_field(fix, "subject")
            );
        }
    }
    let _ = writeln!(
        out,
        "\nA fix reworks a feature when it changes or deletes 3+ of its non-.md lines within 14 days (pure insertions are not traced); a revert counts for the commit it names. Matured: landed 14+ days ago."
    );
}

fn print_rules(out: &mut dyn Write, page: &Value) {
    let rules = &page["rules"];
    let now = num(rules, "now");
    let steps = rules["steps"].as_array().map_or(&[][..], Vec::as_slice);
    let _ = writeln!(
        out,
        "enforced rules: {now} rulings linked to a hook, lint, test, or structure check, {} since {}",
        if steps.is_empty() {
            "none new".to_owned()
        } else {
            format!("{:+}", now as i64 - num(rules, "before") as i64)
        },
        str_field(page, "since")
    );
    for step in steps {
        let retired = num(step, "retired");
        let _ = writeln!(
            out,
            "  {}  +{:<3} {}{}",
            str_field(step, "date"),
            num(step, "added"),
            num(step, "total"),
            if retired > 0 {
                format!("  ({retired} retired)")
            } else {
                String::new()
            }
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_names_the_counts_and_each_fix() {
        let page = serde_json::json!({
            "repo": "/r", "branch": "origin/main", "tip": "36eb93eb", "days": 30, "since": "2026-11-15",
            "landings": 9, "features": 3, "fixes": 2, "reverts": 1,
            "matured": {"features": 2, "escaped": 1, "within_24h": 1},
            "weeks": [{"start": "2026-11-09", "landings": 9, "features": 3, "fixes": 2, "escaped": 1, "within_24h": 1, "maturing": true, "partial": true}],
            "reworked": [{"sha": "abcdef1234567", "subject": "feat: a", "landed_at": 1, "escaped": true,
                "fixes": [{"sha": "1234567890abc", "subject": "fix: b", "lag_hours": 30, "lines": 4, "revert": false}]}],
        });
        let mut out = Vec::new();
        print_velocity(&mut out, &page);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("escaped 1 of 2 matured"), "{text}");
        assert!(text.contains("2026-11-09"));
        assert!(text.contains("on origin/main at 36eb93eb"), "{text}");
        assert!(text.contains("partial, maturing"));
        assert!(text.contains("1234567890 +30h"));
        assert!(text.contains("[escaped]"));
        assert!(
            text.contains("enforced rules: 0 rulings linked to a hook, lint, test, or structure check, none new since 2026-11-15"),
            "{text}"
        );
    }

    #[test]
    fn text_draws_the_enforced_rule_staircase() {
        let page = serde_json::json!({"repo": "/r", "branch": "main", "days": 30, "since": "2026-11-15",
            "landings": 0, "features": 0, "fixes": 0, "reverts": 0,
            "rules": {"before": 7, "now": 17, "steps": [
                {"date": "2026-11-20", "added": 4, "total": 11},
                {"date": "2026-12-01", "added": 6, "retired": 0, "total": 17}]}});
        let mut out = Vec::new();
        print_velocity(&mut out, &page);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("enforced rules: 17 rulings linked to a hook, lint, test, or structure check, +10 since 2026-11-15\n  2026-11-20  +4   11\n  2026-12-01  +6   17\n"), "{text}");
        assert!(text.contains("no feat:/fix: commits in window"), "{text}");
    }

    #[test]
    fn text_shows_retired_rules_stepping_down() {
        let page = serde_json::json!({"repo": "/r", "branch": "main", "days": 30, "since": "2026-11-15",
            "landings": 0, "features": 0, "fixes": 0, "reverts": 0,
            "rules": {"before": 3, "now": 2, "steps": [
                {"date": "2026-11-20", "added": 0, "retired": 1, "total": 2}]}});
        let mut out = Vec::new();
        print_velocity(&mut out, &page);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains(
                "structure check, -1 since 2026-11-15\n  2026-11-20  +0   2  (1 retired)\n"
            ),
            "{text}"
        );
    }

    #[test]
    fn text_says_when_nothing_is_conventional() {
        let page = serde_json::json!({"repo": "/r", "branch": "main", "days": 30, "since": "x",
            "landings": 4, "features": 0, "fixes": 0, "reverts": 0});
        let mut out = Vec::new();
        print_velocity(&mut out, &page);
        assert!(
            String::from_utf8(out)
                .unwrap()
                .contains("no feat:/fix: commits in window")
        );
    }
}
