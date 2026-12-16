use crate::config::{Apply, EXAMPLE, KEYS};
use crate::settings::keys::ACTIONS;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

const FRONT_DOOR_MAX_BYTES: usize = 12 * 1024;

const SERVER_RS: &str = include_str!("server.rs");

fn docs_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs")
}

fn read_doc(relative: &str) -> String {
    let path = docs_dir().join(relative);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn section<'a>(text: &'a str, heading: &str) -> &'a str {
    let marker = format!("\n## {heading}\n");
    let start = text
        .find(&marker)
        .unwrap_or_else(|| panic!("no `## {heading}` section"))
        + marker.len();
    let body = &text[start..];
    let mut fenced = false;
    let mut offset = 0;
    for line in body.split_inclusive('\n') {
        if line.starts_with("```") {
            fenced = !fenced;
        } else if !fenced && line.starts_with("## ") {
            return &body[..offset];
        }
        offset += line.len();
    }
    body
}

fn long_flags(cmd: &clap::Command) -> BTreeSet<String> {
    let mut flags: BTreeSet<String> = cmd
        .get_arguments()
        .filter(|arg| !arg.is_hide_set())
        .filter_map(|arg| arg.get_long().map(str::to_owned))
        .collect();
    flags.remove("help");
    flags
}

fn aliases(cmd: &clap::Command) -> BTreeSet<String> {
    cmd.get_arguments()
        .filter(|arg| !arg.is_hide_set())
        .flat_map(|arg| arg.get_visible_aliases().unwrap_or_default())
        .map(str::to_owned)
        .collect()
}

fn walk<'a>(cmd: &'a clap::Command, path: &str, out: &mut Vec<(String, &'a clap::Command)>) {
    for sub in cmd.get_subcommands() {
        if sub.get_name() == "help" {
            continue;
        }
        let sub_path = if path.is_empty() {
            sub.get_name().to_owned()
        } else {
            format!("{path} {}", sub.get_name())
        };
        out.push((sub_path.clone(), sub));
        walk(sub, &sub_path, out);
    }
}

fn needs_entry(cmd: &clap::Command) -> bool {
    cmd.get_subcommands().next().is_none()
        || cmd.get_arguments().any(|arg| {
            !arg.is_hide_set() && !arg.is_positional() && arg.get_id().as_str() != "help"
        })
}

fn flags_in(text: &str) -> BTreeSet<String> {
    let bytes = text.as_bytes();
    let mut found = BTreeSet::new();
    let mut i = 0;
    while let Some(at) = text[i..].find("--") {
        let start = i + at;
        let name_start = start + 2;
        let mut end = name_start;
        while end < bytes.len()
            && (bytes[end].is_ascii_lowercase()
                || bytes[end].is_ascii_digit()
                || bytes[end] == b'-')
        {
            end += 1;
        }
        let boundary = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        if boundary && end > name_start && bytes[name_start] != b'-' {
            found.insert(text[name_start..end].to_owned());
        }
        i = end.max(start + 2);
    }
    found
}

fn entries(text: &str, tree: &clap::Command) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut fenced = false;
    let mut open = false;
    for line in text.lines() {
        if line.starts_with("```") {
            fenced = !fenced;
            open = false;
            continue;
        }
        if !fenced {
            continue;
        }
        let syntax = line.split("  #").next().unwrap_or("");
        if let Some(rest) = line.strip_prefix("fw hub ") {
            let mut cmd = tree;
            let mut path: Vec<&str> = Vec::new();
            for token in rest.split_whitespace() {
                match cmd.find_subcommand(token) {
                    Some(sub) if token != "help" => {
                        path.push(token);
                        cmd = sub;
                    }
                    _ if cmd.has_subcommands()
                        && token.bytes().all(|b| b.is_ascii_uppercase() || b == b'_') =>
                    {
                        continue;
                    }
                    _ => break,
                }
            }
            out.push((path.join(" "), syntax.to_owned()));
            open = true;
        } else if open && line.starts_with("    ") {
            let last = out.last_mut().expect("an open entry");
            last.1.push(' ');
            last.1.push_str(syntax);
        } else {
            open = false;
        }
    }
    out
}

fn cells(row: &str) -> Vec<&str> {
    let inner = row.trim().trim_start_matches('|').trim_end_matches('|');
    inner.split(" | ").map(str::trim).collect()
}

fn code(text: &str) -> String {
    if text.contains('`') {
        format!("`` {text} ``")
    } else {
        format!("`{text}`")
    }
}

fn serve_flags(tree: &clap::Command) -> BTreeSet<String> {
    let serve = tree.find_subcommand("serve").expect("fw hub serve");
    let mut flags = long_flags(serve);
    flags.remove("state-dir");
    flags.remove("handoff");
    flags
}

fn tree() -> clap::Command {
    let mut tree = crate::cli::command();
    tree.build();
    tree
}

#[cfg(unix)]
#[test]
fn reference_documents_every_verb_and_flag() {
    let tree = tree();
    let reference = read_doc("hub/reference.md");
    let verbs = section(&reference, "Verbs");
    let mut by_path: BTreeMap<String, String> = BTreeMap::new();
    let mut errors = Vec::new();
    for (path, syntax) in entries(verbs, &tree) {
        let syntax = syntax.replace("{at}", "{remote} {machine}");
        if path.is_empty() {
            errors.push(format!("`{syntax}`: no such verb"));
            continue;
        }
        let joined = by_path.entry(path).or_default();
        joined.push(' ');
        joined.push_str(&syntax);
    }
    let serve = serve_flags(&tree);
    let mut all = Vec::new();
    walk(&tree, "", &mut all);
    let known: BTreeSet<&str> = all.iter().map(|(path, _)| path.as_str()).collect();
    for path in by_path.keys() {
        let cmd = all.iter().find(|(p, _)| p == path).map(|(_, c)| *c);
        if cmd.is_none_or(|cmd| !needs_entry(cmd)) {
            errors.push(format!("`fw hub {path}` documented but only groups verbs"));
        }
    }
    for (path, cmd) in &all {
        if !needs_entry(cmd) {
            continue;
        }
        let Some(syntax) = by_path.get(path) else {
            errors.push(format!(
                "`fw hub {path}` has no line in reference.md ## Verbs"
            ));
            continue;
        };
        let flags = long_flags(cmd);
        let mut covered = BTreeSet::new();
        if let Some(group) = path.rsplit_once(' ').and_then(|(up, _)| by_path.get(up)) {
            let named = flags_in(group);
            covered.extend(
                cmd.get_arguments()
                    .filter(|arg| arg.is_global_set())
                    .filter_map(|arg| arg.get_long())
                    .filter(|long| named.contains(*long))
                    .map(str::to_owned),
            );
        }
        let state_dir = flags.contains("state-dir");
        if state_dir == matches!(path.as_str(), "report" | "role") {
            errors.push(format!(
                "`fw hub {path}`: --state-dir {} (the Conventions say every verb but report and role takes it)",
                if state_dir { "present" } else { "absent" }
            ));
        }
        covered.insert("state-dir".to_owned());
        let markers: [(&str, &[&str]); 4] = [
            ("{remote}", &["url", "token", "fingerprint"]),
            ("{machine}", &["machine"]),
            (
                "{target}",
                &["name", "role", "exact", "text", "testid", "attr", "css"],
            ),
            ("{serve}", &[]),
        ];
        for (marker, set) in markers {
            let set: BTreeSet<String> = if marker == "{serve}" {
                serve.clone()
            } else {
                set.iter().map(|s| (*s).to_owned()).collect()
            };
            let has = set.iter().all(|f| flags.contains(f));
            if syntax.contains(marker) != has {
                errors.push(format!(
                    "`fw hub {path}`: {marker} {} but the verb {} those flags",
                    if has { "missing" } else { "shown" },
                    if has { "takes" } else { "lacks" }
                ));
            }
            if has {
                covered.extend(set);
            }
        }
        let named = flags_in(syntax);
        let aliases = aliases(cmd);
        for flag in flags.difference(&covered) {
            if !named.contains(flag) {
                errors.push(format!("`fw hub {path}`: --{flag} not documented"));
            }
        }
        for flag in &named {
            if !flags.contains(flag) && !aliases.contains(flag) {
                errors.push(format!(
                    "`fw hub {path}`: documents --{flag}, which it does not take"
                ));
            }
        }
    }
    let table: BTreeSet<String> = section(&reference, "Serve flags")
        .lines()
        .filter_map(|row| row.strip_prefix("| `--"))
        .filter_map(|rest| rest.split('`').next())
        .map(str::to_owned)
        .collect();
    if table != serve {
        errors.push(format!(
            "## Serve flags lists {table:?}, `fw hub serve` takes {serve:?}"
        ));
    }
    assert!(known.contains("serve") && known.contains("fanout new"));
    assert!(
        errors.is_empty(),
        "docs/hub/reference.md drifted:\n{}",
        errors.join("\n")
    );
}

#[test]
fn reference_documents_every_hub_toml_key() {
    let tree = tree();
    let serve = serve_flags(&tree);
    let reference = read_doc("hub/reference.md");
    let body = section(&reference, "hub.toml");
    assert!(
        body.contains(&format!("```toml\n{EXAMPLE}```")),
        "## hub.toml must hold config::EXAMPLE verbatim:\n```toml\n{EXAMPLE}```"
    );
    let mut errors = Vec::new();
    let mut rows = BTreeMap::new();
    for row in body.lines().filter(|l| l.starts_with("| `")) {
        let cells = cells(row);
        let key = cells[0].trim_matches('`').to_owned();
        rows.insert(
            key,
            (cells[1].to_owned(), cells[cells.len() - 1].to_owned()),
        );
    }
    let mut flags_used = BTreeSet::new();
    for (key, apply) in KEYS {
        let Some((flag, applies)) = rows.remove(*key) else {
            errors.push(format!("`{key}` has no row"));
            continue;
        };
        let want = match apply {
            Apply::Live => "live",
            Apply::Restart => "restart",
        };
        if applies != want {
            errors.push(format!("`{key}` applies `{want}`, documented `{applies}`"));
        }
        if flag != "-" {
            let name = flag.trim_matches('`').trim_start_matches("--").to_owned();
            if !serve.contains(&name) {
                errors.push(format!("`{key}`: {flag} is not a serve flag"));
            }
            flags_used.insert(name);
        }
    }
    for key in rows.keys() {
        errors.push(format!("`{key}` documented but not a hub.toml key"));
    }
    for flag in serve.difference(&flags_used) {
        if flag != "notify-url" {
            errors.push(format!("serve flag --{flag} maps to no hub.toml key row"));
        }
    }
    assert!(
        errors.is_empty(),
        "docs/hub/reference.md ## hub.toml drifted:\n{}",
        errors.join("\n")
    );
}

fn key_table() -> String {
    let mut table = String::from("| Action | Default | Does |\n|---|---|---|\n");
    for action in ACTIONS {
        let defaults = if action.defaults.is_empty() {
            "-".to_owned()
        } else {
            action
                .defaults
                .iter()
                .map(|k| code(k))
                .collect::<Vec<_>>()
                .join(", ")
        };
        table.push_str(&format!(
            "| `{}` | {defaults} | {} |\n",
            action.id, action.label
        ));
    }
    table
}

#[test]
fn reference_key_table_matches_the_keymap() {
    let reference = read_doc("hub/reference.md");
    let body = section(&reference, "Keyboard shortcuts");
    let table = key_table();
    assert!(
        body.contains(&table),
        "## Keyboard shortcuts must hold the table generated from settings::keys::ACTIONS:\n{table}"
    );
}

fn routes() -> BTreeSet<String> {
    let start = SERVER_RS.find("pub fn router(").expect("router()");
    let body = &SERVER_RS[start..];
    let body = &body[..body.find("\n}\n").expect("router() ends")];
    let mut routes = BTreeSet::new();
    let mut rest = body;
    while let Some(at) = rest.find(".route(") {
        rest = &rest[at + ".route(".len()..];
        let open = rest.find('"').expect("a path literal");
        let literal = &rest[open + 1..];
        let close = literal.find('"').expect("closing quote");
        let path = &literal[..close];
        if path != "/api" && path != "/api/{*rest}" {
            routes.insert(path.to_owned());
        }
        rest = &literal[close..];
    }
    routes
}

#[test]
fn api_lists_every_route_and_no_other() {
    let api = read_doc("hub/api.md");
    let routes = routes();
    assert!(routes.len() > 80, "router parse found only {routes:?}");
    let mut documented = BTreeSet::new();
    for row in api.lines().filter(|l| l.starts_with("| ")) {
        let cells = cells(row);
        if cells.len() < 3 || !cells[1].starts_with("`/") {
            continue;
        }
        let path = cells[1]
            .trim_start_matches('`')
            .split(['`', '[', '?'])
            .next()
            .unwrap_or_default()
            .to_owned();
        documented.insert(path);
    }
    let missing: Vec<_> = routes.difference(&documented).collect();
    let stale: Vec<_> = documented.difference(&routes).collect();
    assert!(
        missing.is_empty() && stale.is_empty(),
        "docs/hub/api.md drifted from server::router(): missing {missing:?}, not mounted {stale:?}"
    );
}

#[test]
fn api_lists_every_plugin_event() {
    let api = read_doc("hub/api.md");
    let body = section(&api, "Plugins");
    let documented: BTreeSet<String> = body
        .lines()
        .filter_map(|row| row.strip_prefix("| `"))
        .filter_map(|rest| rest.split('`').next())
        .map(str::to_owned)
        .collect();
    let events: BTreeSet<String> = crate::plugins::EVENTS
        .iter()
        .map(|e| (*e).to_owned())
        .collect();
    assert_eq!(
        documented, events,
        "docs/hub/api.md plugin events drifted from plugins::EVENTS"
    );
}

#[test]
fn api_lists_every_activity_kind() {
    let api = read_doc("hub/api.md");
    let body = section(&api, "Activity");
    for kind in crate::activity::EXTRA_KINDS {
        assert!(
            body.contains(&format!("`{kind}`")),
            "docs/hub/api.md ## Activity does not name `{kind}`"
        );
        assert!(!crate::plugins::EVENTS.contains(kind), "{kind}");
    }
    let workflows = read_doc("hub/workflows.md");
    let section = section(&workflows, "Activity");
    for kind in crate::activity::EXTRA_KINDS {
        assert!(
            section.contains(&format!("`{kind}`")),
            "docs/hub/workflows.md ## Activity does not name `{kind}`"
        );
    }
}

#[test]
fn api_lists_every_telemetry_kind() {
    let api = read_doc("hub/api.md");
    let body = section(&api, "Telemetry");
    for kind in crate::telemetry::event::KINDS {
        assert!(
            body.contains(&format!("`{kind}`")),
            "docs/hub/api.md ## Telemetry does not name `{kind}`"
        );
    }
}

#[test]
fn front_door_is_short_and_names_every_verb() {
    let front = read_doc("hub.md");
    assert!(
        front.len() <= FRONT_DOOR_MAX_BYTES,
        "docs/hub.md is {} bytes (budget {FRONT_DOOR_MAX_BYTES}): move detail into docs/hub/",
        front.len()
    );
    let verbs = section(&front, "Verbs");
    let tree = tree();
    let missing: Vec<&str> = tree
        .get_subcommands()
        .map(clap::Command::get_name)
        .filter(|name| *name != "help" && !verbs.contains(&format!("`{name}`")))
        .collect();
    assert!(
        missing.is_empty(),
        "docs/hub.md ## Verbs misses {missing:?}"
    );
    for page in ["reference", "api", "security", "workflows", "internals"] {
        assert!(
            front.contains(&format!("(hub/{page}.md")),
            "docs/hub.md links no hub/{page}.md"
        );
    }
}

#[test]
fn flag_scanner_reads_flags_not_dashes() {
    let found = flags_in("fw hub new WS [--kind K] [-- ARGV...] [--yes|-y] a--b --x-y");
    let want: BTreeSet<String> = ["kind", "yes", "x-y"]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    assert_eq!(found, want);
    assert_eq!(code("alt+`"), "`` alt+` ``");
    assert_eq!(cells("| `a` | b | c |"), vec!["`a`", "b", "c"]);
}

fn anchor(heading: &str) -> String {
    heading
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == ' ' || *c == '-' || *c == '_')
        .map(|c| if c == ' ' { '-' } else { c })
        .collect()
}

fn anchors(text: &str) -> BTreeSet<String> {
    let mut fenced = false;
    let mut out = BTreeSet::new();
    for line in text.lines() {
        if line.starts_with("```") {
            fenced = !fenced;
        } else if !fenced && line.starts_with('#') {
            out.insert(anchor(line.trim_start_matches('#').trim()));
        }
    }
    out
}

#[test]
fn hub_doc_links_resolve() {
    let pages = [
        "hub.md",
        "hub/reference.md",
        "hub/api.md",
        "hub/security.md",
        "hub/workflows.md",
        "hub/internals.md",
    ];
    let mut errors = Vec::new();
    for page in pages {
        let text = read_doc(page);
        let dir = std::path::Path::new(page)
            .parent()
            .unwrap_or(std::path::Path::new(""));
        let mut rest = text.as_str();
        while let Some(at) = rest.find("](") {
            rest = &rest[at + 2..];
            let Some(end) = rest.find(')') else { break };
            let target = &rest[..end];
            rest = &rest[end..];
            if target.contains("://") || target.contains(' ') {
                continue;
            }
            let (file, fragment) = target.split_once('#').unwrap_or((target, ""));
            let resolved = if file.is_empty() {
                page.to_owned()
            } else {
                let joined = dir.join(file);
                let mut parts: Vec<String> = Vec::new();
                for part in joined.components() {
                    match part {
                        std::path::Component::ParentDir => {
                            parts.pop();
                        }
                        other => parts.push(other.as_os_str().to_string_lossy().into_owned()),
                    }
                }
                parts.join("/")
            };
            let path = docs_dir().join(&resolved);
            let Ok(target_text) = std::fs::read_to_string(&path) else {
                errors.push(format!("{page}: link to missing {resolved}"));
                continue;
            };
            if !fragment.is_empty() && !anchors(&target_text).contains(fragment) {
                errors.push(format!("{page}: no #{fragment} in {resolved}"));
            }
        }
    }
    assert!(
        errors.is_empty(),
        "broken hub doc links:\n{}",
        errors.join("\n")
    );
    assert_eq!(
        anchor("Terminal client: `fw hub attach`"),
        "terminal-client-fw-hub-attach"
    );
    assert_eq!(anchor("hub.toml"), "hubtoml");
}

const PAGES: [(&str, &str); 6] = [
    ("hub.md", "hub"),
    ("hub/reference.md", "hub-reference"),
    ("hub/api.md", "hub-api"),
    ("hub/security.md", "hub-security"),
    ("hub/workflows.md", "hub-workflows"),
    ("hub/internals.md", "hub-internals"),
];

const HUB_DOCS_MAX_BYTES: usize = 108 * 1024;
const PAGE_MAX_BYTES: usize = 30 * 1024;
const LINE_MAX_CHARS: usize = 400;

#[test]
fn hub_docs_stay_concise() {
    let mut total = 0;
    let mut errors = Vec::new();
    for (page, _) in PAGES {
        let text = read_doc(page);
        total += text.len();
        if page != "hub.md" && text.len() > PAGE_MAX_BYTES {
            errors.push(format!(
                "{page} is {} bytes (budget {PAGE_MAX_BYTES})",
                text.len()
            ));
        }
        for (n, line) in text.lines().enumerate() {
            let chars = line.chars().count();
            if chars > LINE_MAX_CHARS {
                errors.push(format!(
                    "{page}:{}: {chars} chars (max {LINE_MAX_CHARS})",
                    n + 1
                ));
            }
        }
    }
    if total > HUB_DOCS_MAX_BYTES {
        errors.push(format!(
            "hub docs total {total} bytes (budget {HUB_DOCS_MAX_BYTES})"
        ));
    }
    assert!(
        errors.is_empty(),
        "hub docs grew past their budget (condense, do not move):\n{}",
        errors.join("\n")
    );
}

fn links(text: &str) -> Vec<(&str, &str)> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("](") {
        let label_start = rest[..at].rfind('[').map_or(at, |i| i + 1);
        let label = &rest[label_start..at];
        let after = &rest[at + 2..];
        let Some(end) = after.find(')') else { break };
        out.push((label, &after[..end]));
        rest = &after[end..];
    }
    out
}

#[test]
fn hub_links_name_their_fw_docs_topic() {
    let mut errors = Vec::new();
    for (page, _) in PAGES {
        let dir = std::path::Path::new(page)
            .parent()
            .unwrap_or(std::path::Path::new(""));
        let text = read_doc(page);
        for (label, target) in links(&text) {
            let file = target.split('#').next().unwrap_or_default();
            if file.is_empty() || target.contains("://") {
                continue;
            }
            let joined = dir.join(file);
            let resolved = joined
                .to_string_lossy()
                .replace("hub/../", "")
                .trim_start_matches("./")
                .to_owned();
            let Some((_, topic)) = PAGES.iter().find(|(p, _)| *p == resolved) else {
                continue;
            };
            let named = label == *topic || label.starts_with(&format!("{topic}: "));
            if !named {
                errors.push(format!(
                    "{page}: [{label}]({target}) should read [{topic}...]"
                ));
            }
        }
    }
    assert!(
        errors.is_empty(),
        "hub doc links must name their fw docs topic:\n{}",
        errors.join("\n")
    );
}

#[test]
fn cli_md_hub_row_names_every_verb() {
    let cli = read_doc("cli.md");
    let row = cli
        .lines()
        .find(|l| l.starts_with("| Hub |"))
        .expect("docs/cli.md has a `| Hub |` row");
    let tree = tree();
    let missing: Vec<&str> = tree
        .get_subcommands()
        .map(clap::Command::get_name)
        .filter(|name| *name != "help" && !row.contains(&format!("`{name}`")))
        .collect();
    assert!(
        missing.is_empty(),
        "docs/cli.md `| Hub |` row misses {missing:?}"
    );
}

#[test]
fn link_scanner_reads_labels() {
    assert_eq!(
        links("a [hub-api](hub/api.md) b [x [y]](z.md#q)"),
        vec![("hub-api", "hub/api.md"), ("y]", "z.md#q")]
    );
}

#[test]
fn spec_cleanup_is_documented() {
    use crate::specs::cleanup::{BRANCH, SESSION, WORKTREE};
    let text = read_doc("hub/workflows.md");
    let line = text
        .lines()
        .find(|l| l.contains("Spec cleanup"))
        .expect("workflows.md describes the spec cleanup");
    for kind in [SESSION, WORKTREE, BRANCH] {
        assert!(
            line.contains(&format!("`{kind}`")),
            "the cleanup line misses the `{kind}` kind"
        );
    }
    assert!(
        line.contains("Kept"),
        "the cleanup line misses the Kept list"
    );
}
