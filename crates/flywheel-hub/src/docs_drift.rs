use crate::agent::{AgentPrograms, SessionKind, Traits};
use crate::config::KEYS;
use crate::reference::{
    KEY_DOCS, MACHINE_FLAGS, REMOTE_FLAGS, SECTIONS, expand, long_flags, markers, needs_entry,
    serve_flags, tree, walk,
};
use std::collections::BTreeSet;
use std::path::PathBuf;

const FRONT_DOOR_MAX_BYTES: usize = 12 * 1024;
const PAGE_MAX_BYTES: usize = 30 * 1024;
const GENERATED_MAX_BYTES: usize = 64 * 1024;
const LINE_MAX_CHARS: usize = 400;

const PAGES: [(&str, &str); 7] = [
    ("hub.md", "hub"),
    ("hub/agents.md", "hub-agents"),
    ("hub/reference.md", "hub-reference"),
    ("hub/api.md", "hub-api"),
    ("hub/security.md", "hub-security"),
    ("hub/workflows.md", "hub-workflows"),
    ("hub/internals.md", "hub-internals"),
];

const REQUIRED: [(&str, &[&str]); 3] = [
    ("hub/agents.md", &["agents"]),
    (
        "hub/reference.md",
        &["verbs", "serve-flags", "hub-toml", "keys"],
    ),
    (
        "hub/api.md",
        &[
            "routes",
            "plugin-events",
            "activity-kinds",
            "telemetry-kinds",
        ],
    ),
];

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

fn cells(row: &str) -> Vec<&str> {
    let inner = row.trim().trim_start_matches('|').trim_end_matches('|');
    inner.split(" | ").map(str::trim).collect()
}

#[test]
fn generated_sections_are_known_and_placed() {
    let mut used = BTreeSet::new();
    let mut errors = Vec::new();
    for (page, _) in PAGES {
        let text = read_doc(page);
        for name in markers(&text) {
            if !SECTIONS.contains(&name) {
                errors.push(format!("{page}: unknown generated section `{name}`"));
            }
            used.insert(name.to_owned());
        }
        let expanded = expand(&text);
        if expanded
            .lines()
            .any(|l| l.starts_with(crate::reference::MARKER_PREFIX))
        {
            errors.push(format!("{page}: a marker survived expansion"));
        }
    }
    for (page, names) in REQUIRED {
        let found = markers(&read_doc(page))
            .into_iter()
            .map(str::to_owned)
            .collect::<BTreeSet<_>>();
        for name in names {
            if !found.contains(*name) {
                errors.push(format!("{page}: no `<!-- generated: {name} -->`"));
            }
        }
    }
    for name in SECTIONS {
        if !used.contains(*name) {
            errors.push(format!("`{name}` is rendered nowhere"));
        }
    }
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}

#[test]
fn hub_docs_stay_concise() {
    let mut errors = Vec::new();
    for (page, _) in PAGES {
        let prose = read_doc(page);
        let cap = if page == "hub.md" {
            FRONT_DOOR_MAX_BYTES
        } else {
            PAGE_MAX_BYTES
        };
        if prose.len() > cap {
            errors.push(format!(
                "{page}: prose is {} bytes (budget {cap})",
                prose.len()
            ));
        }
        for (n, line) in prose.lines().enumerate() {
            let chars = line.chars().count();
            if chars > LINE_MAX_CHARS {
                errors.push(format!(
                    "{page}:{}: {chars} chars (max {LINE_MAX_CHARS})",
                    n + 1
                ));
            }
        }
        let generated = expand(&prose).len().saturating_sub(prose.len());
        if generated > GENERATED_MAX_BYTES {
            errors.push(format!(
                "{page}: generated sections are {generated} bytes (budget {GENERATED_MAX_BYTES})"
            ));
        }
    }
    assert!(
        errors.is_empty(),
        "a hub doc page grew past its budget (condense that page):\n{}",
        errors.join("\n")
    );
}

#[test]
fn conventions_hold_for_every_verb() {
    let tree = tree();
    let reference = read_doc("hub/reference.md");
    let conventions = section(&reference, "Conventions");
    let mut errors = Vec::new();
    for flag in REMOTE_FLAGS.iter().chain(MACHINE_FLAGS) {
        if !conventions.contains(&format!("--{flag}")) {
            errors.push(format!("## Conventions does not spell out --{flag}"));
        }
    }
    for (path, cmd) in walk(&tree) {
        if !needs_entry(cmd) {
            continue;
        }
        let state_dir = long_flags(cmd).contains("state-dir");
        if state_dir == matches!(path.as_str(), "report" | "role") {
            errors.push(format!(
                "`fw hub {path}`: --state-dir {} (the Conventions say every verb but report and role takes it)",
                if state_dir { "present" } else { "absent" }
            ));
        }
    }
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}

#[test]
fn key_docs_cover_every_hub_toml_key() {
    let tree = tree();
    let serve = serve_flags(&tree);
    let keys: BTreeSet<&str> = KEYS.iter().map(|(k, _)| *k).collect();
    let documented: BTreeSet<&str> = KEY_DOCS.iter().map(|(k, _, _)| *k).collect();
    let mut errors = Vec::new();
    for key in keys.difference(&documented) {
        errors.push(format!("`{key}` has no reference::KEY_DOCS row"));
    }
    for key in documented.difference(&keys) {
        errors.push(format!("reference::KEY_DOCS `{key}` is not a hub.toml key"));
    }
    let mut flags_used = BTreeSet::new();
    for (key, flag, _) in KEY_DOCS {
        if flag.is_empty() {
            continue;
        }
        let name = flag.trim_start_matches("--").to_owned();
        if !serve.contains(&name) {
            errors.push(format!("`{key}`: {flag} is not a serve flag"));
        }
        flags_used.insert(name);
    }
    for flag in serve.difference(&flags_used) {
        if flag != "notify-url" {
            errors.push(format!(
                "serve flag --{flag} maps to no reference::KEY_DOCS row"
            ));
        }
    }
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}

#[test]
fn api_prose_names_only_mounted_routes_and_known_events() {
    let api = read_doc("hub/api.md");
    let routes = crate::reference::routes();
    let mut errors = Vec::new();
    for row in api.lines().filter(|l| l.starts_with("| ")) {
        let cells = cells(row);
        if cells.len() < 3 || !cells[1].starts_with("`/") {
            continue;
        }
        let path = cells[1]
            .trim_start_matches('`')
            .split(['`', '[', '?'])
            .next()
            .unwrap_or_default();
        if !routes.contains_key(path) {
            errors.push(format!("`{path}` is described but not mounted"));
        }
    }
    let events = section(&api, "Plugins");
    for row in events.lines().filter_map(|row| row.strip_prefix("| `")) {
        let event = row.split('`').next().unwrap_or_default();
        if !crate::plugins::EVENTS.contains(&event) {
            errors.push(format!(
                "plugin event `{event}` is described but not emitted"
            ));
        }
    }
    assert!(
        errors.is_empty(),
        "docs/hub/api.md describes what the code no longer has:\n{}",
        errors.join("\n")
    );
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
    for page in [
        "agents",
        "reference",
        "api",
        "security",
        "workflows",
        "internals",
    ] {
        assert!(
            front.contains(&format!("(hub/{page}.md")),
            "docs/hub.md links no hub/{page}.md"
        );
    }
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
        "hub/agents.md",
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

fn agent_rows(page: &str) -> Vec<Vec<&str>> {
    page.lines()
        .filter(|line| line.starts_with("| ") && !line.contains("| Claude Code |"))
        .map(cells)
        .collect()
}

#[test]
fn every_agent_gap_names_the_vendor_or_flywheel() {
    let page = read_doc("hub/agents.md");
    let programs = AgentPrograms::default();
    let mut errors = Vec::new();
    for row in agent_rows(&page) {
        if row.len() != 1 + SessionKind::agents().count() {
            errors.push(format!("{row:?}: not one cell per agent"));
            continue;
        }
        for (kind, cell) in SessionKind::agents().zip(&row[1..]) {
            if *cell == "yes" || (cell.starts_with("yes (") && cell.ends_with(')')) {
                continue;
            }
            let cause = cell
                .strip_prefix("no: ")
                .or_else(|| cell.strip_prefix("partial: "));
            let names = [
                kind.traits().label,
                programs.program(kind).unwrap_or_default(),
                "Flywheel",
            ];
            if !cause.is_some_and(|cause| names.iter().any(|name| cause.starts_with(name))) {
                errors.push(format!(
                    "`{}`, {}: {cell:?} (write yes, or no/partial: a cause that opens with {})",
                    row[0],
                    kind.traits().label,
                    names.join(" or ")
                ));
            }
        }
    }
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}

#[test]
fn agent_page_agrees_with_the_traits() {
    let page = read_doc("hub/agents.md");
    let rows = agent_rows(&page);
    type Declared = fn(&Traits) -> bool;
    let declared: [(&str, Declared); 4] = [
        ("Several logins", |t| t.takes_account),
        (
            "Default model per role (`sessions.worker_model`, `specs.models`)",
            |t| t.takes_hub_models,
        ),
        ("Refuse one, and the turn goes on", |t| !t.no_ends_turn),
        ("Cost", |t| !t.cost_from_prices),
    ];
    let mut errors = Vec::new();
    for (name, holds) in declared {
        let Some(row) = rows.iter().find(|row| row[0] == name) else {
            errors.push(format!("no `{name}` row"));
            continue;
        };
        for (kind, cell) in SessionKind::agents().zip(&row[1..]) {
            let has = holds(kind.traits());
            if cell.starts_with(if has { "no" } else { "yes" }) {
                errors.push(format!(
                    "`{name}`, {}: the page says {cell:?}, the traits say {has}",
                    kind.traits().label
                ));
            }
        }
    }
    assert!(
        errors.is_empty(),
        "docs/hub/agents.md disagrees with agent::Traits:\n{}",
        errors.join("\n")
    );
}

#[test]
fn link_scanner_reads_labels() {
    assert_eq!(
        links("a [hub-api](hub/api.md) b [x [y]](z.md#q)"),
        vec![("hub-api", "hub/api.md"), ("y]", "z.md#q")]
    );
}
