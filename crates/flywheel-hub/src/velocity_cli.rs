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
    print_spend(out, page);
    print_scorecard(out, page);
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
        "\n{:<12} {:>8} {:>8} {:>6} {:>7} {:>10} {:>9}",
        "week of", "landings", "features", "fixes", "escaped", "within-24h", "verifying"
    );
    for week in page["weeks"].as_array().map_or(&[][..], Vec::as_slice) {
        let flags: Vec<&str> = [("partial", "partial"), ("maturing", "maturing")]
            .into_iter()
            .filter(|(key, _)| week[*key].as_bool() == Some(true))
            .map(|(_, label)| label)
            .collect();
        let _ = writeln!(
            out,
            "{:<12} {:>8} {:>8} {:>6} {:>7} {:>10} {:>9}{}",
            str_field(week, "start"),
            num(week, "landings"),
            num(week, "features"),
            num(week, "fixes"),
            num(week, "escaped"),
            num(week, "within_24h"),
            share(&week["verify_usd"], &week["spend_usd"]),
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

fn share(part: &Value, whole: &Value) -> String {
    match (part.as_f64(), whole.as_f64()) {
        (Some(part), Some(whole)) if whole > 0.0 => format!("{}%", (part * 100.0 / whole) as u64),
        _ => "-".to_owned(),
    }
}

fn print_spend(out: &mut dyn Write, page: &Value) {
    let spend = &page["spend"];
    if !spend.is_object() {
        return;
    }
    let reviewers = num(spend, "reviewer_sessions");
    let _ = writeln!(
        out,
        "verifying spend: {} ({} of {} since {}; {} sessions, {reviewers} reviewing)\n  {}",
        share(&spend["verifying_usd"], &spend["total_usd"]),
        crate::util::dollars(spend["verifying_usd"].as_f64().unwrap_or(0.0)),
        crate::util::dollars(spend["total_usd"].as_f64().unwrap_or(0.0)),
        str_field(spend, "from"),
        num(spend, "sessions"),
        str_field(spend, "rule")
    );
}

fn figure(value: &Value) -> String {
    match value.as_f64() {
        Some(v) if v.fract() == 0.0 => format!("{:.0}", v + 0.0),
        Some(v) => format!("{v:.1}"),
        None => "-".to_owned(),
    }
}

fn print_scorecard(out: &mut dyn Write, page: &Value) {
    let card = &page["scorecard"];
    let rows = card["rows"].as_array().map_or(&[][..], Vec::as_slice);
    if rows.is_empty() {
        return;
    }
    let regressed = num(card, "regressed");
    let _ = writeln!(
        out,
        "scorecard: last {} days vs the {} before, {regressed} regressed (no verdict under n={})",
        num(card, "days"),
        num(card, "days"),
        crate::velocity_perf::MIN_SAMPLE
    );
    let _ = writeln!(
        out,
        "  {:<22} {:>11} {:>11} {:>6}",
        "", "now", "before", "change"
    );
    for row in rows {
        let unit = str_field(row, "unit");
        let label = if unit.is_empty() {
            str_field(row, "label").to_owned()
        } else {
            format!("{} ({unit})", str_field(row, "label"))
        };
        let change = row["change"].as_f64().map_or_else(String::new, |c| {
            format!("{:+}%", (c * 100.0).round() as i64)
        });
        let verdict = match str_field(row, "verdict") {
            "regressed" => "  REGRESSED",
            "improved" => "  improved",
            _ => "",
        };
        let cell = |value: &str, n: &str| match (row[value].is_number(), row[n].as_u64()) {
            (true, Some(n)) => format!("{} n={n}", figure(&row[value])),
            _ => figure(&row[value]),
        };
        let line = format!(
            "  {label:<22} {:>11} {:>11} {change:>6}{verdict}",
            cell("now", "n_now"),
            cell("before", "n_before")
        );
        let _ = writeln!(out, "{}", line.trim_end());
    }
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
    fn text_shows_the_verifying_share_and_marks_regressions() {
        let page = serde_json::json!({"repo": "/r", "branch": "main", "days": 30, "since": "2026-11-15",
            "landings": 3, "features": 1, "fixes": 0, "reverts": 0,
            "matured": {"features": 0, "escaped": 0, "within_24h": 0},
            "weeks": [
                {"start": "2026-11-09", "landings": 1, "features": 1, "fixes": 0, "escaped": 0, "within_24h": 0, "spend_usd": null, "verify_usd": null},
                {"start": "2026-11-16", "landings": 2, "features": 0, "fixes": 0, "escaped": 0, "within_24h": 0, "spend_usd": 40.0, "verify_usd": 10.0}],
            "reworked": [],
            "spend": {"from": "2026-11-16", "total_usd": 1250.4, "verifying_usd": 12.5, "reviewer_sessions": 1, "sessions": 9, "rule": "verifying = R"},
            "scorecard": {"days": 7, "regressed": 1, "rows": [
                {"key": "gate", "label": "gate median", "unit": "min", "better": "lower", "now": 9.5, "before": 7.0, "n_now": 4, "n_before": 3, "change": 0.357, "verdict": "regressed"},
                {"key": "landings", "label": "landings", "unit": "", "better": "higher", "now": 4.0, "before": 2.0, "n_now": null, "n_before": null, "change": 1.0, "verdict": "improved"},
                {"key": "escaped", "label": "escaped fixes", "unit": "", "better": "lower", "now": null, "before": null, "n_now": null, "n_before": null, "change": null, "verdict": null},
                {"key": "gate_wait", "label": "wait median", "unit": "s", "better": "lower", "now": null, "before": 3.0, "n_now": 0, "n_before": 1, "change": null, "verdict": null},
                {"key": "cost_per_landing", "label": "cost/landing", "unit": "$", "better": "lower", "now": -0.0, "before": null, "n_now": 1, "n_before": 0, "change": null, "verdict": null}]}});
        let mut out = Vec::new();
        print_velocity(&mut out, &page);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("verifying spend: 0% ($12.50 of $1250 since 2026-11-16; 9 sessions, 1 reviewing)\n  verifying = R\n"),
            "{text}"
        );
        assert!(
            text.contains(
                "scorecard: last 7 days vs the 7 before, 1 regressed (no verdict under n=3)\n"
            ),
            "{text}"
        );
        assert!(
            text.contains("  gate median (min)          9.5 n=4       7 n=3   +36%  REGRESSED\n"),
            "{text}"
        );
        assert!(
            text.contains("  landings                         4           2  +100%  improved\n"),
            "{text}"
        );
        assert!(
            text.contains("  escaped fixes                    -           -\n"),
            "{text}"
        );
        assert!(
            text.contains("  wait median (s)                  -       3 n=1\n"),
            "{text}"
        );
        assert!(
            text.contains("  cost/landing ($)             0 n=1           -\n"),
            "{text}"
        );
        assert!(!text.contains("n=0") && !text.contains(" -0"), "{text}");
        assert!(
            text.contains("2026-11-09          1        1      0       0          0         -"),
            "{text}"
        );
        assert!(
            text.contains("2026-11-16          2        0      0       0          0       25%"),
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
