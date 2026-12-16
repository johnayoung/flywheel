use crate::endpoint::{Endpoint, EndpointArgs};
use crate::lifecycle::human_duration;
use crate::util::{fail, list, print_json, str_field};
use serde_json::{Value, json};
use std::io::Write;

#[derive(Debug, clap::Args)]
pub(crate) struct RulingsArgs {
    /// Only rulings no check enforces (no link, and not left to judgment).
    #[arg(long)]
    unenforced: bool,
    /// Only one session's (id, unique id prefix, or name).
    #[arg(long, value_name = "NAME")]
    session: Option<String>,
    /// Print JSON instead of text.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    endpoint: EndpointArgs,
}

pub(crate) fn is_unenforced(ruling: &Value) -> bool {
    ruling.get("enforced_by").is_none_or(Value::is_null)
}

pub(crate) fn counts(sessions: &[Value]) -> (usize, usize) {
    sessions
        .iter()
        .flat_map(|s| list(s, "rulings"))
        .fold((0, 0), |(held, open), r| {
            (held + 1, open + usize::from(is_unenforced(r)))
        })
}

fn pick<'a>(sessions: &'a [Value], which: &str) -> Result<&'a Value, String> {
    if let Some(exact) = sessions
        .iter()
        .find(|s| str_field(s, "id") == which || str_field(s, "name") == which)
    {
        return Ok(exact);
    }
    let prefixed: Vec<&Value> = sessions
        .iter()
        .filter(|s| str_field(s, "id").starts_with(which))
        .collect();
    match prefixed.as_slice() {
        [one] => Ok(one),
        [] => Err(format!(
            "no session has id or name {which:?} (fw hub ls lists them)"
        )),
        _ => Err(format!("{which:?} names more than one session")),
    }
}

fn enforcement(ruling: &Value) -> String {
    match ruling.get("enforced_by").filter(|e| !e.is_null()) {
        None => "unenforced".to_owned(),
        Some(link) => {
            let kind = str_field(link, "kind");
            match link.get("pointer").and_then(Value::as_str) {
                Some(pointer) => format!("{kind}: {pointer}"),
                None => kind.to_owned(),
            }
        }
    }
}

fn age(ruling: &Value, now: chrono::DateTime<chrono::Utc>) -> String {
    chrono::DateTime::parse_from_rfc3339(str_field(ruling, "at")).map_or_else(
        |_| "?".to_owned(),
        |at| human_duration((now - at.with_timezone(&chrono::Utc)).num_seconds()),
    )
}

fn clip(text: &str, max: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    crate::holds::cap(&line, max)
}

fn report(sessions: &[Value], unenforced_only: bool, now: chrono::DateTime<chrono::Utc>) -> Value {
    let mut rows = Vec::new();
    for session in sessions {
        for ruling in list(session, "rulings") {
            if unenforced_only && !is_unenforced(ruling) {
                continue;
            }
            let mut row = ruling.clone();
            row["session"] = session["id"].clone();
            row["session_name"] = session["name"].clone();
            row["unenforced"] = json!(is_unenforced(ruling));
            row["age"] = json!(age(ruling, now));
            rows.push(row);
        }
    }
    let (held, open) = counts(sessions);
    json!({ "rulings": rows, "held": held, "unenforced": open })
}

fn print_report(out: &mut dyn Write, found: &Value) {
    let rows = list(found, "rulings");
    let held = found["held"].as_u64().unwrap_or(0);
    let open = found["unenforced"].as_u64().unwrap_or(0);
    if held == 0 {
        let _ = writeln!(out, "No rulings held.");
        return;
    }
    for row in rows {
        let who = Some(str_field(row, "session_name"))
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| str_field(row, "session"));
        let topic = Some(str_field(row, "topic"))
            .filter(|t| !t.is_empty())
            .unwrap_or("-");
        let _ = writeln!(
            out,
            "{who}  {}  {topic}  {}  {}  \"{}\"",
            str_field(row, "id"),
            enforcement(row),
            str_field(row, "age"),
            clip(str_field(row, "text"), 100),
        );
    }
    let _ = writeln!(out, "{held} rulings, {open} unenforced");
}

pub(crate) fn rulings(args: &RulingsArgs, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let mut run = || -> Result<(), String> {
        let conn = Endpoint::resolve(&args.endpoint)?;
        let all = conn.blocking_sessions()?;
        let scope = match &args.session {
            Some(which) => vec![pick(&all, which)?.clone()],
            None => all,
        };
        let found = report(&scope, args.unenforced, chrono::Utc::now());
        if args.json {
            print_json(out, &found);
        } else {
            print_report(out, &found);
        }
        Ok(())
    };
    match run() {
        Ok(()) => 0,
        Err(message) => fail(err, &message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sessions() -> Vec<Value> {
        vec![
            json!({"id": "a1b2", "name": "lead", "rulings": [
                {"id": "r1", "topic": "build", "text": "no target dir", "by": "lead",
                 "at": "2026-12-16T10:00:00Z",
                 "enforced_by": {"kind": "hook", "pointer": "scripts/guard.sh"}},
                {"id": "r2", "text": "recommend and proceed", "by": "lead",
                 "at": "2026-12-16T11:00:00Z", "enforced_by": {"kind": "judgment"}},
                {"id": "r3", "text": "no  trailers\nplease", "by": "lead",
                 "at": "2026-12-16T11:30:00Z"}]}),
            json!({"id": "c3d4", "name": "shell"}),
        ]
    }

    fn now() -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339("2026-12-16T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc)
    }

    #[test]
    fn judgment_is_not_debt_and_a_missing_link_is() {
        assert_eq!(counts(&sessions()), (3, 1));
        let found = report(&sessions(), true, now());
        let ids: Vec<&str> = list(&found, "rulings")
            .iter()
            .map(|r| str_field(r, "id"))
            .collect();
        assert_eq!(ids, ["r3"]);
        assert_eq!(
            (found["held"].clone(), found["unenforced"].clone()),
            (json!(3), json!(1))
        );
    }

    #[test]
    fn each_ruling_is_one_line_with_a_count_footer() {
        let mut out = Vec::new();
        print_report(&mut out, &report(&sessions(), false, now()));
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines,
            [
                "lead  r1  build  hook: scripts/guard.sh  2h 0m  \"no target dir\"",
                "lead  r2  -  judgment  1h 0m  \"recommend and proceed\"",
                "lead  r3  -  unenforced  30m 0s  \"no trailers please\"",
                "3 rulings, 1 unenforced",
            ]
        );
        let mut out = Vec::new();
        print_report(&mut out, &report(&sessions()[1..], false, now()));
        assert_eq!(String::from_utf8(out).unwrap(), "No rulings held.\n");
    }

    #[test]
    fn a_session_is_picked_by_id_prefix_or_name() {
        let all = sessions();
        assert_eq!(str_field(pick(&all, "shell").unwrap(), "id"), "c3d4");
        assert_eq!(str_field(pick(&all, "a1").unwrap(), "name"), "lead");
        assert!(pick(&all, "zz").is_err());
    }
}
