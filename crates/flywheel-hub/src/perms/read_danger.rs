use super::shell::Word;

struct Danger {
    long: &'static [&'static str],
    short: &'static str,
    harmless: &'static [&'static str],
    single_dash: bool,
}

const NONE: Danger = Danger {
    long: &[],
    short: "",
    harmless: &[],
    single_dash: false,
};

const FIND: Danger = Danger {
    long: &[
        "delete",
        "exec",
        "execdir",
        "files0-from",
        "fls",
        "fprint",
        "fprint0",
        "fprintf",
        "fprintx",
        "ok",
        "okdir",
        "rm",
    ],
    harmless: &["o"],
    single_dash: true,
    ..NONE
};

const GIT: Danger = Danger {
    long: &[
        "alternate-refs",
        "config-env",
        "exec",
        "exec-path",
        "ext-diff",
        "ext-grep",
        "filters",
        "help",
        "open-files-in-pager",
        "output",
        "output-directory",
        "paginate",
        "receive-pack",
        "show-signature",
        "textconv",
        "upload-pack",
        "web",
    ],
    harmless: &["text"],
    ..NONE
};

fn danger(program: &str, verb: Option<&str>) -> Danger {
    match program {
        "find" => FIND,
        "git" => Danger {
            short: if verb == Some("grep") { "O" } else { "" },
            ..GIT
        },
        "sort" => Danger {
            long: &[
                "compress-program",
                "files0-from",
                "output",
                "temporary-directory",
            ],
            short: "oT",
            ..NONE
        },
        "grep" | "egrep" | "fgrep" => Danger {
            long: &["config", "filter", "pager", "query", "save-config", "view"],
            short: "Q",
            ..NONE
        },
        "rg" => Danger {
            long: &["hostname-bin", "pre", "pre-glob", "search-zip"],
            short: "z",
            ..NONE
        },
        "diff" => Danger {
            long: &["paginate"],
            short: "l",
            ..NONE
        },
        "sed" => Danger {
            long: &["expression", "file", "in-place"],
            short: "Eefi",
            ..NONE
        },
        _ => NONE,
    }
}

impl Danger {
    fn names(&self, name: &str) -> bool {
        !name.is_empty()
            && !self.harmless.contains(&name)
            && self.long.iter().any(|bad| {
                bad.starts_with(name)
                    || name
                        .strip_prefix(bad)
                        .is_some_and(|rest| rest.starts_with('-'))
            })
    }

    fn holds(&self, text: &str) -> bool {
        let Some(option) = text.strip_prefix('-') else {
            return false;
        };
        if option.starts_with("--") {
            return true;
        }
        let long = option.strip_prefix('-');
        let name = long.unwrap_or(option);
        let name = name.split_once('=').map_or(name, |(name, _)| name);
        let single = long.is_none();
        (single && option.contains(|c| self.short.contains(c)))
            || ((!single || self.single_dash) && self.names(name))
    }
}

pub fn no_dangerous_word(program: &str, verb: Option<&str>, args: &[Word]) -> Result<(), String> {
    let danger = danger(program, verb);
    match args.iter().find(|word| danger.holds(&word.text)) {
        Some(word) => Err(format!(
            "{} is or could be read as an option that writes or runs something",
            word.text
        )),
        None => Ok(()),
    }
}

const SHELL: &str = "a redirect, a substitution, an expansion or a comment";

pub fn plain_shell(line: &str) -> Result<String, String> {
    let refuse = || Err(SHELL.to_owned());
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    let mut quoted = false;
    while let Some(c) = chars.next() {
        let next = chars.peek().copied();
        if c.is_control() && !matches!(c, '\n' | '\t') {
            return Err("a control character".into());
        }
        match c {
            '\\' => match next {
                Some('\n') if !quoted && (out.is_empty() || out.ends_with([' ', '\t', '\n'])) => {
                    chars.next();
                    out.push(' ');
                    continue;
                }
                None | Some('\n') => return Err("a line continued inside a word".into()),
                Some(escaped) => {
                    chars.next();
                    out.push(c);
                    out.push(escaped);
                    continue;
                }
            },
            '`' => return refuse(),
            '$' if next.is_some_and(|n| "({[\\".contains(n)) => return refuse(),
            '$' if !quoted && matches!(next, Some('\'' | '"')) => return refuse(),
            '"' => quoted = !quoted,
            _ if quoted => {}
            '\'' => {
                out.push(c);
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(inner) => out.push(inner),
                        None => return Err("an unterminated ' quote".into()),
                    }
                }
            }
            '(' | ')' | '{' | '}' | '<' | '#' => return refuse(),
            '^' if out.is_empty() || out.ends_with([' ', '\t', '\n', ';', '&', '|']) => {
                return Err("an unquoted leading ^: quote it".into());
            }
            '>' => {
                let from = out.trim_end_matches(['1', '2']);
                let joins = out.len() - from.len() <= 1
                    && (from.is_empty() || from.ends_with([' ', '\t']))
                    && chars.next() == Some('&')
                    && chars.next_if(|fd| matches!(fd, '1' | '2')).is_some()
                    && chars.peek().is_none_or(|after| " \t\n;|&".contains(*after));
                if !joins {
                    return refuse();
                }
                out.truncate(from.len());
                continue;
            }
            _ => {}
        }
        out.push(c);
    }
    Ok(out)
}
