use crate::agent;
use crate::endpoint::{Endpoint, EndpointArgs};
use crate::script::query_escape;
use crate::util::{fail, print_json};
use serde_json::Value;
use std::io::Write;

#[derive(Debug, clap::Args)]
pub(crate) struct ModelsArgs {
    /// Only this agent's.
    #[arg(long, value_name = "AGENT", value_parser = agent::agent_parser())]
    agent: Option<String>,
    /// As this account of the agent sees them (`fw hub account ls`): the
    /// list can differ per login.
    #[arg(long, value_name = "NAME", requires = "agent")]
    account: Option<String>,
    /// Print JSON instead of text.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    endpoint: EndpointArgs,
}

pub(crate) fn models(args: &ModelsArgs, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let answer = match fetch(args) {
        Ok(answer) => answer,
        Err(message) => return fail(err, &message),
    };
    if args.json {
        print_json(out, &answer);
    } else {
        print_text(&answer, out, err);
    }
    i32::from(!agents_of(&answer).any(|a| !rows(a).is_empty()))
}

fn fetch(args: &ModelsArgs) -> Result<Value, String> {
    let conn = Endpoint::resolve(&args.endpoint)?;
    let query: Vec<String> = [("kind", &args.agent), ("account", &args.account)]
        .into_iter()
        .filter_map(|(name, value)| Some(format!("{name}={}", query_escape(value.as_ref()?))))
        .collect();
    conn.blocking_call("GET", &format!("/api/models?{}", query.join("&")), None)
}

fn agents_of(answer: &Value) -> impl Iterator<Item = &Value> {
    answer["agents"].as_array().into_iter().flatten()
}

fn rows(agent: &Value) -> Vec<(&str, &str, String)> {
    agent["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let efforts = m["efforts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(",");
            Some((m["id"].as_str()?, m["label"].as_str()?, efforts))
        })
        .collect()
}

fn print_text(answer: &Value, out: &mut dyn Write, err: &mut dyn Write) {
    for agent in agents_of(answer) {
        let kind = agent["kind"].as_str().unwrap_or_default();
        let rows = rows(agent);
        let width = |of: fn(&(&str, &str, String)) -> usize| rows.iter().map(of).max().unwrap_or(0);
        let id_width = width(|r| r.0.chars().count());
        let label_width = width(|r| r.1.chars().count());
        for (id, label, efforts) in &rows {
            let line = format!("{kind:<6}  {id:<id_width$}  {label:<label_width$}  {efforts}");
            writeln!(out, "{}", line.trim_end()).ok();
        }
        if let Some(error) = agent["error"].as_str() {
            writeln!(err, "{kind}: {error}").ok();
        }
    }
}
