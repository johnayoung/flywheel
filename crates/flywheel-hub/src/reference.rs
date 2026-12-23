use crate::accounts::{Store, store_of};
use crate::agent::{AgentPrograms, SessionKind, claude, codex, gemini};
use crate::config::{Apply, EXAMPLE, KEYS};
use crate::settings::keys::ACTIONS;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

const SERVER_RS: &str = include_str!("server.rs");

pub const MARKER_PREFIX: &str = "<!-- generated: ";
pub const MARKER_SUFFIX: &str = " -->";

pub const SECTIONS: &[&str] = &[
    "verbs",
    "serve-flags",
    "hub-toml",
    "keys",
    "routes",
    "plugin-events",
    "activity-kinds",
    "telemetry-kinds",
    "agents",
];

pub const REMOTE_FLAGS: &[&str] = &["url", "token", "fingerprint"];
pub const MACHINE_FLAGS: &[&str] = &["machine"];
pub const TARGET_FLAGS: &[&str] = &["name", "role", "exact", "text", "testid", "attr", "css"];
pub const IMPLIED_FLAGS: &[&str] = &["state-dir", "help"];

pub const KEY_DOCS: &[(&str, &str, &str)] = &[
    ("server.bind", "--bind", "`127.0.0.1`"),
    ("server.port", "--port", "`7420`"),
    ("server.public_urls", "--public-url", "`[]`"),
    ("server.allow_origins", "--allow-origin", "`[]`"),
    ("server.trusted_proxies", "--trusted-proxy", "`[]`"),
    ("server.tls", "--tls", "`\"off\"` (CERT,KEY absolute)"),
    ("server.tls_names", "--tls-name", "`[]` (private only)"),
    ("server.tls_public_names", "--tls-allow-public-name", "`[]`"),
    (
        "server.login_days",
        "--login-days",
        "`30` (1-365; new logins, and each at its next use)",
    ),
    (
        "sessions.scrollback_lines",
        "--scrollback-lines",
        "`5000` (new sessions)",
    ),
    ("sessions.restore", "--no-restore", "`true`"),
    ("sessions.agent_resume", "--no-agent-resume", "`true`"),
    (
        "sessions.relaunch_on_upgrade",
        "",
        "`\"safe-points\"`, `idle`, `off`",
    ),
    (
        "sessions.lead_instructions",
        "",
        "none (top-level sessions' system prompt)",
    ),
    (
        "sessions.worker_model",
        "",
        "none (agent-started Claude workers, no `model`)",
    ),
    (
        "worktrees.branch_prefix",
        "--worktree-branch-prefix",
        "`\"\"`",
    ),
    ("import.root", "--import-root", "`\"~/code\"`"),
    ("flywheel.enabled", "--no-flywheel", "`true`"),
    (
        "agents.claude.model",
        "",
        "none (fills launches naming none)",
    ),
    ("agents.claude.permission_mode", "", "none"),
    ("agents.codex.model", "", "none"),
    ("agents.codex.approval", "", "none"),
    ("agents.codex.sandbox", "", "none"),
    (
        "agents.codex.worker_model",
        "",
        "`agents.codex.model` (agent-started workers)",
    ),
    (
        "agents.codex.spec_model",
        "",
        "`agents.codex.model` (spec authors)",
    ),
    (
        "agents.codex.build_model",
        "",
        "`agents.codex.model` (spec builds)",
    ),
    ("agents.gemini.model", "", "none"),
    ("agents.gemini.permission_mode", "", "none"),
    (
        "agents.gemini.worker_model",
        "",
        "`agents.gemini.model` (agent-started workers)",
    ),
    (
        "agents.gemini.spec_model",
        "",
        "`agents.gemini.model` (spec authors)",
    ),
    (
        "agents.gemini.build_model",
        "",
        "`agents.gemini.model` (spec builds)",
    ),
    ("plugins.enabled", "", "`true`"),
    ("plugins.max_concurrent", "", "`4` (1-16)"),
    (
        "recordings.part_cap",
        "--record-part-cap",
        "`\"64MiB\"` (running ones too)",
    ),
    ("recordings.dir_cap", "--record-dir-cap", "`\"1GiB\"`"),
    (
        "shares.default_expiry",
        "--share-default-expiry",
        "`\"1h\"` (new links)",
    ),
    ("shares.max_expiry", "--share-max-expiry", "`\"30d\"`"),
    ("review.reviewer", "", "`\"other\"`"),
    ("queue.typing_quiet", "", "`\"8s\"` (1s-10m)"),
    ("leases.stuck_margin", "", "`\"10m\"` (1s-24h)"),
    ("leases.stuck_after", "", "`\"1h\"` (1s-24h)"),
    ("agent_starts.policy", "", "`\"ask\"`"),
    ("agent_starts.max_running", "", "`10` (1-1000)"),
    (
        "agent_starts.max_total",
        "",
        "`40` (1-1000; reviews not counted)",
    ),
    ("agent_starts.max_depth", "", "`3` (1-20)"),
    ("agent_starts.max_hub", "", "`40` (1-1000)"),
    ("agent_starts.close_idle_after", "", "`\"1h\"` (`\"off\"`)"),
    ("handoff.auto", "", "`true`"),
    ("handoff.soft_pct", "", "`85` (1-100; context %)"),
    ("handoff.hard_pct", "", "`95` (at least soft_pct)"),
    (
        "handoff.soft_tokens",
        "",
        "none (1000-100000000; lower of it and soft_pct fires)",
    ),
    ("handoff.hard_tokens", "", "none (at least soft_tokens)"),
    ("specs.models.spec", "", "`\"opus\"`"),
    ("specs.models.build", "", "`\"opus\"`"),
    ("digest.times", "", "`[]` (off; at most 8)"),
    ("digest.timezone", "", "the system's, else UTC"),
    ("digest.channels", "", "all three"),
    ("digest.quiet_if_empty", "", "`true`"),
    ("telemetry.upstream", "", "none"),
    ("build_budget.enabled", "", "`true`"),
    ("build_budget.jobs", "", "threads - 2 (1-4096)"),
    (
        "build_budget.test_threads",
        "",
        "max(2, threads / 4) (1-4096)",
    ),
    ("build_sweep.enabled", "", "`true`"),
    ("build_sweep.high_watermark", "", "`90` (1-100)"),
    ("build_sweep.low_watermark", "", "`85` (at most high)"),
    ("build_sweep.merged_idle", "", "`1d`"),
    ("build_sweep.stale_idle", "", "`14d`"),
    ("build_sweep.worktree_idle", "", "`1d`"),
    ("build_sweep.roots", "", "`[]` (absolute or `~/`)"),
    ("artifacts.warn_size", "", "`5GiB`"),
];

pub fn tree() -> clap::Command {
    let mut tree = crate::cli::command();
    tree.build();
    tree
}

pub fn marker(name: &str) -> String {
    format!("{MARKER_PREFIX}{name}{MARKER_SUFFIX}")
}

pub fn marker_name(line: &str) -> Option<&str> {
    line.trim_end()
        .strip_prefix(MARKER_PREFIX)?
        .strip_suffix(MARKER_SUFFIX)
}

pub fn markers(prose: &str) -> Vec<&str> {
    prose.lines().filter_map(marker_name).collect()
}

pub fn expand(prose: &str) -> String {
    let tree = tree();
    let mut out = String::with_capacity(prose.len() * 2);
    for line in prose.split_inclusive('\n') {
        match marker_name(line).and_then(|name| render_with(name, &tree)) {
            Some(section) => out.push_str(&section),
            None => out.push_str(line),
        }
    }
    out
}

pub fn render(name: &str) -> Option<String> {
    render_with(name, &tree())
}

fn render_with(name: &str, tree: &clap::Command) -> Option<String> {
    Some(match name {
        "verbs" => verbs(tree),
        "serve-flags" => serve_flag_table(tree),
        "hub-toml" => hub_toml(tree),
        "keys" => key_table(),
        "routes" => route_table(),
        "plugin-events" => code_list(crate::plugins::EVENTS),
        "activity-kinds" => code_list(crate::activity::EXTRA_KINDS),
        "telemetry-kinds" => code_list(crate::telemetry::event::KINDS),
        "agents" => agent_table(),
        _ => return None,
    })
}

pub fn walk(tree: &clap::Command) -> Vec<(String, &clap::Command)> {
    let mut out = Vec::new();
    walk_into(tree, "", &mut out);
    out
}

fn walk_into<'a>(cmd: &'a clap::Command, path: &str, out: &mut Vec<(String, &'a clap::Command)>) {
    for sub in cmd.get_subcommands() {
        if sub.get_name() == "help" || sub.is_hide_set() {
            continue;
        }
        let sub_path = if path.is_empty() {
            sub.get_name().to_owned()
        } else {
            format!("{path} {}", sub.get_name())
        };
        out.push((sub_path.clone(), sub));
        walk_into(sub, &sub_path, out);
    }
}

pub fn needs_entry(cmd: &clap::Command) -> bool {
    cmd.get_subcommands().next().is_none()
        || cmd.get_arguments().any(|arg| {
            !arg.is_hide_set() && !arg.is_positional() && arg.get_id().as_str() != "help"
        })
}

pub fn long_flags(cmd: &clap::Command) -> BTreeSet<String> {
    let mut flags: BTreeSet<String> = cmd
        .get_arguments()
        .filter(|arg| !arg.is_hide_set())
        .filter_map(|arg| arg.get_long().map(str::to_owned))
        .collect();
    flags.remove("help");
    flags
}

pub fn serve_flags(tree: &clap::Command) -> BTreeSet<String> {
    let serve = tree.find_subcommand("serve").expect("fw hub serve");
    let mut flags = long_flags(serve);
    flags.remove("state-dir");
    flags.remove("handoff");
    flags
}

fn owned(set: &[&str]) -> BTreeSet<String> {
    set.iter().map(|s| (*s).to_owned()).collect()
}

fn flatten(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn cell(text: &str) -> String {
    flatten(text).replace('|', "\\|")
}

fn code(text: &str) -> String {
    if text.contains('`') {
        format!("`` {text} ``")
    } else {
        format!("`{text}`")
    }
}

fn table_code(text: &str) -> String {
    code(text).replace('|', "\\|")
}

fn value_name(arg: &clap::Arg) -> String {
    let possible: Vec<String> = arg
        .get_possible_values()
        .iter()
        .filter(|value| !value.is_hide_set())
        .map(|value| value.get_name().to_owned())
        .collect();
    if !possible.is_empty() && possible.len() <= 6 {
        return possible.join("|");
    }
    if let Some(names) = arg.get_value_names() {
        return names
            .iter()
            .map(clap::builder::Str::as_str)
            .collect::<Vec<_>>()
            .join(" ");
    }
    arg.get_id().as_str().to_uppercase().replace('-', "_")
}

fn repeats(arg: &clap::Arg) -> bool {
    matches!(
        arg.get_action(),
        clap::ArgAction::Append | clap::ArgAction::Count
    ) || arg.get_num_args().is_some_and(|n| n.max_values() > 1)
}

fn option_syntax(arg: &clap::Arg) -> String {
    let long = arg.get_long().unwrap_or_default();
    let mut text = format!("--{long}");
    if let Some(short) = arg.get_short() {
        let _ = write!(text, "|-{short}");
    }
    if arg.get_action().takes_values() {
        let value = value_name(arg);
        if arg.get_num_args().is_some_and(|n| n.min_values() == 0) {
            let _ = write!(text, " [{value}]");
        } else {
            let _ = write!(text, " {value}");
        }
    }
    let mut text = if arg.is_required_set() {
        text
    } else {
        format!("[{text}]")
    };
    if repeats(arg) {
        text.push_str("...");
    }
    text
}

fn positional_syntax(arg: &clap::Arg) -> String {
    let mut text = value_name(arg);
    if repeats(arg) {
        text.push_str("...");
    }
    if arg.is_last_set() {
        text = format!("-- {text}");
    }
    if arg.is_required_set() {
        text
    } else {
        format!("[{text}]")
    }
}

pub fn synopsis(path: &str, cmd: &clap::Command, serve: &BTreeSet<String>) -> String {
    let flags = long_flags(cmd);
    let remote = owned(REMOTE_FLAGS).is_subset(&flags);
    let machine = owned(MACHINE_FLAGS).is_subset(&flags);
    let served = !serve.is_empty() && serve.is_subset(&flags);
    let target = owned(TARGET_FLAGS).is_subset(&flags);
    let mut folded: BTreeSet<String> = owned(IMPLIED_FLAGS);
    if remote {
        folded.extend(owned(REMOTE_FLAGS));
    }
    if machine {
        folded.extend(owned(MACHINE_FLAGS));
    }
    if served {
        folded.extend(serve.iter().cloned());
    }
    if target {
        folded.extend(owned(TARGET_FLAGS));
    }
    let mut parts = vec![format!("fw hub {path}")];
    let nested = path.contains(' ');
    let visible = || {
        cmd.get_arguments()
            .filter(move |arg| !(arg.is_hide_set() || nested && arg.is_global_set()))
    };
    parts.extend(
        visible()
            .filter(|arg| arg.is_positional() && !arg.is_last_set())
            .map(positional_syntax),
    );
    if served {
        parts.push("{serve}".to_owned());
    }
    if target {
        parts.push("{target}".to_owned());
    }
    parts.extend(
        visible()
            .filter(|arg| !arg.is_positional())
            .filter(|arg| arg.get_long().is_some_and(|long| !folded.contains(long)))
            .map(option_syntax),
    );
    match (remote, machine) {
        (true, true) => parts.push("{at}".to_owned()),
        (true, false) => parts.push("{remote}".to_owned()),
        (false, true) => parts.push("{machine}".to_owned()),
        (false, false) => {}
    }
    parts.extend(
        visible()
            .filter(|arg| arg.is_positional() && arg.is_last_set())
            .map(positional_syntax),
    );
    parts.join(" ")
}

fn about(cmd: &clap::Command) -> String {
    let mut text = cmd
        .get_long_about()
        .or_else(|| cmd.get_about())
        .map(ToString::to_string)
        .unwrap_or_default();
    if let Some(after) = cmd.get_after_long_help().or_else(|| cmd.get_after_help()) {
        text.push(' ');
        text.push_str(&after.to_string());
    }
    flatten(&text)
}

pub fn display_path(tree: &clap::Command, path: &str) -> String {
    let words: Vec<&str> = path.split(' ').collect();
    let mut cmd = tree;
    let mut parts = Vec::new();
    for (i, word) in words.iter().enumerate() {
        parts.push((*word).to_owned());
        let Some(sub) = cmd.find_subcommand(word) else {
            break;
        };
        cmd = sub;
        if i + 1 < words.len() && !cmd.is_args_conflicts_with_subcommands_set() {
            parts.extend(
                cmd.get_arguments()
                    .filter(|arg| arg.is_positional() && !arg.is_hide_set())
                    .map(positional_syntax),
            );
        }
    }
    parts.join(" ")
}

pub fn verbs(tree: &clap::Command) -> String {
    render_verbs(tree, &serve_flags(tree))
}

fn render_verbs(tree: &clap::Command, serve: &BTreeSet<String>) -> String {
    let mut out = String::new();
    for (path, cmd) in walk(tree) {
        if !needs_entry(cmd) {
            continue;
        }
        let line = synopsis(&path, cmd, serve).replacen(
            &format!("fw hub {path}"),
            &format!("fw hub {}", display_path(tree, &path)),
            1,
        );
        let _ = writeln!(out, "- {}: {}", code(&line), about(cmd));
    }
    out
}

pub fn serve_flag_table(tree: &clap::Command) -> String {
    let serve = serve_flags(tree);
    let cmd = tree.find_subcommand("serve").expect("fw hub serve");
    let mut out = String::from("| Flag | |\n|---|---|\n");
    for arg in cmd.get_arguments() {
        let Some(long) = arg.get_long() else { continue };
        if !serve.contains(long) || arg.is_hide_set() {
            continue;
        }
        let mut syntax = format!("--{long}");
        if arg.get_action().takes_values() {
            let _ = write!(syntax, " {}", value_name(arg));
        }
        let help = arg
            .get_long_help()
            .or_else(|| arg.get_help())
            .map(ToString::to_string)
            .unwrap_or_default();
        let _ = writeln!(out, "| {} | {} |", table_code(&syntax), cell(&help));
    }
    out
}

pub fn hub_toml(_tree: &clap::Command) -> String {
    let docs: BTreeMap<&str, (&str, &str)> = KEY_DOCS
        .iter()
        .map(|(key, flag, default)| (*key, (*flag, *default)))
        .collect();
    let mut out =
        format!("```toml\n{EXAMPLE}```\n\n| Key | Flag | Default | Applies |\n|---|---|---|---|\n");
    for (key, apply) in KEYS {
        let (flag, default) = docs.get(key).copied().unwrap_or(("", "-"));
        let flag = if flag.is_empty() {
            "-".to_owned()
        } else {
            table_code(flag)
        };
        let apply = match apply {
            Apply::Live => "live",
            Apply::Restart => "restart",
        };
        let _ = writeln!(out, "| `{key}` | {flag} | {default} | {apply} |");
    }
    out
}

pub fn key_table() -> String {
    let mut table = String::from("| Action | Default | Does |\n|---|---|---|\n");
    for action in ACTIONS {
        let defaults = if action.defaults.is_empty() {
            "-".to_owned()
        } else {
            action
                .defaults
                .iter()
                .map(|k| table_code(k))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let _ = writeln!(
            table,
            "| `{}` | {defaults} | {} |",
            action.id,
            cell(action.label)
        );
    }
    table
}

const METHODS: &[&str] = &["get", "post", "put", "patch", "delete", "any"];

fn methods_in(expr: &str) -> Vec<String> {
    let bytes = expr.as_bytes();
    let mut found = Vec::new();
    for method in METHODS {
        let needle = format!("{method}(");
        let mut from = 0;
        while let Some(at) = expr[from..].find(&needle) {
            let start = from + at;
            let boundary = start == 0 || {
                let before = bytes[start - 1];
                !(before.is_ascii_alphanumeric() || before == b'_')
            };
            if boundary {
                let label = method.to_uppercase();
                if !found.contains(&label) {
                    found.push(label);
                }
            }
            from = start + needle.len();
        }
    }
    let order: Vec<String> = METHODS.iter().map(|m| m.to_uppercase()).collect();
    found.sort_by_key(|m| order.iter().position(|o| o == m));
    found
}

fn route_expr(rest: &str) -> &str {
    let mut depth = 1usize;
    let mut quoted = false;
    for (i, ch) in rest.char_indices() {
        match ch {
            '"' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => {
                depth -= 1;
                if depth == 0 {
                    return &rest[..i];
                }
            }
            _ => {}
        }
    }
    rest
}

pub fn routes() -> BTreeMap<String, Vec<String>> {
    routes_in(SERVER_RS)
}

fn routes_in(source: &str) -> BTreeMap<String, Vec<String>> {
    let start = source.find("pub fn router(").expect("router()");
    let body = &source[start..];
    let body = &body[..body.find("\n}\n").expect("router() ends")];
    let mut routes: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut rest = body;
    while let Some(at) = rest.find(".route(") {
        rest = &rest[at + ".route(".len()..];
        let expr = route_expr(rest);
        let open = expr.find('"').expect("a path literal");
        let literal = &expr[open + 1..];
        let close = literal.find('"').expect("closing quote");
        let path = &literal[..close];
        if path != "/api" && path != "/api/{*rest}" {
            let entry = routes.entry(path.to_owned()).or_default();
            for method in methods_in(&literal[close + 1..]) {
                if !entry.contains(&method) {
                    entry.push(method);
                }
            }
        }
        rest = &rest[expr.len()..];
    }
    routes
}

pub fn route_table() -> String {
    let mut out = String::from("| Method | Path |\n|---|---|\n");
    for (path, methods) in routes() {
        let _ = writeln!(out, "| {} | {} |", methods.join(" "), code(&path));
    }
    out
}

fn code_list(items: &[&str]) -> String {
    let mut out = items
        .iter()
        .map(|item| code(item))
        .collect::<Vec<_>>()
        .join(", ");
    out.push('\n');
    out
}

fn choices(values: &[&str]) -> String {
    values
        .iter()
        .map(|value| code(value))
        .collect::<Vec<_>>()
        .join(", ")
}

fn permission_choices(kind: SessionKind) -> String {
    match kind {
        SessionKind::Claude => choices(claude::PERMISSION_MODES),
        SessionKind::Codex => format!(
            "approval {}; sandbox {}",
            choices(codex::APPROVALS),
            choices(codex::SANDBOXES)
        ),
        SessionKind::Gemini => choices(gemini::PERMISSION_MODES),
        SessionKind::Shell => String::new(),
    }
}

fn read_in_full_since(kind: SessionKind) -> String {
    let since = match kind {
        SessionKind::Codex => codex::hooks::SINCE,
        SessionKind::Gemini => gemini::TESTED_SINCE,
        SessionKind::Claude | SessionKind::Shell => return "any".to_owned(),
    };
    codex::hooks::version_text(since)
}

fn login_store(kind: SessionKind) -> &'static str {
    match store_of(kind) {
        Some(Store::Token) => "a token each",
        Some(Store::Home) => "a home each",
        None => "one login only",
    }
}

pub fn agent_table() -> String {
    let programs = AgentPrograms::default();
    let kinds: Vec<SessionKind> = SessionKind::agents().collect();
    let row = |name: &str, value: &dyn Fn(SessionKind) -> String| {
        let values: Vec<String> = kinds.iter().map(|kind| cell(&value(*kind))).collect();
        format!("| {name} | {} |\n", values.join(" | "))
    };
    let mut out = row("Hub facts", &|kind| kind.traits().label.to_owned());
    out.push_str(&format!("|---{}|\n", "|---".repeat(kinds.len())));
    out.push_str(&row("Program", &|kind| {
        code(programs.program(kind).unwrap_or_default())
    }));
    out.push_str(&row("Models", &|kind| kind.traits().models.to_owned()));
    out.push_str(&row("Permission choices", &permission_choices));
    out.push_str(&row("Oldest version read in full", &read_in_full_since));
    out.push_str(&row("More logins", &|kind| login_store(kind).to_owned()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markers_parse_and_expand() {
        assert_eq!(marker_name("<!-- generated: verbs -->"), Some("verbs"));
        assert_eq!(marker_name("<!-- generated: verbs -->\n"), Some("verbs"));
        assert_eq!(marker_name("text <!-- generated: verbs -->"), None);
        let page = format!("a\n{}\nb\n", marker("activity-kinds"));
        let expanded = expand(&page);
        assert_eq!(
            expanded,
            format!("a\n{}b\n", render("activity-kinds").unwrap())
        );
        assert!(expanded.ends_with("\nb\n"));
        assert_eq!(
            expand("x\n<!-- generated: nope -->\n"),
            "x\n<!-- generated: nope -->\n"
        );
        for name in SECTIONS {
            assert!(render(name).is_some_and(|s| s.ends_with('\n')), "{name}");
        }
    }

    #[test]
    fn route_parser_reads_methods() {
        assert_eq!(
            methods_in("get(list).post(axum::routing::post(x)).delete(d)"),
            vec!["GET", "POST", "DELETE"]
        );
        assert_eq!(
            methods_in("get(get_workspace).patch(update)"),
            vec!["GET", "PATCH"]
        );
        assert_eq!(route_expr("\"/a(\", get(x))\n.route(").len(), 13);
        let source = "pub fn router() {\n    Router::new()\n        .route(\"/api/a\", get(list).post(make))\n        .route(\n            \"/m/{name}/{*rest}\",\n            any(proxy::forward),\n        )\n        .route(\"/api\", any(nope))\n}\n";
        let parsed = routes_in(source);
        assert_eq!(parsed.len(), 2, "{parsed:?}");
        assert_eq!(parsed["/api/a"], vec!["GET", "POST"]);
        assert_eq!(parsed["/m/{name}/{*rest}"], vec!["ANY"]);
        let routes = routes();
        assert!(routes.len() > 80, "{routes:?}");
        assert!(routes.values().all(|m| !m.is_empty()));
    }

    #[test]
    fn synopsis_folds_the_conventions() {
        use clap::{Arg, ArgAction, Command};
        let flag = |name: &'static str| Arg::new(name).long(name).action(ArgAction::SetTrue);
        let valued = |name: &'static str| Arg::new(name).long(name);
        let cmd = Command::new("x")
            .arg(Arg::new("ws").value_name("WS").required(true))
            .arg(flag("follow").short('f'))
            .arg(valued("label").value_name("K=V").action(ArgAction::Append))
            .arg(valued("turns").value_name("N").num_args(0..=1))
            .arg(valued("url"))
            .arg(valued("token"))
            .arg(valued("fingerprint"))
            .arg(valued("machine"))
            .arg(valued("state-dir"))
            .arg(valued("bind"))
            .arg(Arg::new("argv").value_name("ARGV").num_args(1..).last(true))
            .arg(flag("secret").hide(true));
        let serve: BTreeSet<String> = owned(&["bind"]);
        assert_eq!(
            synopsis("x", &cmd, &serve),
            "fw hub x WS {serve} [--follow|-f] [--label K=V]... [--turns [N]] {at} [-- ARGV...]"
        );
        let parent = Command::new("hub").subcommand(
            Command::new("pilot")
                .arg(Arg::new("folder").value_name("FOLDER").required(true))
                .subcommand(
                    Command::new("start").arg(
                        valued("kind")
                            .value_name("KIND")
                            .value_parser(["shell", "claude"]),
                    ),
                ),
        );
        assert_eq!(display_path(&parent, "pilot start"), "pilot FOLDER start");
        let either = Command::new("hub").subcommand(
            Command::new("pr")
                .args_conflicts_with_subcommands(true)
                .arg(Arg::new("session").value_name("SESSION"))
                .subcommand(Command::new("log")),
        );
        assert_eq!(display_path(&either, "pr log"), "pr log");
        assert!(
            render_verbs(&parent, &BTreeSet::new())
                .contains("`fw hub pilot FOLDER start [--kind shell|claude]`")
        );
        assert_eq!(table_code("a|b"), "`a\\|b`");
        let tree = tree();
        let serve = serve_flags(&tree);
        for (path, cmd) in walk(&tree).into_iter().filter(|(_, c)| needs_entry(c)) {
            let line = synopsis(&path, cmd, &serve);
            assert!(line.starts_with(&format!("fw hub {path}")), "{line}");
            assert!(
                !line.contains("--state-dir") && !line.contains("--help"),
                "{line}"
            );
        }
    }
}
