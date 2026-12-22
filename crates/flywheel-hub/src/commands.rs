use serde::{Deserialize, Serialize};

pub const MAX_BLOCK_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fenced {
    pub lang: Option<String>,
    pub text: String,
    pub closed: bool,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Fence {
    ch: u8,
    len: usize,
    indent: usize,
}

pub(crate) fn opening_fence(line: &str) -> Option<(Fence, &str)> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    let rest = &line[indent..];
    let ch = *rest.as_bytes().first()?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let len = rest.bytes().take_while(|&b| b == ch).count();
    if len < 3 {
        return None;
    }
    let info = &rest[len..];
    if ch == b'`' && info.contains('`') {
        return None;
    }
    Some((Fence { ch, len, indent }, info.trim()))
}

pub(crate) fn closes(line: &str, fence: Fence) -> bool {
    let rest = line.trim_start_matches(' ');
    let len = rest.bytes().take_while(|&b| b == fence.ch).count();
    len >= fence.len && rest[len..].trim().is_empty()
}

fn dedent(line: &str, n: usize) -> &str {
    let spaces = line.len() - line.trim_start_matches(' ').len();
    &line[spaces.min(n)..]
}

pub fn fenced_blocks(markdown: &str) -> Vec<Fenced> {
    let mut blocks = Vec::new();
    let mut open: Option<(Fence, Option<String>, Vec<&str>)> = None;
    for raw in markdown.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        match &mut open {
            None => {
                if let Some((fence, info)) = opening_fence(line) {
                    let lang = info
                        .split_whitespace()
                        .next()
                        .map(|w| w.trim_matches(|c| c == '{' || c == '}' || c == '.'))
                        .filter(|w| !w.is_empty())
                        .map(str::to_ascii_lowercase);
                    open = Some((fence, lang, Vec::new()));
                }
            }
            Some((fence, lang, lines)) => {
                if closes(line, *fence) {
                    blocks.push(Fenced {
                        lang: lang.take(),
                        text: lines.join("\n"),
                        closed: true,
                    });
                    open = None;
                } else {
                    lines.push(dedent(raw, fence.indent));
                }
            }
        }
    }
    if let Some((_, lang, mut lines)) = open {
        if lines.last() == Some(&"") {
            lines.pop();
        }
        if !lines.iter().all(|l| l.trim().is_empty()) {
            blocks.push(Fenced {
                lang,
                text: lines.join("\n"),
                closed: false,
            });
        }
    }
    blocks
}

pub fn bang_spans(markdown: &str) -> Vec<Fenced> {
    let mut spans = Vec::new();
    let mut open: Option<Fence> = None;
    let mut prose: Vec<&str> = Vec::new();
    let flush = |prose: &mut Vec<&str>, spans: &mut Vec<Fenced>| {
        if !prose.is_empty() {
            code_spans(&prose.join("\n"), spans);
            prose.clear();
        }
    };
    for raw in markdown.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        match open {
            None => {
                if let Some((fence, _)) = opening_fence(line) {
                    flush(&mut prose, &mut spans);
                    open = Some(fence);
                } else {
                    prose.push(line);
                }
            }
            Some(fence) => {
                if closes(line, fence) {
                    open = None;
                }
            }
        }
    }
    flush(&mut prose, &mut spans);
    spans
}

fn code_spans(prose: &str, spans: &mut Vec<Fenced>) {
    let bytes = prose.as_bytes();
    let run_at = |i: usize| bytes[i..].iter().take_while(|&&b| b == b'`').count();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] != b'`' {
            i += 1;
            continue;
        }
        let len = run_at(i);
        let start = i + len;
        let mut j = start;
        let mut end = None;
        while j < bytes.len() {
            if bytes[j] == b'`' {
                let run = run_at(j);
                if run == len {
                    end = Some(j);
                    break;
                }
                j += run;
            } else {
                j += 1;
            }
        }
        let Some(end) = end else {
            i = start;
            continue;
        };
        let content = prose[start..end].replace('\n', " ");
        let content = match content.strip_prefix(' ').and_then(|c| c.strip_suffix(' ')) {
            Some(inner) if !content.trim().is_empty() => inner.to_owned(),
            _ => content,
        };
        if let Some(rest) = content.strip_prefix("! ") {
            let rest = rest.trim();
            if !rest.is_empty() && !rest.starts_with('<') && content.len() <= MAX_BLOCK_BYTES {
                spans.push(Fenced {
                    lang: None,
                    text: content.trim_end().to_owned(),
                    closed: true,
                });
            }
        }
        i = end + len;
    }
}

fn bang_line(line: &str) -> Option<&str> {
    let rest = line.trim_start().strip_prefix('!')?;
    let command = rest.strip_prefix(' ').unwrap_or(rest);
    (!command.trim().is_empty() && !rest.starts_with('=')).then_some(command)
}

const SHELL_LANGS: &[&str] = &[
    "bash",
    "sh",
    "zsh",
    "shell",
    "console",
    "shell-session",
    "shellsession",
    "sh-session",
    "fish",
    "ksh",
];

const CONSOLE_LANGS: &[&str] = &["console", "shell-session", "shellsession", "sh-session"];

const COMMAND_WORDS: &[&str] = &[
    "./gradlew",
    "[",
    "agy",
    "alias",
    "apt",
    "apt-get",
    "asdf",
    "awk",
    "aws",
    "az",
    "base64",
    "basename",
    "bash",
    "bat",
    "brew",
    "bun",
    "bundle",
    "bunx",
    "cargo",
    "cat",
    "cd",
    "chgrp",
    "chmod",
    "chown",
    "clang",
    "claude",
    "cmake",
    "codex",
    "composer",
    "conda",
    "cp",
    "createdb",
    "crontab",
    "curl",
    "cut",
    "deno",
    "df",
    "diff",
    "dig",
    "dirname",
    "dnf",
    "docker",
    "docker-compose",
    "doctl",
    "dotnet",
    "dropdb",
    "du",
    "echo",
    "env",
    "eslint",
    "eval",
    "exec",
    "export",
    "fd",
    "ffmpeg",
    "find",
    "fish",
    "flyctl",
    "flywheel",
    "for",
    "fw",
    "gawk",
    "gcc",
    "gcloud",
    "gem",
    "gh",
    "git",
    "go",
    "gradle",
    "grep",
    "gunzip",
    "gzip",
    "head",
    "helm",
    "heroku",
    "java",
    "javac",
    "journalctl",
    "jq",
    "kill",
    "killall",
    "kubectl",
    "launchctl",
    "less",
    "ln",
    "ls",
    "lsof",
    "make",
    "md5sum",
    "meson",
    "minikube",
    "mise",
    "mkdir",
    "mktemp",
    "mongosh",
    "mount",
    "mv",
    "mvn",
    "mypy",
    "mysql",
    "nano",
    "nc",
    "netstat",
    "ninja",
    "nix",
    "node",
    "nohup",
    "npm",
    "npx",
    "nvm",
    "ollama",
    "openssl",
    "pacman",
    "pbcopy",
    "pbpaste",
    "perl",
    "pg_dump",
    "pgrep",
    "php",
    "ping",
    "pip",
    "pip3",
    "pipx",
    "pkill",
    "pnpm",
    "podman",
    "poetry",
    "prettier",
    "printf",
    "ps",
    "psql",
    "pwd",
    "pyenv",
    "pytest",
    "python",
    "python3",
    "rails",
    "rake",
    "readlink",
    "realpath",
    "redis-cli",
    "rg",
    "rm",
    "rsync",
    "ruby",
    "ruff",
    "rustc",
    "rustup",
    "scp",
    "sed",
    "set",
    "sh",
    "sha256sum",
    "sleep",
    "sort",
    "source",
    "sqlite3",
    "ssh",
    "stat",
    "sudo",
    "supabase",
    "swift",
    "systemctl",
    "tac",
    "tail",
    "tailscale",
    "tar",
    "tee",
    "terraform",
    "test",
    "tmux",
    "touch",
    "tox",
    "tr",
    "tree",
    "tsc",
    "uname",
    "uniq",
    "unset",
    "unzip",
    "uv",
    "uvx",
    "vercel",
    "vim",
    "wc",
    "wget",
    "which",
    "while",
    "whoami",
    "wl-copy",
    "wrangler",
    "xargs",
    "xclip",
    "xcodebuild",
    "xz",
    "yarn",
    "yq",
    "zip",
    "zsh",
];

pub fn is_shell(lang: Option<&str>, text: &str) -> bool {
    match lang {
        Some(lang) => SHELL_LANGS.contains(&lang),
        None => looks_like_command(text),
    }
}

fn looks_like_command(text: &str) -> bool {
    let Some(first) = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))
    else {
        return false;
    };
    if bang_line(first).is_some() {
        return true;
    }
    let first = first.strip_prefix("$ ").unwrap_or(first);
    let mut words = first.split_whitespace();
    let mut word = words.next().unwrap_or_default();
    while is_assignment(word) {
        match words.next() {
            Some(next) => word = next,
            None => return true,
        }
    }
    COMMAND_WORDS.contains(&word)
        || word.starts_with("./")
        || word.starts_with("~/")
        || (word.starts_with('/') && word.len() > 1 && !word.starts_with("//"))
        || word.ends_with(".sh")
}

fn is_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub fn copyable(lang: Option<&str>, text: &str) -> String {
    let prompted = |l: &str| l == "$" || l.starts_with("$ ");
    let lines: Vec<&str> = text.split('\n').collect();
    let first_prompted = || {
        lines
            .iter()
            .find(|l| !l.trim().is_empty())
            .is_some_and(|l| prompted(l))
    };
    let shellish = lang.is_none_or(|l| SHELL_LANGS.contains(&l) && !CONSOLE_LANGS.contains(&l));
    let commands = || {
        lines
            .iter()
            .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
    };
    if shellish && commands().next().is_some() && commands().all(|l| bang_line(l).is_some()) {
        return lines
            .iter()
            .map(|l| bang_line(l).unwrap_or(l))
            .collect::<Vec<_>>()
            .join("\n");
    }
    let console = match lang {
        Some(lang) if CONSOLE_LANGS.contains(&lang) => true,
        Some(lang) if SHELL_LANGS.contains(&lang) => first_prompted(),
        Some(_) => false,
        None => first_prompted(),
    };
    if !console || !lines.iter().any(|l| prompted(l)) {
        return text.to_owned();
    }
    let mut kept: Vec<Option<&str>> = Vec::with_capacity(lines.len());
    let mut previous: Option<bool> = None;
    for line in &lines {
        let command = if *line == "$" {
            Some("")
        } else if let Some(rest) = line.strip_prefix("$ ") {
            Some(rest)
        } else if previous == Some(true) {
            Some(line.strip_prefix("> ").unwrap_or(line))
        } else if previous.is_some() && (line.starts_with("> ") || *line == ">") {
            Some(line.strip_prefix("> ").unwrap_or(""))
        } else {
            None
        };
        previous = command.map(|c| c.ends_with('\\'));
        kept.push(command);
    }
    let blank = |i: usize| lines[i].trim().is_empty() && kept[i].is_none();
    let mut out: Vec<&str> = Vec::new();
    for (i, line) in kept.iter().enumerate() {
        match line {
            Some(command) => out.push(command),
            None if blank(i) => {
                let before = (0..i).rev().find(|&j| !blank(j));
                let after = (i + 1..lines.len()).find(|&j| !blank(j));
                let command = |j: Option<usize>| j.is_some_and(|j| kept[j].is_some());
                if command(before) && command(after) {
                    out.push("");
                }
            }
            None => {}
        }
    }
    out.join("\n")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandSource {
    Transcript,
    Rollout,
    Notify,
    Hook,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Command {
    pub seq: u64,
    pub conversation: Option<String>,
    pub message_id: String,
    pub timestamp: Option<String>,
    pub block_index: usize,
    pub lang: Option<String>,
    pub shell: bool,
    pub text: String,
    pub command: String,
    pub source: CommandSource,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocks(md: &str) -> Vec<(Option<String>, String, bool)> {
        fenced_blocks(md)
            .into_iter()
            .map(|b| (b.lang, b.text, b.closed))
            .collect()
    }

    #[test]
    fn extracts_exact_block_text_with_languages() {
        let md = "Run this:\n\n```bash\ncat <<'EOF' > /tmp/x\n  indented $HOME\n\tTab\nEOF\n```\n\nthen\n~~~ Python title=\"a\"\nprint(1)\n~~~\n";
        assert_eq!(
            blocks(md),
            vec![
                (
                    Some("bash".into()),
                    "cat <<'EOF' > /tmp/x\n  indented $HOME\n\tTab\nEOF".into(),
                    true
                ),
                (Some("python".into()), "print(1)".into(), true),
            ]
        );
    }

    #[test]
    fn fences_follow_commonmark_rules() {
        let md = "use ```x``` inline\n````md\n```bash\nls\n```\n`````\n";
        assert_eq!(
            blocks(md),
            vec![(Some("md".into()), "```bash\nls\n```".into(), true)]
        );
        let md = "```\na\n``` not\nb\n```";
        assert_eq!(blocks(md), vec![(None, "a\n``` not\nb".into(), true)]);
        assert_eq!(
            blocks("```sh\necho hi\n"),
            vec![(Some("sh".into()), "echo hi".into(), false)]
        );
        assert!(blocks("text\n```sh\n").is_empty());
        assert_eq!(blocks("```\n```"), vec![(None, String::new(), true)]);
    }

    #[test]
    fn list_nested_blocks_lose_only_the_fence_indent() {
        let md = "1. Install:\n   ```bash\n   cargo install fw \\\n     --locked\n   ```\n";
        assert_eq!(
            blocks(md),
            vec![(
                Some("bash".into()),
                "cargo install fw \\\n  --locked".into(),
                true
            )]
        );
    }

    #[test]
    fn crlf_text_keeps_its_carriage_returns_in_content() {
        assert_eq!(
            blocks("```sh\r\necho a\r\n```\r\n"),
            vec![(Some("sh".into()), "echo a\r".into(), true)]
        );
    }

    #[test]
    fn classifies_shell_blocks() {
        for lang in ["bash", "sh", "zsh", "shell", "console", "fish"] {
            assert!(is_shell(Some(lang), "anything"), "{lang}");
        }
        assert!(!is_shell(Some("rust"), "cargo build"));
        assert!(!is_shell(Some("json"), "{}"));
        for text in [
            "git status",
            "$ cargo test",
            "# build it\nmake",
            "RUST_LOG=debug cargo run",
            "FOO=1",
            "./scripts/check.sh",
            "~/bin/tool --x",
            "/usr/bin/env python3",
            "deploy.sh prod",
            "sudo systemctl restart x",
        ] {
            assert!(is_shell(None, text), "{text:?}");
        }
        for text in [
            "",
            "# only a comment",
            "fn main() {}",
            "{\"a\": 1}",
            "error: could not compile",
            "The quick brown fox",
            "// comment",
            "= not an assignment",
        ] {
            assert!(!is_shell(None, text), "{text:?}");
        }
    }

    #[test]
    fn console_blocks_copy_only_their_commands() {
        assert_eq!(
            copyable(Some("console"), "$ cd x\n$ make\n$"),
            "cd x\nmake\n"
        );
        assert_eq!(copyable(None, "$ ls\n\n$ pwd"), "ls\n\npwd");
        assert_eq!(
            copyable(Some("console"), "$ echo \"hello\"\nhello\n$ pwd"),
            "echo \"hello\"\npwd"
        );
        assert_eq!(
            copyable(None, "$ ls\nfile.txt\n\nother.txt\n\n$ pwd\n/tmp"),
            "ls\npwd"
        );
        assert_eq!(
            copyable(
                Some("console"),
                "$ cargo build \\\n    --release\nCompiling\n$ cat <<EOF > f\n> a b\n> EOF\n$ wc -l f\n1 f"
            ),
            "cargo build \\\n    --release\ncat <<EOF > f\na b\nEOF\nwc -l f"
        );
        assert_eq!(
            copyable(Some("sh"), "$ git status --short"),
            "git status --short"
        );
        assert_eq!(copyable(Some("bash"), "$ ls\nx\n$ pwd"), "ls\npwd");
        assert_eq!(copyable(Some("console"), "ls\nfile"), "ls\nfile");
        assert_eq!(copyable(Some("bash"), "ls\n$ pwd"), "ls\n$ pwd");
        assert_eq!(copyable(Some("python"), "$ ls"), "$ ls");
        assert_eq!(copyable(None, "ls\n$ pwd"), "ls\n$ pwd");
        assert_eq!(copyable(None, "$HOME/bin/x"), "$HOME/bin/x");
        assert_eq!(copyable(Some("console"), ""), "");
    }

    #[test]
    fn bang_commands_are_shell_and_copy_without_the_bang() {
        assert!(is_shell(None, "! gcloud auth login"));
        assert!(is_shell(None, "!some-local-tool --flag"));
        assert!(!is_shell(None, "!= 3"));
        assert!(!is_shell(Some("rust"), "! x"));
        assert_eq!(copyable(None, "! gcloud auth login"), "gcloud auth login");
        assert_eq!(
            copyable(Some("bash"), "# log in\n!gh auth login\n\n! gh auth status"),
            "# log in\ngh auth login\n\ngh auth status"
        );
        assert_eq!(copyable(None, "! ls\npwd"), "! ls\npwd");
        assert_eq!(copyable(Some("python"), "! ls"), "! ls");
    }

    #[test]
    fn bang_spans_find_inline_in_session_commands() {
        let texts = |md: &str| {
            bang_spans(md)
                .into_iter()
                .map(|b| b.text)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            texts("Run `! gcloud auth login` here, then `` ! echo `x` ``.\nAlso `ls` and `!=`."),
            vec!["! gcloud auth login", "! echo `x`"]
        );
        assert!(texts("```\n`! ls`\n```\ntype `! <command>`, \\`! no` and `! open").is_empty());
        assert_eq!(texts("try `! cargo\ntest` now"), vec!["! cargo test"]);
        assert!(
            bang_spans("`! ls`")
                .iter()
                .all(|b| b.lang.is_none() && b.closed)
        );
    }

    #[test]
    fn common_first_words_classify_untagged_blocks() {
        for text in [
            "bash -c 'echo hi'",
            "sh install.sh",
            "zsh -l",
            "sort -u a | wc -l",
            "diff a b",
            "[ -f x ] && echo y",
            "test -d x",
            "openssl rand -hex 32",
        ] {
            assert!(is_shell(None, text), "{text:?}");
        }
    }
}
