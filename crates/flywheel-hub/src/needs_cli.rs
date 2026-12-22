use crate::endpoint::{Endpoint, EndpointArgs};
use crate::needs::{
    ANSWER_OR_SKIP, Answer, format_problem, label_of, recommended_answer, takes_note,
};
use crate::script::query_escape;
use crate::telemetry::event::{AskQuestion, QuestionType, TextFormat};
use crate::util::{fail, list, print_json, str_field};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, IsTerminal, Write};

#[derive(Debug, clap::Args)]
#[command(args_conflicts_with_subcommands = true)]
pub(crate) struct NeedsArgs {
    #[command(subcommand)]
    command: Option<NeedsCommand>,
    /// Print JSON instead of text.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    endpoint: EndpointArgs,
}

#[derive(Debug, clap::Subcommand)]
enum NeedsCommand {
    /// Answer one item: on a terminal, one question at a time (Enter
    /// takes the recommended or default answer); for scripts,
    /// --recommended and --answer N=VALUE.
    Answer(AnswerArgs),
}

#[derive(Debug, clap::Args)]
struct AnswerArgs {
    /// The item's number as `fw hub needs` lists it, or its id.
    item: String,
    /// Take every recommended (or default) answer; --answer overrides
    /// single questions.
    #[arg(long)]
    recommended: bool,
    /// Answer question N (repeatable): an option's number or label (a
    /// multi takes them comma-separated), y or n, text, or skip.
    #[arg(long = "answer", value_name = "N=VALUE")]
    answers: Vec<String>,
    /// A note sent after the answers.
    #[arg(long, value_name = "TEXT")]
    note: Option<String>,
    /// The reply to an ask without typed questions, or the answer word
    /// for any other item.
    #[arg(long, value_name = "TEXT", conflicts_with_all = ["answers", "note"])]
    text: Option<String>,
    /// Approve an approval item.
    #[arg(long, conflicts_with_all = ["decline", "text", "answers", "recommended"])]
    approve: bool,
    /// Decline an approval item.
    #[arg(long, conflicts_with_all = ["text", "answers", "recommended"])]
    decline: bool,
    /// Print JSON instead of text.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    endpoint: EndpointArgs,
}

#[derive(Debug, Clone)]
struct Item {
    hold: Value,
    ask: Option<Value>,
    questions: Vec<AskQuestion>,
}

impl Item {
    fn id(&self) -> &str {
        str_field(&self.hold, "id")
    }

    fn is_ask(&self) -> bool {
        self.id().starts_with("ask:")
    }

    fn options(&self) -> Vec<String> {
        list(&self.hold, "answers")
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    }

    fn recommended_option(&self) -> Option<usize> {
        plain_recommended(
            &self.options(),
            self.hold.get("recommendation").and_then(Value::as_str),
        )
    }
}

pub(crate) fn main(args: &NeedsArgs, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let result = match &args.command {
        None => listing(args, out),
        Some(NeedsCommand::Answer(answer)) => answer_item(answer, out),
    };
    match result {
        Ok(code) => code,
        Err(message) => fail(err, &message),
    }
}

fn load(conn: &Endpoint) -> Result<Vec<Item>, String> {
    let listed = conn.blocking_call("GET", "/api/holds", None)?;
    let mut holds: Vec<Value> = list(&listed, "groups")
        .iter()
        .flat_map(|g| list(g, "holds").iter().cloned())
        .collect();
    holds.sort_by_key(|h| h["since"].as_i64().unwrap_or(0));
    let mut items = Vec::with_capacity(holds.len());
    for hold in holds {
        let mut item = Item {
            hold,
            ask: None,
            questions: Vec::new(),
        };
        let session = str_field(&item.hold, "session").to_owned();
        if item.is_ask() && !session.is_empty() {
            let path = format!("/api/telemetry/sessions/{}", query_escape(&session));
            if let Ok(found) = conn.blocking_call("GET", &path, None) {
                let ask = &found["session"]["ask"];
                if ask["since"] == item.hold["since"] {
                    item.questions =
                        serde_json::from_value(ask["questions"].clone()).unwrap_or_default();
                    item.ask = Some(ask.clone());
                }
            }
        }
        items.push(item);
    }
    Ok(items)
}

fn listing(args: &NeedsArgs, out: &mut dyn Write) -> Result<i32, String> {
    let conn = Endpoint::resolve(&args.endpoint)?;
    let items = load(&conn)?;
    if args.json {
        let rows: Vec<Value> = items
            .iter()
            .enumerate()
            .map(|(i, item)| {
                let mut row = item.hold.clone();
                row["n"] = json!(i + 1);
                if let Some(ask) = &item.ask {
                    row["ask"] = ask.clone();
                }
                row
            })
            .collect();
        print_json(out, &json!({ "needs": rows }));
        return Ok(0);
    }
    let now = chrono::Utc::now().timestamp_millis();
    print_items(out, &items, now);
    Ok(0)
}

fn age(ms: i64) -> String {
    let secs = (ms / 1000).max(0);
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}

fn type_of(q: &AskQuestion) -> String {
    match (q.kind, q.format) {
        (QuestionType::Text, Some(f)) if f != TextFormat::Plain => format!("text, {}", f.as_str()),
        (kind, _) => kind.as_str().to_owned(),
    }
}

fn print_question(out: &mut dyn Write, i: usize, q: &AskQuestion, indent: &str) {
    let _ = writeln!(
        out,
        "{indent}{}) {} [{}]: {}",
        i + 1,
        label_of(q),
        type_of(q),
        q.text
    );
    let rec_of = |j: usize| match q.kind {
        QuestionType::Multi => q.recommended_set.contains(&j),
        _ => q.recommended == Some(j),
    };
    for (j, option) in q.options.iter().enumerate() {
        let detail = option
            .detail
            .as_deref()
            .map_or_else(String::new, |d| format!(" - {d}"));
        let rec = if rec_of(j) { " (recommended)" } else { "" };
        let _ = writeln!(out, "{indent}     {}. {}{rec}{detail}", j + 1, option.label);
    }
    match q.kind {
        QuestionType::Confirm => {
            let rec = |pick: usize| {
                if q.recommended == Some(pick) {
                    " (recommended)"
                } else {
                    ""
                }
            };
            let _ = writeln!(out, "{indent}     y. Yes{}", rec(0));
            let _ = writeln!(out, "{indent}     n. No{}", rec(1));
        }
        QuestionType::Text => {
            if let Some(default) = q.prefill.as_deref().filter(|d| !d.is_empty()) {
                let _ = writeln!(out, "{indent}     default: {default}");
            }
        }
        QuestionType::Output => {
            if let Some(command) = &q.command {
                let _ = writeln!(out, "{indent}     run: {command}");
            }
        }
        QuestionType::Choice | QuestionType::Multi => {}
    }
}

fn print_items(out: &mut dyn Write, items: &[Item], now: i64) {
    if items.is_empty() {
        let _ = writeln!(out, "All caught up: nothing waits on you.");
        return;
    }
    for (n, item) in items.iter().enumerate() {
        let hold = &item.hold;
        let who = Some(str_field(hold, "session_name"))
            .filter(|s| !s.is_empty())
            .or_else(|| Some(str_field(hold, "folder")).filter(|s| !s.is_empty()))
            .unwrap_or("-");
        let _ = writeln!(
            out,
            "{}. {}  {who}  {}  {}",
            n + 1,
            item.id(),
            age(now - hold["since"].as_i64().unwrap_or(now)),
            str_field(hold, "kind"),
        );
        let headline = item
            .ask
            .as_ref()
            .map_or_else(|| str_field(hold, "question"), |a| str_field(a, "text"));
        for line in headline.lines().filter(|l| !l.trim().is_empty()) {
            let _ = writeln!(out, "   {line}");
        }
        if item.questions.is_empty() {
            let options = item.options();
            let rec = item.recommended_option();
            for (j, option) in options.iter().enumerate() {
                let mark = if rec == Some(j) { " (recommended)" } else { "" };
                let _ = writeln!(out, "     {}. {option}{mark}", j + 1);
            }
            if options.is_empty()
                && let Some(rec) = hold.get("recommendation").and_then(Value::as_str)
            {
                let _ = writeln!(out, "     recommends: {rec}");
            }
        }
        for (i, q) in item.questions.iter().enumerate() {
            print_question(out, i, q, "   ");
        }
    }
    let _ = writeln!(
        out,
        "\nAnswer one: fw hub needs answer N [--recommended] [--answer Q=VALUE]...; many: fw hub holds"
    );
}

fn plain_recommended(options: &[String], recommendation: Option<&str>) -> Option<usize> {
    let rec = recommendation?.trim().to_lowercase();
    if rec.is_empty() || options.is_empty() {
        return None;
    }
    let labels: Vec<String> = options.iter().map(|o| o.trim().to_lowercase()).collect();
    if let Some(exact) = labels.iter().position(|l| *l == rec) {
        return Some(exact);
    }
    let mut best: Option<usize> = None;
    for (i, label) in labels.iter().enumerate() {
        let follows = rec
            .strip_prefix(label.as_str())
            .and_then(|rest| rest.chars().next())
            .is_some_and(|c| c.is_whitespace() || c.is_ascii_punctuation());
        if !label.is_empty() && follows && best.is_none_or(|b| label.len() > labels[b].len()) {
            best = Some(i);
        }
    }
    Some(best.unwrap_or(0))
}

fn find<'a>(items: &'a [Item], wanted: &str) -> Result<&'a Item, String> {
    let wanted = wanted.trim();
    if let Ok(n) = wanted.parse::<usize>() {
        return n
            .checked_sub(1)
            .and_then(|i| items.get(i))
            .ok_or_else(|| format!("no item {n} (fw hub needs lists {})", items.len()));
    }
    items
        .iter()
        .find(|item| item.id() == wanted)
        .ok_or_else(|| format!("no open item {wanted} (answered already, or gone)"))
}

fn label_match(q: &AskQuestion, word: &str) -> Option<usize> {
    let word = word.trim().to_lowercase();
    q.options
        .iter()
        .position(|o| o.label.trim().to_lowercase() == word)
}

fn number(q: &AskQuestion, word: &str) -> Option<Result<usize, String>> {
    let n = word.trim().parse::<usize>().ok()?;
    Some(
        n.checked_sub(1)
            .filter(|j| *j < q.options.len())
            .ok_or_else(|| format!("no option {n}: pick 1-{}", q.options.len())),
    )
}

fn parse_value(q: &AskQuestion, raw: &str) -> Result<Answer, String> {
    let word = raw.trim();
    if word.eq_ignore_ascii_case("skip") {
        return Ok(Answer::skip());
    }
    match q.kind {
        QuestionType::Choice => {
            if word.is_empty() {
                return Err(ANSWER_OR_SKIP.to_owned());
            }
            if let Some(picked) = number(q, word) {
                return picked.map(Answer::pick);
            }
            Ok(label_match(q, word).map_or_else(|| Answer::text(word), Answer::pick))
        }
        QuestionType::Multi => {
            if word.is_empty() || word.eq_ignore_ascii_case("none") {
                return Ok(Answer::picks(Vec::new()));
            }
            let mut picks = Vec::new();
            let mut own = Vec::new();
            for part in word.split(',').map(str::trim).filter(|p| !p.is_empty()) {
                match number(q, part) {
                    Some(picked) => picks.push(picked?),
                    None => match label_match(q, part) {
                        Some(j) => picks.push(j),
                        None => own.push(part),
                    },
                }
            }
            Ok(Answer {
                indices: Some(picks),
                text: (!own.is_empty()).then(|| own.join(", ")),
                ..Answer::default()
            })
        }
        QuestionType::Confirm => match word.to_ascii_lowercase().as_str() {
            "y" | "yes" | "true" => Ok(Answer::yes(true)),
            "n" | "no" | "false" => Ok(Answer::yes(false)),
            _ => Err("answer y or n".to_owned()),
        },
        QuestionType::Text => {
            if word.is_empty() {
                return Err(ANSWER_OR_SKIP.to_owned());
            }
            if let Some(bad) = format_problem(q.format.unwrap_or_default(), word) {
                return Err(bad.to_owned());
            }
            Ok(Answer::text(raw))
        }
        QuestionType::Output => {
            if word.is_empty() {
                return Err(ANSWER_OR_SKIP.to_owned());
            }
            Ok(Answer::text(raw))
        }
    }
}

fn flagged(
    questions: &[AskQuestion],
    recommended: bool,
    given: &[String],
) -> Result<Vec<Answer>, String> {
    let mut by_number: BTreeMap<usize, &str> = BTreeMap::new();
    for raw in given {
        let (n, value) = raw
            .split_once('=')
            .ok_or_else(|| format!("--answer {raw:?}: write N=VALUE"))?;
        let n: usize = n
            .trim()
            .parse()
            .ok()
            .filter(|n| (1..=questions.len()).contains(n))
            .ok_or_else(|| {
                format!(
                    "--answer {raw:?}: N is a question number, 1-{}",
                    questions.len()
                )
            })?;
        if by_number.insert(n, value).is_some() {
            return Err(format!("question {n} is answered twice"));
        }
    }
    questions
        .iter()
        .enumerate()
        .map(|(i, q)| match by_number.get(&(i + 1)) {
            Some(value) => parse_value(q, value).map_err(|e| format!("question {}: {e}", i + 1)),
            None if recommended => recommended_answer(q).ok_or_else(|| {
                format!(
                    "question {} ({}) has no recommendation: give --answer {}=VALUE",
                    i + 1,
                    label_of(q),
                    i + 1
                )
            }),
            None => Err(format!(
                "question {} ({}) has no answer: give --answer {}=VALUE or --recommended",
                i + 1,
                label_of(q),
                i + 1
            )),
        })
        .collect()
}

fn read_line(input: &mut dyn BufRead) -> Result<String, String> {
    let mut line = String::new();
    let read = input
        .read_line(&mut line)
        .map_err(|e| format!("reading the answer: {e}"))?;
    if read == 0 {
        return Err("input ended before every question was answered".into());
    }
    Ok(line.trim_end_matches(['\n', '\r']).to_owned())
}

fn read_block(input: &mut dyn BufRead) -> Result<String, String> {
    let mut lines = Vec::new();
    loop {
        let line = read_line(input)?;
        if line == "." {
            return Ok(lines.join("\n"));
        }
        lines.push(line);
    }
}

fn hint(q: &AskQuestion) -> String {
    let enter = match recommended_answer(q) {
        Some(_) => match q.kind {
            QuestionType::Choice => format!(
                "Enter: {}",
                q.recommended
                    .and_then(|j| q.options.get(j))
                    .map_or("", |o| o.label.as_str())
            ),
            QuestionType::Confirm => {
                format!(
                    "Enter: {}",
                    if q.recommended == Some(0) { "y" } else { "n" }
                )
            }
            QuestionType::Text => format!("Enter: {}", q.prefill.as_deref().unwrap_or("")),
            QuestionType::Multi => format!(
                "Enter: {}",
                q.recommended_set
                    .iter()
                    .map(|j| (j + 1).to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            QuestionType::Output => String::new(),
        },
        None if q.kind == QuestionType::Multi => "Enter: none".to_owned(),
        None => "or skip".to_owned(),
    };
    let how = match q.kind {
        QuestionType::Choice => format!("1-{} or your own", q.options.len()),
        QuestionType::Multi => "numbers, comma-separated".to_owned(),
        QuestionType::Confirm => "y/n".to_owned(),
        QuestionType::Text => "answer".to_owned(),
        QuestionType::Output => String::new(),
    };
    format!("[{how}; {enter}]")
}

fn ask_question(
    i: usize,
    count: usize,
    q: &AskQuestion,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> Result<Answer, String> {
    let _ = writeln!(out, "\n({}/{count})", i + 1);
    print_question(out, i, q, "");
    if let Some(why) = &q.why {
        let _ = writeln!(out, "     why: {why}");
    }
    let block = q.kind == QuestionType::Output || q.format == Some(TextFormat::Long);
    loop {
        let raw = if block {
            let _ = writeln!(
                out,
                "Paste it, then a line holding only \".\" (\"skip\" alone skips{}):",
                if recommended_answer(q).is_some() {
                    "; nothing takes the default"
                } else {
                    ""
                }
            );
            let _ = out.flush();
            read_block(input)?
        } else {
            let _ = write!(out, "{} ", hint(q));
            let _ = out.flush();
            read_line(input)?
        };
        if raw.trim().is_empty()
            && let Some(rec) = recommended_answer(q)
        {
            return Ok(rec);
        }
        match parse_value(q, &raw) {
            Ok(answer) => return Ok(answer),
            Err(e) => {
                let _ = writeln!(out, "{e}");
            }
        }
    }
}

fn interactive(
    questions: &[AskQuestion],
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> Result<(Vec<Answer>, Option<String>), String> {
    let mut answers = Vec::with_capacity(questions.len());
    for (i, q) in questions.iter().enumerate() {
        let answer = ask_question(i, questions.len(), q, input, out)?;
        answers.push(answer);
    }
    let note = if takes_note(questions) {
        let _ = write!(out, "\nNote (optional; Enter for none): ");
        let _ = out.flush();
        Some(read_line(input)?).filter(|n| !n.trim().is_empty())
    } else {
        None
    };
    Ok((answers, note))
}

fn confirm(input: &mut dyn BufRead, out: &mut dyn Write, question: &str) -> Result<bool, String> {
    let _ = write!(out, "{question} [Y/n] ");
    let _ = out.flush();
    let line = read_line(input)?;
    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "" | "y" | "yes"
    ))
}

fn plain_reply(
    item: &Item,
    args: &AnswerArgs,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    tty: bool,
) -> Result<String, String> {
    let options = item.options();
    let rec = item.recommended_option();
    if let Some(text) = &args.text {
        return Ok(text.clone());
    }
    if args.recommended {
        return rec
            .and_then(|j| options.get(j).cloned())
            .ok_or_else(|| "this ask recommends no option: give --text".to_owned());
    }
    if !tty {
        return Err("stdin is not a terminal: give --text (or --recommended)".into());
    }
    let ask = item.ask.as_ref().unwrap_or(&item.hold);
    let headline = Some(str_field(ask, "text"))
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| str_field(&item.hold, "question"));
    let _ = writeln!(out, "{headline}");
    if let Some(command) = item
        .ask
        .as_ref()
        .map(|a| str_field(a, "command"))
        .filter(|c| !c.is_empty())
    {
        let _ = writeln!(out, "run: {command}");
    }
    for (j, option) in options.iter().enumerate() {
        let mark = if rec == Some(j) { " (recommended)" } else { "" };
        let _ = writeln!(out, "  {}. {option}{mark}", j + 1);
    }
    loop {
        if options.is_empty() {
            let _ = writeln!(out, "Reply, then a line holding only \".\":");
            let _ = out.flush();
            let text = read_block(input)?;
            if !text.trim().is_empty() {
                return Ok(text);
            }
        } else {
            let enter = rec.map_or_else(String::new, |j| format!("; Enter: {}", options[j]));
            let _ = write!(out, "[1-{} or your own reply{enter}] ", options.len());
            let _ = out.flush();
            let line = read_line(input)?;
            let word = line.trim();
            if word.is_empty() {
                if let Some(j) = rec {
                    return Ok(options[j].clone());
                }
            } else if let Ok(n) = word.parse::<usize>() {
                if let Some(option) = n.checked_sub(1).and_then(|j| options.get(j)) {
                    return Ok(option.clone());
                }
            } else {
                return Ok(line);
            }
        }
        let _ = writeln!(out, "{ANSWER_OR_SKIP}");
    }
}

fn sent(out: &mut dyn Write, done: &Value, json: bool) -> Result<i32, String> {
    if json {
        print_json(out, done);
    }
    let result = list(done, "results")
        .first()
        .cloned()
        .unwrap_or(Value::Null);
    let who = Some(str_field(&result, "session"))
        .filter(|s| !s.is_empty())
        .unwrap_or("the session");
    match str_field(&result, "result") {
        "sent" | "queued" if json => Ok(0),
        "sent" => {
            let _ = writeln!(out, "Sent to {who}.");
            Ok(0)
        }
        "queued" => {
            let _ = writeln!(out, "Queued for {who}: {}", str_field(&result, "why"));
            Ok(0)
        }
        _ => Err(format!(
            "not sent to {who}: {}",
            Some(str_field(&result, "why"))
                .filter(|w| !w.is_empty())
                .unwrap_or("refused")
        )),
    }
}

fn answer_item(args: &AnswerArgs, out: &mut dyn Write) -> Result<i32, String> {
    let conn = Endpoint::resolve(&args.endpoint)?;
    let items = load(&conn)?;
    let item = find(&items, &args.item)?;
    let stdin = std::io::stdin();
    let tty = stdin.is_terminal() && !args.json;
    let mut input = stdin.lock();
    if !item.is_ask() {
        return answer_hold(&conn, item, args, &mut input, out, tty);
    }
    if args.approve || args.decline {
        return Err(format!(
            "{} is an ask: answer it, --approve and --decline are for approval items",
            item.id()
        ));
    }
    let session = str_field(&item.hold, "session");
    let since = item.hold["since"].as_i64();
    let path = format!("/api/sessions/{}/answer", query_escape(session));
    let body = if item.questions.is_empty() {
        if !args.answers.is_empty() || args.note.is_some() {
            return Err("this ask has no typed questions: give --text".into());
        }
        let text = plain_reply(item, args, &mut input, out, tty)?;
        json!({ "since": since, "text": text })
    } else {
        if args.text.is_some() {
            return Err(
                "this ask has typed questions: give --answer N=VALUE or --recommended".into(),
            );
        }
        let scripted = args.recommended || !args.answers.is_empty();
        let (answers, note) = if scripted {
            (
                flagged(&item.questions, args.recommended, &args.answers)?,
                args.note.clone(),
            )
        } else if tty {
            let (answers, note) = interactive(&item.questions, &mut input, out)?;
            (answers, note.or_else(|| args.note.clone()))
        } else {
            return Err(
                "stdin is not a terminal: give --recommended and/or --answer N=VALUE".into(),
            );
        };
        let body = json!({ "since": since, "answers": answers, "note": note });
        if !scripted {
            let mut preview = body.clone();
            preview["preview"] = json!(true);
            let shown = conn.blocking_call("POST", &path, Some(&preview))?;
            let _ = writeln!(out, "\n{}\n", str_field(&shown, "text"));
            if !confirm(&mut input, out, "Send this reply?")? {
                let _ = writeln!(out, "Not sent.");
                return Ok(1);
            }
        }
        body
    };
    let done = conn.blocking_call("POST", &path, Some(&body))?;
    sent(out, &done, args.json)
}

fn answer_hold(
    conn: &Endpoint,
    item: &Item,
    args: &AnswerArgs,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    tty: bool,
) -> Result<i32, String> {
    if !args.answers.is_empty() || args.note.is_some() {
        return Err(format!(
            "{} has no typed questions: give --approve, --decline, or --text",
            item.id()
        ));
    }
    let options = item.options();
    let answer = if args.approve || args.decline {
        let word = match (args.approve, options.iter().any(|o| o == "no")) {
            (true, _) if options.iter().any(|o| o == "yes") => "yes",
            (true, _) => "approve",
            (false, true) => "no",
            (false, false) => "decline",
        };
        if !options.iter().any(|o| o == word) {
            return Err(format!(
                "{} is not an approval: answer it {}",
                item.id(),
                if options.is_empty() {
                    "with --text".to_owned()
                } else {
                    options.join(" or ")
                }
            ));
        }
        word.to_owned()
    } else if let Some(text) = &args.text {
        text.clone()
    } else if args.recommended {
        item.hold
            .get("recommendation")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| format!("{} has no recommendation", item.id()))?
    } else if tty {
        plain_reply(item, args, input, out, tty)?
    } else {
        return Err("stdin is not a terminal: give --approve, --decline, or --text".into());
    };
    let done = conn.blocking_call(
        "POST",
        "/api/holds/answer",
        Some(&json!({ "holds": [item.id()], "answer": answer })),
    )?;
    if args.json {
        print_json(out, &done);
    }
    let result = list(&done, "results")
        .first()
        .cloned()
        .unwrap_or(Value::Null);
    if let Some(error) = result.get("error").and_then(Value::as_str) {
        return Err(format!("{}: not answered: {error}", item.id()));
    }
    if !args.json {
        let _ = writeln!(out, "{}: {}", item.id(), str_field(&result, "said"));
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::event::AskChoice;
    use clap::Parser;

    #[derive(Debug, clap::Parser)]
    struct Probe {
        #[command(flatten)]
        args: NeedsArgs,
    }

    fn parse(argv: &[&str]) -> Result<NeedsArgs, clap::Error> {
        let mut full = vec!["needs"];
        full.extend_from_slice(argv);
        Probe::try_parse_from(full).map(|p| p.args)
    }

    fn choice(labels: &[&str], recommended: Option<usize>) -> AskQuestion {
        AskQuestion {
            theme: "Shell".into(),
            text: "Which shell?".into(),
            options: labels
                .iter()
                .map(|l| AskChoice {
                    label: (*l).into(),
                    detail: None,
                })
                .collect(),
            recommended,
            ..AskQuestion::default()
        }
    }

    #[test]
    fn the_verb_lists_by_default_and_answers_by_flag() {
        let listed = parse(&["--json"]).unwrap();
        assert!(listed.command.is_none() && listed.json);
        let answered = parse(&[
            "answer",
            "2",
            "--recommended",
            "--answer",
            "1=fish",
            "--answer",
            "3=skip",
            "--note",
            "thanks",
        ])
        .unwrap();
        let Some(NeedsCommand::Answer(args)) = answered.command else {
            panic!("no answer subcommand");
        };
        assert_eq!(args.item, "2");
        assert!(args.recommended);
        assert_eq!(args.answers, ["1=fish", "3=skip"]);
        assert_eq!(args.note.as_deref(), Some("thanks"));
        assert!(parse(&["answer", "1", "--approve", "--decline"]).is_err());
        assert!(parse(&["answer", "1", "--text", "x", "--answer", "1=y"]).is_err());
        assert!(parse(&["answer"]).is_err());
        let approve = parse(&["answer", "start:a:b", "--approve"]).unwrap();
        assert!(matches!(approve.command, Some(NeedsCommand::Answer(a)) if a.approve));
    }

    #[test]
    fn values_read_per_question_type() {
        let q = choice(&["bash", "fish", "zsh"], Some(0));
        assert_eq!(parse_value(&q, "2").unwrap(), Answer::pick(1));
        assert_eq!(parse_value(&q, "ZSH").unwrap(), Answer::pick(2));
        assert_eq!(parse_value(&q, "nushell").unwrap(), Answer::text("nushell"));
        assert_eq!(parse_value(&q, " skip ").unwrap(), Answer::skip());
        assert!(parse_value(&q, "4").is_err());
        let multi = AskQuestion {
            kind: QuestionType::Multi,
            ..choice(&["linux", "mac", "windows"], None)
        };
        assert_eq!(
            parse_value(&multi, "3, linux, bsd").unwrap(),
            Answer {
                indices: Some(vec![2, 0]),
                text: Some("bsd".into()),
                ..Answer::default()
            }
        );
        assert_eq!(parse_value(&multi, "").unwrap(), Answer::picks(vec![]));
        let yes = AskQuestion {
            kind: QuestionType::Confirm,
            ..AskQuestion::default()
        };
        assert_eq!(parse_value(&yes, "N").unwrap(), Answer::yes(false));
        assert!(parse_value(&yes, "maybe").is_err());
        let email = AskQuestion {
            kind: QuestionType::Text,
            format: Some(TextFormat::Email),
            ..AskQuestion::default()
        };
        assert!(parse_value(&email, "nope").unwrap_err().contains("email"));
        assert_eq!(
            parse_value(&email, "a@b.co").unwrap(),
            Answer::text("a@b.co")
        );
    }

    #[test]
    fn flags_fill_from_recommendations_and_refuse_gaps() {
        let questions = vec![
            choice(&["bash", "fish"], Some(1)),
            AskQuestion {
                kind: QuestionType::Text,
                theme: "Email".into(),
                ..AskQuestion::default()
            },
        ];
        assert_eq!(
            flagged(&questions, true, &["2=a@b.co".into()]).unwrap(),
            vec![Answer::pick(1), Answer::text("a@b.co")]
        );
        assert!(
            flagged(&questions, true, &[])
                .unwrap_err()
                .contains("question 2 (Email) has no recommendation")
        );
        assert!(
            flagged(&questions, false, &["1=1".into()])
                .unwrap_err()
                .contains("--recommended")
        );
        assert!(flagged(&questions, false, &["3=x".into()]).is_err());
        assert!(flagged(&questions, false, &["1=x".into(), "1=y".into()]).is_err());
        assert!(flagged(&questions, false, &["1".into()]).is_err());
    }

    #[test]
    fn a_terminal_answers_one_question_at_a_time() {
        let questions = vec![
            choice(&["bash", "fish"], Some(1)),
            AskQuestion {
                kind: QuestionType::Multi,
                recommended_set: vec![0],
                ..choice(&["linux", "mac"], None)
            },
            AskQuestion {
                kind: QuestionType::Text,
                theme: "Email".into(),
                format: Some(TextFormat::Email),
                ..AskQuestion::default()
            },
            AskQuestion {
                kind: QuestionType::Output,
                theme: "Log".into(),
                ..AskQuestion::default()
            },
        ];
        let typed = "\n1,2\nnope\na@b.co\nline one\n\nline three\n.\nship it\n";
        let mut out = Vec::new();
        let (answers, note) = interactive(&questions, &mut typed.as_bytes(), &mut out).unwrap();
        assert_eq!(
            answers,
            vec![
                Answer::pick(1),
                Answer::picks(vec![0, 1]),
                Answer::text("a@b.co"),
                Answer::text("line one\n\nline three"),
            ]
        );
        assert_eq!(note.as_deref(), Some("ship it"));
        let shown = String::from_utf8(out).unwrap();
        assert!(shown.contains("2. fish (recommended)"), "{shown}");
        assert!(shown.contains("Enter an email address"), "{shown}");
        assert!(interactive(&questions, &mut "\n".as_bytes(), &mut Vec::new()).is_err());
    }

    #[test]
    fn the_list_shows_types_options_and_the_recommended_one() {
        let item = Item {
            hold: json!({"id": "ask:s1:1000", "kind": "needs_input", "session": "s1",
                         "session_name": "worker", "question": "q", "since": 1000}),
            ask: Some(json!({"text": "Two picks before I start.", "since": 1000})),
            questions: vec![
                choice(&["bash", "fish"], Some(1)),
                AskQuestion {
                    kind: QuestionType::Text,
                    theme: "Email".into(),
                    text: "Which email?".into(),
                    format: Some(TextFormat::Email),
                    prefill: Some("a@b.co".into()),
                    ..AskQuestion::default()
                },
            ],
        };
        let approval = Item {
            hold: json!({"id": "start:s1:p", "kind": "awaiting_approval", "session_name": "lead",
                         "question": "lead asks to start a worker", "answers": ["approve", "decline"],
                         "since": 0}),
            ask: None,
            questions: Vec::new(),
        };
        let mut out = Vec::new();
        print_items(&mut out, &[item, approval], 61_000);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("1. ask:s1:1000  worker  1m  needs_input"),
            "{text}"
        );
        assert!(text.contains("   Two picks before I start."), "{text}");
        assert!(text.contains("1) Shell [choice]: Which shell?"), "{text}");
        assert!(text.contains("     2. fish (recommended)"), "{text}");
        assert!(
            text.contains("2) Email [text, email]: Which email?"),
            "{text}"
        );
        assert!(text.contains("default: a@b.co"), "{text}");
        assert!(
            text.contains("2. start:s1:p  lead  1m  awaiting_approval"),
            "{text}"
        );
        assert!(text.contains("     1. approve"), "{text}");
    }

    #[test]
    fn a_plain_recommendation_finds_its_option_like_the_web() {
        let options: Vec<String> = ["Approve up to $10", "Reject"].map(String::from).to_vec();
        assert_eq!(
            plain_recommended(
                &options,
                Some("Approve up to $10: the dashboard stays empty")
            ),
            Some(0)
        );
        assert_eq!(plain_recommended(&options, Some("reject")), Some(1));
        assert_eq!(plain_recommended(&options, Some("something else")), Some(0));
        assert_eq!(plain_recommended(&options, None), None);
        assert_eq!(plain_recommended(&[], Some("x")), None);
    }
}
