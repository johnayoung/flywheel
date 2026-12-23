use crate::endpoint::{Endpoint, EndpointArgs};
use crate::script::{find_session, query_escape};
use crate::util::{dollars, dollars_or_estimate, fail, print_json, str_field};
use serde_json::Value;
use std::io::Write;

#[derive(Debug, clap::Args)]
pub(crate) struct FleetArgs {
    /// One session in full (id, unique id prefix, or name): its plan and
    /// its turns with their subagents. Default: the board.
    session: Option<String>,
    /// Only sessions in this status (blocked, asking, failed, working,
    /// done, idle, ended); repeatable.
    #[arg(long, value_name = "STATUS")]
    status: Vec<String>,
    /// Only sessions whose labels hold KEY or KEY=V1|V2; repeatable (all
    /// must hold). A collector filters every hub's sessions.
    #[arg(long = "label", value_name = "KEY[=VALUE]", conflicts_with = "lanes")]
    labels: Vec<String>,
    /// Only sessions with an event in the last N hours (0: any age).
    #[arg(long, value_name = "N", default_value_t = 24)]
    hours: u32,
    /// Only the sessions of the hub with this id (`local`: the hub asked;
    /// a collector lists every hub that reports to it). With SESSION: the
    /// hub that owns it, SESSION then being its id there.
    #[arg(long, value_name = "HUB_ID")]
    host: Option<String>,
    /// The most sessions listed.
    #[arg(long, value_name = "N", default_value_t = 200)]
    limit: u32,
    /// Only the captured runs of one batch (the KEY the board shows:
    /// `batch:LABEL`, `under:SESSION`, or `outside`).
    #[arg(long, value_name = "KEY", conflicts_with = "all")]
    batch: Option<String>,
    /// List captured runs one by one instead of counted in their batches.
    #[arg(long)]
    all: bool,
    /// With SESSION: its newest N turns (default 10), each as where its
    /// time went, the files and commands it touched, cost, and ending.
    #[arg(long, value_name = "N", num_args = 0..=1, default_missing_value = "10",
          requires = "session", conflicts_with_all = ["status", "batch", "all", "lanes"])]
    turns: Option<u32>,
    /// The fleet in lanes: needs you, moving, waiting on time, finished
    /// (nobody has looked since), idle; each grouped by project.
    #[arg(long, conflicts_with_all = ["session", "status", "batch", "all", "limit"])]
    lanes: bool,
    /// This hub's agent sessions by workstream: each lead with everyone
    /// under it, where it stands (states, commits, reviews), and cost.
    #[arg(long, conflicts_with_all = ["session", "status", "batch", "all", "limit", "lanes"])]
    work: bool,
    /// Print JSON instead of text.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    endpoint: EndpointArgs,
}

pub(crate) fn fleet(args: &FleetArgs, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    match run(args, out) {
        Ok(()) => 0,
        Err(message) => fail(err, &message),
    }
}

fn run(args: &FleetArgs, out: &mut dyn Write) -> Result<(), String> {
    let conn = Endpoint::resolve(&args.endpoint)?;
    let host = args
        .host
        .as_deref()
        .map(|h| format!("host={}", query_escape(h)));
    if let Some(query) = &args.session {
        let id = match &host {
            Some(_) => query.clone(),
            None => find_session(&conn, query)?.0,
        };
        if let Some(limit) = args.turns {
            let mut params = vec![format!("limit={limit}")];
            params.extend(host);
            let found = conn.blocking_call(
                "GET",
                &format!(
                    "/api/telemetry/sessions/{}/turns?{}",
                    query_escape(&id),
                    params.join("&")
                ),
                None,
            )?;
            if args.json {
                print_json(out, &found);
            } else {
                print_turns(out, &found);
            }
            return Ok(());
        }
        let path = format!(
            "/api/telemetry/sessions/{}{}",
            query_escape(&id),
            host.map(|h| format!("?{h}")).unwrap_or_default()
        );
        let found = conn.blocking_call("GET", &path, None)?;
        if args.json {
            print_json(out, &found);
        } else {
            print_session(out, &found);
        }
        return Ok(());
    }
    if args.work {
        let view = conn.blocking_call("GET", "/api/workstreams", None)?;
        if args.json {
            print_json(out, &view);
        } else {
            print_work(out, &view);
        }
        return Ok(());
    }
    if args.lanes {
        let mut params = vec![format!("hours={}", args.hours)];
        params.extend(host);
        let view = conn.blocking_call(
            "GET",
            &format!("/api/telemetry/lanes?{}", params.join("&")),
            None,
        )?;
        if args.json {
            print_json(out, &view);
        } else {
            print_lanes(out, &view);
        }
        return Ok(());
    }
    let mut params = vec![
        format!("hours={}", args.hours),
        format!("limit={}", args.limit),
    ];
    if !args.status.is_empty() {
        params.push(format!("status={}", query_escape(&args.status.join(","))));
    }
    if !args.labels.is_empty() {
        let terms = crate::labels::parse_terms(&args.labels).map_err(|e| e.to_string())?;
        params.push(format!(
            "label={}",
            query_escape(&crate::labels::query_value(&terms))
        ));
    }
    match &args.batch {
        Some(batch) => params.push(format!("batch={}", query_escape(batch))),
        None if !args.all => params.push("rollup=1".to_owned()),
        None => {}
    }
    params.extend(host);
    let page = conn.blocking_call(
        "GET",
        &format!("/api/telemetry/fleet?{}", params.join("&")),
        None,
    )?;
    if args.json {
        print_json(out, &page);
    } else {
        print_board(out, &page);
    }
    Ok(())
}

fn shown(text: &str, max: usize) -> String {
    let clean: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if clean.chars().count() <= max {
        return clean;
    }
    let mut cut: String = clean.chars().take(max.saturating_sub(1)).collect();
    cut.push('\u{2026}');
    cut
}

fn span(ms: i64) -> String {
    let seconds = (ms / 1000).max(0);
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m", seconds / 60),
        3600..86_400 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86_400),
    }
}

fn progress(session: &Value) -> String {
    let plan = &session["plan"];
    if plan.is_object() {
        let current = plan["current"].as_str().unwrap_or_default();
        return format!("{}/{} {current}", plan["done"], plan["total"])
            .trim_end()
            .to_owned();
    }
    let mut parts = Vec::new();
    let calls = session["turn_tools"].as_u64().unwrap_or(0);
    if calls > 0 {
        parts.push(format!("{calls} calls"));
    }
    let subagents = session["subagents_total"].as_u64().unwrap_or(0);
    if subagents > 0 {
        parts.push(format!(
            "{}/{subagents} subagents running",
            session["subagents_active"].as_u64().unwrap_or(0)
        ));
    }
    parts.join(", ")
}

fn status(session: &Value, now: i64) -> String {
    let word = str_field(session, "status");
    let since = session["since"].as_i64().unwrap_or(now);
    match session["blocked_on"]
        .as_str()
        .or_else(|| session["ask"]["kind"].as_str())
    {
        Some(on) => format!("{word} {} ({on})", span(now - since)),
        None => format!("{word} {}", span(now - since)),
    }
}

fn context(session: &Value) -> String {
    match session["context"]["pct"].as_f64() {
        Some(pct) if session["context"]["exact"] == false => format!("~{pct:.0}%"),
        Some(pct) => format!("{pct:.0}%"),
        None => "-".to_owned(),
    }
}

fn estimated(session: &Value) -> bool {
    session["usage"]["cost_estimated"] == true
}

fn cost(session: &Value) -> String {
    session["usage"]["cost_usd"].as_f64().map_or_else(
        || "-".to_owned(),
        |usd| dollars_or_estimate(usd, estimated(session)),
    )
}

fn print_board(out: &mut dyn Write, page: &Value) {
    let now = page["now"].as_i64().unwrap_or(0);
    let own = str_field(page, "host");
    let sessions = page["sessions"].as_array().map_or(&[][..], Vec::as_slice);
    let batches = page["batches"].as_array().map_or(&[][..], Vec::as_slice);
    if sessions.is_empty() && batches.is_empty() {
        let _ = writeln!(out, "no agent session has reported");
        return;
    }
    let counts: Vec<String> = page["counts"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| format!("{} {}", c["sessions"], str_field(c, "status")))
        .collect();
    let spent: f64 = page["counts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["cost_usd"].as_f64())
        .sum();
    let hosts = page["hosts"].as_u64().unwrap_or(1);
    let runs: u64 = batches.iter().filter_map(|b| b["sessions"].as_u64()).sum();
    let _ = writeln!(
        out,
        "{} sessions{} ({}), {}{}",
        page["total"],
        if runs > 0 {
            format!(" + {runs} captured")
        } else {
            String::new()
        },
        counts.join(", "),
        dollars_or_estimate(spent, sessions.iter().any(estimated)),
        if hosts > 1 {
            format!(", {hosts} hubs")
        } else {
            String::new()
        }
    );
    let _ = writeln!(
        out,
        "{:<26} {:<24} {:>5} {:>8}  {:<34} NOW",
        "STATUS", "SESSION", "CTX", "COST", "PROGRESS"
    );
    for session in sessions {
        let host = str_field(session, "host");
        let mut name = session["label"]
            .as_str()
            .map_or_else(|| str_field(session, "session").to_owned(), str::to_owned);
        if host != own {
            name = format!("{name}@{}", &host[..host.len().min(8)]);
        }
        let doing = match session["tool"]["name"].as_str() {
            _ if session["ask"]["text"].is_string() => {
                str_field(&session["ask"], "text").to_owned()
            }
            Some(tool) => match session["tool"]["summary"].as_str() {
                Some(summary) => format!("{tool}: {summary}"),
                None => tool.to_owned(),
            },
            None => session["turn_title"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        };
        let _ = writeln!(
            out,
            "{:<26} {:<24} {:>5} {:>8}  {:<34} {}",
            shown(&status(session, now), 26),
            shown(&name, 24),
            context(session),
            cost(session),
            shown(&progress(session), 34),
            shown(&doing, 60)
        );
    }
    let listed = sessions.len() as u64;
    let total = page["total"].as_u64().unwrap_or(listed);
    if total > listed {
        let _ = writeln!(out, "... and {} more (--limit)", total - listed);
    }
    print_batches(out, batches, sessions, now);
}

fn batch_name(batch: &Value, sessions: &[Value]) -> String {
    if let Some(label) = batch["label"].as_str() {
        return label.to_owned();
    }
    match batch["parent"].as_str() {
        Some(parent) => {
            let name = batch["parent_name"]
                .as_str()
                .or_else(|| {
                    sessions
                        .iter()
                        .find(|s| s["session"].as_str() == Some(parent))
                        .and_then(|s| s["label"].as_str())
                })
                .map_or_else(|| parent[..parent.len().min(8)].to_owned(), str::to_owned);
            format!("under {name}")
        }
        None => "outside the hub".to_owned(),
    }
}

fn print_batches(out: &mut dyn Write, batches: &[Value], sessions: &[Value], now: i64) {
    if batches.is_empty() {
        return;
    }
    let runs: u64 = batches.iter().filter_map(|b| b["sessions"].as_u64()).sum();
    let _ = writeln!(
        out,
        "\n{runs} captured run{} in {} batch{}:",
        if runs == 1 { "" } else { "s" },
        batches.len(),
        if batches.len() == 1 { "" } else { "es" }
    );
    let _ = writeln!(
        out,
        "{:<30} {:>5} {:<30} {:>18} {:>6}  KEY",
        "BATCH", "RUNS", "STATUS", "COST", "LAST"
    );
    for batch in batches {
        let counts: Vec<String> = batch["counts"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|c| format!("{} {}", c["sessions"], str_field(c, "status")))
            .collect();
        let spent = batch["cost_usd"].as_f64().unwrap_or(0.0);
        let cost = match batch["budget_usd"].as_f64() {
            Some(budget) if batch["over_budget"] == true => {
                format!("{} of {} OVER", dollars(spent), dollars(budget))
            }
            Some(budget) => format!("{} of {}", dollars(spent), dollars(budget)),
            None => dollars(spent),
        };
        let _ = writeln!(
            out,
            "{:<30} {:>5} {:<30} {:>18} {:>6}  {}",
            shown(&batch_name(batch, sessions), 30),
            batch["sessions"].as_u64().unwrap_or(0),
            shown(&counts.join(", "), 30),
            cost,
            span(now - batch["last_ts"].as_i64().unwrap_or(now)),
            shown(str_field(batch, "key"), 60)
        );
    }
    let _ = writeln!(out, "runs of one batch: fw hub fleet --batch KEY");
}

fn print_work(out: &mut dyn Write, view: &Value) {
    let streams = view["workstreams"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    if streams.is_empty() {
        let _ = writeln!(out, "No agent sessions.");
        return;
    }
    let line = |m: &Value| {
        let mut said = format!(
            "{} [{}]",
            m["name"].as_str().unwrap_or("?"),
            m["state"].as_str().unwrap_or("?")
        );
        if let Some(branch) = m["branch"].as_str() {
            said.push_str(&format!(" {branch}"));
        }
        let ahead = m["ahead"].as_u64().unwrap_or(0);
        if ahead > 0 {
            let reviewed = m["reviewed"].as_u64().unwrap_or(0);
            said.push_str(&format!(" +{ahead} ({reviewed} reviewed)"));
        }
        let dirty = m["dirty"].as_u64().unwrap_or(0);
        if dirty > 0 {
            said.push_str(&format!(" {dirty} uncommitted"));
        }
        if let Some(doing) = m["doing"].as_str() {
            said.push_str(&format!(": {}", doing.chars().take(80).collect::<String>()));
        }
        said
    };
    for (i, w) in streams.iter().enumerate() {
        if i > 0 {
            let _ = writeln!(out);
        }
        let _ = writeln!(
            out,
            "{}  {}${:.2}",
            line(&w["lead"]),
            if w["cost_estimated"] == true { "~" } else { "" },
            w["cost_usd"].as_f64().unwrap_or(0.0)
        );
        let _ = writeln!(out, "  {}", w["headline"].as_str().unwrap_or(""));
        for m in w["members"].as_array().map_or(&[][..], Vec::as_slice) {
            let _ = writeln!(out, "  - {}", line(m));
        }
    }
}

fn print_lanes(out: &mut dyn Write, view: &Value) {
    let now = view["now"].as_i64().unwrap_or(0);
    let own = str_field(view, "host");
    let lanes = view["lanes"].as_array().map_or(&[][..], Vec::as_slice);
    let counts: Vec<String> = lanes
        .iter()
        .map(|l| format!("{} {}", str_field(l, "title").to_lowercase(), l["count"]))
        .collect();
    let _ = writeln!(out, "{}", counts.join(" · "));
    let placed = view["placed"].as_u64().unwrap_or(0);
    let total = view["total"].as_u64().unwrap_or(0);
    if total > placed {
        let _ = writeln!(
            out,
            "(the {placed} most urgent of {total} sessions; fw hub fleet lists them all)"
        );
    }
    for lane in lanes {
        let groups = lane["groups"].as_array().map_or(&[][..], Vec::as_slice);
        if groups.is_empty() {
            continue;
        }
        let _ = writeln!(
            out,
            "\n{} ({})",
            str_field(lane, "title").to_uppercase(),
            lane["count"]
        );
        if lane["id"] == "idle" {
            let per: Vec<String> = groups
                .iter()
                .map(|g| {
                    let n = g["cards"].as_array().map_or(0, Vec::len);
                    format!("{} {n}", str_field(g, "project"))
                })
                .collect();
            let _ = writeln!(out, "  {}", shown(&per.join(", "), 200));
            continue;
        }
        for group in groups {
            let _ = writeln!(out, "  {}", shown(str_field(group, "project"), 60));
            for card in group["cards"].as_array().into_iter().flatten() {
                let since = card["since"].as_i64().unwrap_or(now);
                let (name, key) = match card.get("session").filter(|s| s.is_object()) {
                    Some(snap) => {
                        let host = str_field(snap, "host");
                        let mut name = snap["label"]
                            .as_str()
                            .map_or_else(|| str_field(snap, "session").to_owned(), str::to_owned);
                        if host != own {
                            name = format!("{name}@{}", &host[..host.len().min(8)]);
                        }
                        (name, str_field(snap, "session").to_owned())
                    }
                    None => (
                        batch_name(&card["batch"], &[]),
                        format!("--batch {}", str_field(&card["batch"], "key")),
                    ),
                };
                let _ = writeln!(
                    out,
                    "    {:>5}  {:<24} {}  [{}]",
                    span(now - since),
                    shown(&name, 24),
                    shown(str_field(card, "why"), 80),
                    shown(&key, 40)
                );
            }
        }
    }
}

#[derive(Debug, clap::Args)]
pub(crate) struct InboxArgs {
    /// Only sessions with an event in the last N hours (0: any age). What
    /// Needs you holds on this hub is listed at any age.
    #[arg(long, value_name = "N", default_value_t = 24)]
    hours: u32,
    /// Only the sessions of the hub with this id (`local`: the hub asked).
    #[arg(long, value_name = "HUB_ID")]
    host: Option<String>,
    /// Print JSON (the fleet page of blocked and asking sessions, plus
    /// this hub's pending `handoffs` and its other `holds`).
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    endpoint: EndpointArgs,
}

const INBOX_LIMIT: u32 = 1000;
const HANDOFF_PREVIEW: usize = 6;

pub(crate) fn inbox(args: &InboxArgs, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let mut run = || -> Result<(), String> {
        let conn = Endpoint::resolve(&args.endpoint)?;
        let mut params = vec![
            format!("hours={}", args.hours),
            format!("limit={INBOX_LIMIT}"),
            "status=blocked,asking".to_owned(),
        ];
        if let Some(host) = &args.host {
            params.push(format!("host={}", query_escape(host)));
        }
        let page = conn.blocking_call(
            "GET",
            &format!("/api/telemetry/fleet?{}", params.join("&")),
            None,
        )?;
        let mut page = page;
        if args.host.as_deref().is_none_or(|h| h == "local") {
            let listed = conn.blocking_call("GET", "/api/sessions", None)?;
            page["handoffs"] = Value::Array(pending_handoffs(&listed));
            let holds = conn.blocking_call("GET", "/api/holds", None)?;
            merge_holds(&mut page, &holds);
        }
        if args.json {
            print_json(out, &page);
        } else {
            print_inbox(out, &page);
        }
        Ok(())
    };
    match run() {
        Ok(()) => 0,
        Err(message) => fail(err, &message),
    }
}

const SESSION_HOLDS: [&str; 4] = ["ask:", "dialog:", "menu:", "perm:"];

fn waits_in_session(hold: &Value) -> bool {
    let id = str_field(hold, "id");
    SESSION_HOLDS.iter().any(|p| id.starts_with(p))
}

fn merge_holds(page: &mut Value, listed: &Value) {
    let own = str_field(page, "host").to_owned();
    let snoozed: Vec<&str> = listed["snoozed"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|h| waits_in_session(h))
        .map(|h| str_field(h, "session"))
        .collect();
    let mut covered = Vec::new();
    if let Some(sessions) = page["sessions"].as_array_mut() {
        let here = |s: &Value| str_field(s, "host") == own;
        sessions.retain(|s| !(here(s) && snoozed.contains(&str_field(s, "session"))));
        covered.extend(
            sessions
                .iter()
                .filter(|s| here(s))
                .map(|s| str_field(s, "session").to_owned()),
        );
    }
    let mut holds: Vec<Value> = listed["groups"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|g| g["holds"].as_array().into_iter().flatten())
        .filter(|h| {
            !(waits_in_session(h) && covered.iter().any(|id| id == str_field(h, "session")))
        })
        .cloned()
        .collect();
    holds.sort_by_key(|h| h["since"].as_i64().unwrap_or(0));
    page["holds"] = Value::Array(holds);
}

fn hold_text(hold: &Value, now: i64) -> String {
    let id = str_field(hold, "id");
    let word = match id.split(':').next() {
        Some("ask") => "asking".to_owned(),
        Some("dialog" | "menu" | "perm") => "blocked".to_owned(),
        _ => str_field(hold, "kind").replace('_', " "),
    };
    let who = ["session_name", "folder"]
        .iter()
        .map(|key| str_field(hold, key))
        .find(|name| !name.is_empty())
        .unwrap_or("-");
    let answers = hold["answers"].as_array().map_or(&[][..], Vec::as_slice);
    let session = str_field(hold, "session");
    let mut lines = vec![
        String::new(),
        format!(
            "{word} {}  {}",
            span(now - hold["since"].as_i64().unwrap_or(now)),
            shown(who, 60)
        ),
        format!("  {}", shown(str_field(hold, "question"), 400)),
    ];
    lines.extend(answers.iter().enumerate().map(|(n, answer)| {
        let answer = answer.as_str().unwrap_or_default();
        format!("    {}. {}", n + 1, shown(answer, 200))
    }));
    lines.push(
        if answers.is_empty() && !id.starts_with("ask:") && !session.is_empty() {
            format!("  answer: fw hub attach {session}")
        } else {
            format!("  answer: fw hub needs answer {id} --text ANSWER")
        },
    );
    lines.join("\n")
}

fn pending_handoffs(listed: &Value) -> Vec<Value> {
    let mut found = Vec::new();
    for session in listed["sessions"].as_array().into_iter().flatten() {
        for handoff in session["handoffs"].as_array().into_iter().flatten() {
            let mut entry = handoff.clone();
            entry["session"] = session["id"].clone();
            entry["label"] = session["name"].clone();
            found.push(entry);
        }
    }
    found.sort_by(|a, b| str_field(a, "created_at").cmp(str_field(b, "created_at")));
    found
}

fn print_prompt(out: &mut dyn Write, prompt: &str) {
    let lines: Vec<&str> = prompt.lines().collect();
    for line in lines.iter().take(HANDOFF_PREVIEW) {
        let _ = writeln!(out, "    > {}", shown(line, 200));
    }
    if lines.len() > HANDOFF_PREVIEW {
        let _ = writeln!(
            out,
            "    > ... {} more lines",
            lines.len() - HANDOFF_PREVIEW
        );
    }
}

fn print_inbox(out: &mut dyn Write, page: &Value) {
    let now = page["now"].as_i64().unwrap_or(0);
    let own = str_field(page, "host");
    let sessions = page["sessions"].as_array().map_or(&[][..], Vec::as_slice);
    let handoffs = page["handoffs"].as_array().map_or(&[][..], Vec::as_slice);
    let holds = page["holds"].as_array().map_or(&[][..], Vec::as_slice);
    let waiting = sessions.len() + handoffs.len() + holds.len();
    if waiting == 0 {
        let _ = writeln!(out, "nothing needs you");
        return;
    }
    let _ = writeln!(
        out,
        "{waiting} need{} you",
        if waiting == 1 { "s" } else { "" }
    );
    for handoff in handoffs {
        let session = str_field(handoff, "session");
        let age = chrono::DateTime::parse_from_rfc3339(str_field(handoff, "created_at"))
            .map(|at| span(now - at.timestamp_millis()))
            .unwrap_or_default();
        let mut line = format!("handoff {age}  {}", shown(str_field(handoff, "label"), 60));
        if let Some(name) = handoff["name"].as_str() {
            line.push_str(&format!(" -> {}", shown(name, 60)));
        }
        let _ = writeln!(out, "\n{line}");
        if let Some(reason) = handoff["reason"].as_str() {
            let _ = writeln!(out, "  {}", shown(reason, 400));
        }
        print_prompt(out, str_field(handoff, "prompt"));
        let _ = writeln!(
            out,
            "  start: fw hub continue {session} --handoff {}",
            str_field(handoff, "id")
        );
    }
    for hold in holds {
        let _ = writeln!(out, "{}", hold_text(hold, now));
    }
    for session in sessions {
        let host = str_field(session, "host");
        let id = str_field(session, "session");
        let mut name = session["label"].as_str().unwrap_or(id).to_owned();
        if let Some(dir) = session["dir"].as_str() {
            let folder = dir.rsplit('/').find(|p| !p.is_empty()).unwrap_or(dir);
            name = format!("{name} ({folder})");
        }
        if host != own {
            name = format!("{name}@{}", &host[..host.len().min(8)]);
        }
        let ask = &session["ask"];
        let what = match ask["text"].as_str() {
            Some(text) => text.to_owned(),
            None => match session["blocked_tool"].as_str() {
                Some(tool) => format!("permission: {tool}"),
                None => "waiting on you".to_owned(),
            },
        };
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "{}  {}",
            shown(&status(session, now), 26),
            shown(&name, 60)
        );
        let _ = writeln!(out, "  {}", shown(&what, 400));
        if let Some(command) = ask["command"].as_str() {
            for line in command.lines() {
                let _ = writeln!(out, "    $ {}", shown(line, 400));
            }
        }
        if let Some(prompt) = ask["prompt"].as_str() {
            print_prompt(out, prompt);
        }
        for (n, option) in ask["options"].as_array().into_iter().flatten().enumerate() {
            let _ = writeln!(
                out,
                "    {}. {}",
                n + 1,
                shown(option.as_str().unwrap_or_default(), 200)
            );
        }
        if session["links"]["captured"] == true {
            let _ = writeln!(out, "  a captured run: answer it where it runs");
        } else if ask["kind"] == "handoff" && host == own {
            let _ = writeln!(out, "  start: fw hub continue {id}");
        } else if session["status"] == "asking" && host == own {
            let _ = writeln!(out, "  reply: fw hub broadcast {id} 'TEXT'");
        } else if session["status"] == "blocked" && host == own {
            let _ = writeln!(out, "  answer: fw hub attach {id}");
        }
    }
}

fn mark(status: &str) -> &'static str {
    match status {
        "done" => "[x]",
        "active" => "[>]",
        "failed" => "[!]",
        "cancelled" => "[-]",
        _ => "[ ]",
    }
}

pub(crate) fn print_turns(out: &mut dyn Write, found: &Value) {
    let now = found["now"].as_i64().unwrap_or(0);
    let turns = found["turns"].as_array().map_or(&[][..], Vec::as_slice);
    if turns.is_empty() {
        let _ = writeln!(out, "no turn yet");
        return;
    }
    for (i, turn) in turns.iter().enumerate() {
        if i > 0 {
            let _ = writeln!(out);
        }
        let started = turn["started"].as_i64().unwrap_or(now);
        let took = turn["finished"].as_i64().unwrap_or(now) - started;
        let mut facts = vec![
            str_field(turn, "status").to_owned(),
            span(took),
            format!("{} calls", turn["calls"].as_u64().unwrap_or(0)),
        ];
        if let Some(errors) = turn["errors"].as_u64().filter(|e| *e > 0) {
            facts.push(format!("{errors} failed"));
        }
        if let Some(cost) = turn["cost_usd"].as_f64() {
            facts.push(dollars_or_estimate(cost, found["cost_estimated"] == true));
        }
        if turn["compacted"] == true {
            facts.push("compacted".to_owned());
        }
        if turn["partial"] == true {
            facts.push("older calls not read".to_owned());
        }
        let title = str_field(turn, "title");
        let _ = writeln!(
            out,
            "{} ({})",
            shown(
                if title.is_empty() {
                    "(prompt not seen)"
                } else {
                    title
                },
                90
            ),
            facts.join(", ")
        );
        let stations: Vec<String> = turn["stations"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|s| {
                format!(
                    "{} {} ({})",
                    str_field(s, "station"),
                    span(s["ms"].as_i64().unwrap_or(0)),
                    s["calls"]
                )
            })
            .collect();
        if !stations.is_empty() {
            let _ = writeln!(out, "  time   {}", stations.join(", "));
        }
        let read = turn["read"].as_u64().unwrap_or(0);
        let edited = turn["edited"].as_u64().unwrap_or(0);
        if read + edited > 0 {
            let names: Vec<String> = turn["edits"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|f| {
                    let path = str_field(f, "path");
                    let name = path.rsplit('/').next().unwrap_or(path);
                    match f["edits"].as_u64().unwrap_or(1) {
                        1 => shown(name, 40),
                        n => format!("{} x{n}", shown(name, 40)),
                    }
                })
                .collect();
            let _ = writeln!(
                out,
                "  files  read {read}, edited {edited}{}",
                if names.is_empty() {
                    String::new()
                } else {
                    format!(": {}", names.join(", "))
                }
            );
        }
        let commands: Vec<String> = turn["commands"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|c| {
                let calls = c["calls"].as_u64().unwrap_or(0);
                let errors = c["errors"].as_u64().unwrap_or(0);
                format!(
                    "{}{}{}",
                    shown(str_field(c, "shape"), 30),
                    if calls > 1 {
                        format!(" x{calls}")
                    } else {
                        String::new()
                    },
                    if errors > 0 {
                        format!(" ({errors} failed)")
                    } else {
                        String::new()
                    }
                )
            })
            .collect();
        if !commands.is_empty() {
            let _ = writeln!(out, "  ran    {}", commands.join(", "));
        }
        if let Some(failure) = turn["failure"].as_object() {
            let _ = writeln!(
                out,
                "  failed {} {}{}",
                failure
                    .get("tool")
                    .and_then(Value::as_str)
                    .unwrap_or("tool"),
                shown(
                    failure.get("summary").and_then(Value::as_str).unwrap_or(""),
                    60
                ),
                failure
                    .get("error")
                    .and_then(Value::as_str)
                    .map(|e| format!(": {}", shown(e, 80)))
                    .unwrap_or_default()
            );
        }
        if let Some(error) = turn["error"].as_str() {
            let _ = writeln!(out, "  error  {}", shown(error, 160));
        } else if let Some(ending) = turn["ending"].as_str() {
            let last = ending
                .lines()
                .rev()
                .map(str::trim)
                .find(|l| !l.is_empty() && !l.starts_with('|') && !l.starts_with("```"))
                .unwrap_or("");
            let _ = writeln!(out, "  ended  {}", shown(last.trim(), 160));
        }
    }
}

fn print_session(out: &mut dyn Write, found: &Value) {
    let now = found["now"].as_i64().unwrap_or(0);
    let session = &found["session"];
    let _ = writeln!(
        out,
        "{} ({}{}): {}",
        shown(
            session["label"]
                .as_str()
                .unwrap_or_else(|| str_field(session, "session")),
            60
        ),
        str_field(session, "harness"),
        session["model"]
            .as_str()
            .map(|m| format!(", {}", shown(m, 40)))
            .unwrap_or_default(),
        status(session, now)
    );
    for (key, said) in [("continues", "continues"), ("opened_by", "opened by")] {
        if let Some(other) = session["links"][key].as_str() {
            let _ = writeln!(out, "{said} session {}", shown(other, 40));
        }
    }
    if let Some(next) = session["continued_by"].as_str() {
        let _ = writeln!(out, "continued in session {}", shown(next, 40));
    }
    let blocked = session["blocked_ms"].as_i64().unwrap_or(0)
        + if session["status"] == "blocked" {
            now - session["since"].as_i64().unwrap_or(now)
        } else {
            0
        };
    let _ = writeln!(
        out,
        "context {}, cost {}, {} calls ({} failed, {} denied), blocked on you {}",
        context(session),
        cost(session),
        session["tools"],
        session["tool_errors"],
        session["denied"],
        span(blocked)
    );
    for rate in session["rate"].as_array().into_iter().flatten() {
        let _ = writeln!(
            out,
            "rate limit {}: {:.0}% used",
            shown(str_field(rate, "window"), 20),
            rate["used_pct"].as_f64().unwrap_or(0.0)
        );
    }
    if let Some(error) = session["last_error"].as_str() {
        let _ = writeln!(out, "last error: {}", shown(error, 200));
    }
    for plan in session["plans"].as_array().into_iter().flatten() {
        let owner = match plan["owner"].as_str() {
            Some(agent) => format!(" (subagent {})", shown(agent, 12)),
            None => String::new(),
        };
        let _ = writeln!(
            out,
            "\nplan{owner}, as the agent declared it ({}, revision {}):",
            str_field(plan, "source"),
            plan["revision"]
        );
        for item in plan["items"].as_array().into_iter().flatten() {
            let _ = writeln!(
                out,
                "  {} {}  ({} calls)",
                mark(str_field(item, "status")),
                shown(str_field(item, "title"), 100),
                item["tools"]
            );
        }
    }
    let work = session["work"].as_array().map_or(&[][..], Vec::as_slice);
    if !work.is_empty() {
        let _ = writeln!(out, "\nwork:");
    }
    for item in work {
        let nested = item["parent"].is_string();
        let started = item["started"].as_i64().unwrap_or(now);
        let took = item["finished"].as_i64().unwrap_or(now) - started;
        let title = match str_field(item, "title") {
            "" => "(prompt not seen)",
            title => title,
        };
        let kind = item["kind"]
            .as_str()
            .map(|k| format!("{} ", shown(k, 24)))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "{}{} {kind}{}  ({}, {} calls{})",
            if nested { "    " } else { "  " },
            mark(str_field(item, "status")),
            shown(title, 90),
            span(took),
            item["tools"],
            match item["tool_errors"].as_u64() {
                Some(n) if n > 0 => format!(", {n} failed"),
                _ => String::new(),
            }
        );
        if let Some(doing) = item["doing"].as_str() {
            let _ = writeln!(
                out,
                "{}    now: {}",
                if nested { "    " } else { "  " },
                shown(doing, 100)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn turns_read_as_time_files_commands_and_ending() {
        let found = json!({"now": 100_000, "turns": [{
            "id": "t1", "title": "fix the build", "status": "done", "started": 0,
            "finished": 90_000, "calls": 5, "errors": 1, "cost_usd": 0.42,
            "compacted": false, "stations": [
                {"station": "shell", "calls": 2, "ms": 60_000, "errors": 1},
                {"station": "files", "calls": 3, "ms": 2_000, "errors": 0}],
            "read": 3, "edited": 1, "edits": [{"path": "/r/src/main.rs", "edits": 2}],
            "commands": [{"shape": "cargo test", "calls": 2, "errors": 1, "ms": 60_000}],
            "failure": {"tool": "Bash", "summary": "cargo test", "error": "exit 101"},
            "ending": "Done.\n| a | b |\nThe build is green."}]});
        let shown = text(|out| print_turns(out, &found));
        for want in [
            "fix the build (done, 1m, 5 calls, 1 failed, $0.42)",
            "time   shell 1m (2), files 2s (3)",
            "files  read 3, edited 1: main.rs x2",
            "ran    cargo test x2 (1 failed)",
            "failed Bash cargo test: exit 101",
            "ended  The build is green.",
        ] {
            assert!(shown.contains(want), "missing {want:?} in:\n{shown}");
        }
    }

    fn text(print: impl Fn(&mut dyn Write)) -> String {
        let mut out = Vec::new();
        print(&mut out);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn the_inbox_lists_pending_handoffs_first_with_how_to_start_each() {
        let listed = json!({"sessions": [
            {"id": "s1", "name": "docs", "handoffs": [
                {"id": "h2", "prompt": "Goal: two", "created_at": "2026-11-12T10:05:00Z"},
                {"id": "h1", "name": "docs next", "reason": "Context is long",
                 "prompt": "Goal: one\nDone: a\n1\n2\n3\n4\n5", "created_at": "2026-11-12T10:00:00Z"}]},
            {"id": "s2", "name": "shell"}]});
        let found = pending_handoffs(&listed);
        assert_eq!(
            found.iter().map(|h| str_field(h, "id")).collect::<Vec<_>>(),
            ["h1", "h2"],
            "oldest first"
        );
        assert_eq!(found[0]["session"], "s1");
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-12T10:10:00Z")
            .unwrap()
            .timestamp_millis();
        let page = json!({"now": now, "sessions": [], "handoffs": found});
        let inbox = text(|out| print_inbox(out, &page));
        assert!(inbox.starts_with("2 need you\n"), "{inbox}");
        assert!(
            inbox.contains("handoff 10m  docs -> docs next\n  Context is long\n    > Goal: one\n"),
            "{inbox}"
        );
        assert!(
            inbox.contains("    > ... 1 more lines\n  start: fw hub continue s1 --handoff h1\n"),
            "{inbox}"
        );
        assert!(
            inbox.contains(
                "handoff 5m  docs\n    > Goal: two\n  start: fw hub continue s1 --handoff h2\n"
            ),
            "{inbox}"
        );
    }

    #[test]
    fn the_inbox_adds_every_hold_the_fleet_page_lacks_and_drops_what_is_snoozed() {
        let own = "aaaaaaaabbbbbbbbccccccccdddddddd";
        let mut page = json!({"host": own, "now": 60_000, "sessions": [
            {"host": own, "session": "s1", "label": "known", "status": "blocked",
             "since": 0, "blocked_tool": "Bash"},
            {"host": own, "session": "s2", "label": "later", "status": "asking", "since": 0,
             "ask": {"kind": "decide", "text": "Which?", "source": "declared", "since": 0}},
            {"host": "other", "session": "s2", "label": "elsewhere", "status": "blocked", "since": 0},
        ]});
        merge_holds(
            &mut page,
            &json!({"groups": [
                {"holds": [{"id": "perm:s1:0", "kind": "permission", "session": "s1",
                            "session_name": "known", "question": "Bash ls", "answers": ["yes"], "since": 0}]},
                {"holds": [{"id": "start:s1:p1", "kind": "awaiting_approval", "session": "s1",
                            "session_name": "known", "question": "known asks to start x",
                            "answers": ["approve", "decline"], "since": 30_000},
                           {"id": "perm:s4:0", "kind": "permission", "session": "s4",
                            "session_name": "fresh", "question": "asks whether to trust this folder",
                            "answers": [], "since": 0}]},
            ], "snoozed": [{"id": "ask:s2:0", "session": "s2"}]}),
        );
        let inbox = text(|out| print_inbox(out, &page));
        assert!(inbox.starts_with("4 need you\n"), "{inbox}");
        assert!(
            inbox.contains("blocked 1m  fresh\n  asks whether to trust this folder\n  answer: fw hub attach s4\n"),
            "{inbox}"
        );
        assert!(
            inbox.contains("awaiting approval 30s  known\n  known asks to start x\n    1. approve\n    2. decline\n  answer: fw hub needs answer start:s1:p1 --text ANSWER\n"),
            "{inbox}"
        );
        assert!(
            !inbox.contains("Bash ls") && !inbox.contains("later"),
            "{inbox}"
        );
        assert!(inbox.contains("elsewhere"), "{inbox}");
    }

    #[test]
    fn the_inbox_says_what_each_session_needs_and_how_to_answer() {
        let own = "aaaaaaaabbbbbbbbccccccccdddddddd";
        let page = json!({
            "host": own, "now": 600_000, "total": 3,
            "sessions": [
                {"host": own, "session": "s1", "label": "claude 3", "dir": "/r/flywheel",
                 "status": "blocked", "since": 540_000, "blocked_on": "permission", "blocked_tool": "Bash"},
                {"host": own, "session": "s2", "label": "claude 4", "dir": "/r/infrared/",
                 "status": "asking", "since": 420_000,
                 "ask": {"kind": "run", "text": "Restart the relay; it needs sudo.",
                         "command": "sudo systemctl restart rh-relay\nsystemctl status rh-relay",
                         "source": "declared", "since": 420_000}},
                {"host": "11111111222222223333333344444444", "session": "s3", "status": "asking",
                 "since": 0, "ask": {"kind": "decide", "text": "Which plan?", "options": ["A", "B"],
                                     "source": "declared", "since": 0}},
            ],
        });
        let inbox = text(|out| print_inbox(out, &page));
        assert!(inbox.starts_with("3 need you\n"), "{inbox}");
        assert!(inbox.contains("blocked 1m (permission)  claude 3 (flywheel)\n  permission: Bash\n  answer: fw hub attach s1"), "{inbox}");
        assert!(inbox.contains("asking 3m (run)  claude 4 (infrared)\n  Restart the relay; it needs sudo.\n    $ sudo systemctl restart rh-relay\n    $ systemctl status rh-relay\n  reply: fw hub broadcast s2 'TEXT'"), "{inbox}");
        assert!(
            inbox.contains("s3@11111111\n  Which plan?\n    1. A\n    2. B\n"),
            "{inbox}"
        );
        assert!(!inbox.contains("broadcast s3"), "{inbox}");
        assert_eq!(
            text(|out| print_inbox(out, &json!({"sessions": []}))),
            "nothing needs you\n"
        );
        let handoff = json!({"host": own, "now": 0, "sessions": [
            {"host": own, "session": "s5", "status": "asking", "since": 0,
             "ask": {"kind": "handoff", "text": "Context is long", "source": "declared", "since": 0,
                     "prompt": "Goal: ship C2\nDone: links\n1\n2\n3\n4\n5"}}]});
        let inbox = text(|out| print_inbox(out, &handoff));
        assert!(
            inbox.contains("  Context is long\n    > Goal: ship C2\n    > Done: links\n"),
            "{inbox}"
        );
        assert!(
            inbox.contains("    > ... 1 more lines\n  start: fw hub continue s5\n"),
            "{inbox}"
        );
    }

    #[test]
    fn the_board_says_status_progress_context_and_cost_per_session() {
        let page = json!({
            "host": "aaaaaaaabbbbbbbbccccccccdddddddd", "now": 100_000, "total": 3, "hosts": 2,
            "counts": [{"status": "blocked", "sessions": 1, "cost_usd": 2.5},
                       {"status": "working", "sessions": 2, "cost_usd": 0.5}],
            "sessions": [
                {"host": "aaaaaaaabbbbbbbbccccccccdddddddd", "session": "s1", "label": "api",
                 "status": "blocked", "since": 40_000, "blocked_on": "permission",
                 "plan": {"done": 4, "total": 7, "current": "Wire the route"},
                 "context": {"pct": 42.4, "exact": true}, "usage": {"cost_usd": 2.5},
                 "tool": {"name": "Bash", "summary": "cargo test"}},
                {"host": "11111111222222223333333344444444", "session": "s2",
                 "status": "working", "since": 95_000, "turn_title": "tidy\u{1b}[31m docs",
                 "turn_tools": 14, "subagents_active": 1, "subagents_total": 3,
                 "context": {"pct": 80.0, "exact": false}},
            ],
        });
        let board = text(|out| print_board(out, &page));
        let lines: Vec<&str> = board.lines().collect();
        assert_eq!(lines[0], "3 sessions (1 blocked, 2 working), $3.00, 2 hubs");
        assert!(lines[2].starts_with("blocked 1m (permission)"), "{board}");
        assert!(lines[2].contains(" api "), "{board}");
        assert!(lines[2].contains("4/7 Wire the route"), "{board}");
        assert!(
            lines[2].contains("42%") && lines[2].contains("$2.50"),
            "{board}"
        );
        assert!(lines[2].ends_with("Bash: cargo test"), "{board}");
        assert!(lines[3].contains("s2@11111111"), "{board}");
        assert!(
            lines[3].contains("14 calls, 1/3 subagents running"),
            "{board}"
        );
        assert!(lines[3].contains("~80%"), "{board}");
        assert!(!board.contains('\u{1b}'), "control bytes are not printed");
        assert_eq!(lines[4], "... and 1 more (--limit)");
        assert_eq!(
            text(|out| print_board(out, &json!({"sessions": []}))),
            "no agent session has reported\n"
        );
    }

    #[test]
    fn captured_runs_are_counted_per_batch_with_spend_against_budget() {
        let own = "aaaaaaaabbbbbbbbccccccccdddddddd";
        let page = json!({
            "host": own, "now": 600_000, "total": 1,
            "counts": [{"status": "working", "sessions": 4, "cost_usd": 3.5}],
            "sessions": [{"host": own, "session": "p1", "label": "lead", "status": "working",
                          "since": 0, "last_ts": 0, "turns": 1, "turn_tools": 0,
                          "open_tools": 0, "tools": 0, "tool_errors": 0, "denied": 0,
                          "subagents_active": 0, "subagents_total": 0}],
            "batches": [
                {"key": "batch:analysts", "host": own, "label": "analysts", "sessions": 2,
                 "counts": [{"status": "working", "sessions": 1, "cost_usd": 0.5},
                            {"status": "ended", "sessions": 1, "cost_usd": 2.0}],
                 "cost_usd": 2.5, "budget_usd": 2.0, "over_budget": true,
                 "first_ts": 0, "last_ts": 540_000},
                {"key": "under:p1", "host": own, "parent": "p1", "sessions": 1,
                 "counts": [{"status": "working", "sessions": 1, "cost_usd": 1.0}],
                 "cost_usd": 1.0, "over_budget": false, "first_ts": 0, "last_ts": 600_000},
            ],
        });
        let board = text(|out| print_board(out, &page));
        assert!(board.contains("3 captured runs in 2 batches:"), "{board}");
        assert!(board.contains("analysts"), "{board}");
        assert!(board.contains("1 working, 1 ended"), "{board}");
        assert!(board.contains("$2.50 of $2.00 OVER"), "{board}");
        assert!(board.contains("batch:analysts"), "{board}");
        assert!(board.contains("under lead"), "{board}");
        assert!(board.contains("fw hub fleet --batch KEY"), "{board}");
    }

    #[test]
    fn a_session_prints_its_plan_and_its_work_tree() {
        let found = json!({"now": 600_000, "session": {
        "session": "s1", "label": "api", "harness": "claude", "model": "claude-x",
        "status": "working", "since": 0, "tools": 9, "tool_errors": 1, "denied": 0,
        "blocked_ms": 120_000, "context": {"pct": 12.0, "exact": true},
        "usage": {"cost_usd": 0.4}, "last_error": "Bash: exit 1",
        "rate": [{"window": "five_hour", "used_pct": 33.0}],
        "plans": [{"source": "declared", "revision": 2, "items": [
            {"title": "Write it", "status": "done", "tools": 5},
            {"title": "Test it", "status": "active", "tools": 3}]}],
        "work": [
            {"id": "t1", "source": "turn", "title": "ship it", "status": "active",
             "started": 0, "tools": 8, "tool_errors": 1, "doing": "Bash: cargo test"},
            {"id": "a:1", "parent": "t1", "source": "subagent", "title": "Map routes",
             "kind": "Explore", "status": "done", "started": 1000, "finished": 61_000, "tools": 1},
        ]}});
        let shown = text(|out| print_session(out, &found));
        assert!(
            shown.starts_with("api (claude, claude-x): working 10m\n"),
            "{shown}"
        );
        assert!(
            shown.contains(
                "context 12%, cost $0.40, 9 calls (1 failed, 0 denied), blocked on you 2m"
            )
        );
        assert!(shown.contains("rate limit five_hour: 33% used"));
        assert!(shown.contains("plan, as the agent declared it (declared, revision 2):"));
        assert!(shown.contains("  [x] Write it  (5 calls)\n  [>] Test it  (3 calls)"));
        assert!(
            shown.contains("  [>] ship it  (10m, 8 calls, 1 failed)\n      now: Bash: cargo test")
        );
        assert!(shown.contains("    [x] Explore Map routes  (1m, 1 calls)"));
    }

    #[test]
    fn work_prints_each_lead_its_headline_and_its_sessions() {
        let view = json!({"now": 0, "workstreams": [{
            "lead": {"name": "lead", "state": "working", "doing": "Land it", "ahead": 0, "dirty": 0},
            "members": [{"name": "w1", "state": "done", "branch": "feat-a", "ahead": 2,
                         "reviewed": 1, "dirty": 3}],
            "headline": "On: Land it. 2 sessions: 1 working, 1 done.", "cost_usd": 1.5}]});
        assert_eq!(
            text(|out| print_work(out, &view)),
            "lead [working]: Land it  $1.50\n  On: Land it. 2 sessions: 1 working, 1 done.\n  \
             - w1 [done] feat-a +2 (1 reviewed) 3 uncommitted\n"
        );
        assert_eq!(
            text(|out| print_work(out, &json!({"workstreams": []}))),
            "No agent sessions.\n"
        );
    }
}
