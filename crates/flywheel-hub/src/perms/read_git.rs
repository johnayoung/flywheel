use super::shell::Word;
use crate::git::git_answer;
use std::path::Path;

const LOG_NAMES: &[&str] = &[
    "oneline",
    "short",
    "medium",
    "full",
    "fuller",
    "reference",
    "email",
    "mboxrd",
    "raw",
];

const LOG_LETTERS: &str = "nHhTtPpdDSesfbBNm";
const LOG_PEOPLE: &str = "nNeElLdDrtiIsh";
const LOG_COLORS: &[&str] = &["Cred", "Cgreen", "Cblue", "Creset"];
const LOG_LAYOUTS: &[&str] = &[
    "C(", "w(", "<(", "<|(", ">(", ">|(", ">>(", ">>|(", "><(", "><|(",
];

const FIELDS: &[&str] = &[
    "HEAD",
    "align",
    "ahead-behind",
    "author",
    "authordate",
    "authoremail",
    "authorname",
    "body",
    "color",
    "committer",
    "committerdate",
    "committeremail",
    "committername",
    "contents",
    "creator",
    "creatordate",
    "deltabase",
    "else",
    "end",
    "eolattr",
    "eolinfo",
    "if",
    "numparent",
    "object",
    "objectmode",
    "objectname",
    "objectsize",
    "objecttype",
    "parent",
    "path",
    "push",
    "refname",
    "rest",
    "stage",
    "subject",
    "symref",
    "tag",
    "tagger",
    "taggerdate",
    "taggeremail",
    "taggername",
    "then",
    "tree",
    "type",
    "upstream",
    "worktreepath",
];

const LFS: &[&str] = &[
    "git-lfs clean -- %f",
    "git-lfs smudge -- %f",
    "git-lfs smudge --skip -- %f",
    "git-lfs filter-process",
    "git-lfs filter-process --skip",
];

fn hex_escape(text: &str) -> Option<&str> {
    let code = text.get(..2)?;
    code.chars()
        .all(|c| c.is_ascii_hexdigit())
        .then(|| &text[2..])
}

fn after_log_placeholder(text: &str) -> Option<&str> {
    if let Some(rest) = text.strip_prefix('%') {
        return Some(rest);
    }
    let text = text.strip_prefix(['+', '-', ' ']).unwrap_or(text);
    if let Some(rest) = LOG_COLORS.iter().find_map(|c| text.strip_prefix(c)) {
        return Some(rest);
    }
    if let Some(rest) = LOG_LAYOUTS.iter().find_map(|l| text.strip_prefix(l)) {
        let (inner, rest) = rest.split_once(')')?;
        return inner
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || " ,#:-".contains(c))
            .then_some(rest);
    }
    let mut chars = text.chars();
    let known = match chars.next()? {
        'x' => return hex_escape(chars.as_str()),
        'a' | 'c' => LOG_PEOPLE.contains(chars.next()?),
        'g' => "DdnNeEs".contains(chars.next()?),
        letter => LOG_LETTERS.contains(letter),
    };
    known.then_some(chars.as_str())
}

fn only_known(value: &str, after: fn(&str) -> Option<&str>) -> bool {
    let mut rest = value;
    while let Some((_, at)) = rest.split_once('%') {
        match after(at) {
            Some(next) => rest = next,
            None => return false,
        }
    }
    true
}

fn log_format(value: &str) -> bool {
    let given = value
        .strip_prefix("format:")
        .or_else(|| value.strip_prefix("tformat:"));
    match given {
        Some(format) => only_known(format, after_log_placeholder),
        None => {
            LOG_NAMES.contains(&value)
                || (value.contains('%') && only_known(value, after_log_placeholder))
        }
    }
}

fn is_field(text: &str) -> bool {
    let text = text.strip_prefix('*').unwrap_or(text);
    let (name, detail) = text.split_once(':').unwrap_or((text, ""));
    FIELDS.contains(&name) && !detail.contains("signature") && !detail.contains(['%', '('])
}

fn after_field(text: &str) -> Option<&str> {
    if let Some(rest) = text.strip_prefix('%') {
        return Some(rest);
    }
    let Some(field) = text.strip_prefix('(') else {
        return hex_escape(text);
    };
    let (inner, rest) = field.split_once(')')?;
    is_field(inner).then_some(rest)
}

fn ref_order(value: &str) -> bool {
    let value = value.strip_prefix('-').unwrap_or(value);
    let field = value
        .strip_prefix("version:")
        .or_else(|| value.strip_prefix("v:"))
        .unwrap_or(value);
    is_field(field)
}

pub fn value_is_harmless(verb: &str, option: &str, value: &str) -> bool {
    match option {
        "format" | "pretty" if matches!(verb, "log" | "show" | "rev-list" | "shortlog") => {
            log_format(value)
        }
        "format" | "batch" | "batch-check" => only_known(value, after_field),
        "sort" => ref_order(value),
        _ => true,
    }
}

#[derive(Debug, Clone, Default)]
pub struct Settings {
    entries: Vec<(String, String)>,
    index_hook: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Runs {
    Nothing,
    Unless(&'static str),
    Something,
}

impl Settings {
    pub fn read(dir: &Path) -> Result<Self, String> {
        let mut settings = Self::listed(dir, &["config", "--null", "--list"])?;
        if let Some(program) = std::env::var_os("GIT_EXTERNAL_DIFF") {
            let program = program.to_string_lossy().into_owned();
            settings.entries.push(("diff.external".into(), program));
        }
        Ok(settings)
    }

    #[cfg(test)]
    pub fn read_local(dir: &Path) -> Result<Self, String> {
        Self::listed(dir, &["config", "--local", "--null", "--list"])
    }

    fn listed(dir: &Path, list: &[&str]) -> Result<Self, String> {
        if !dir.is_dir() {
            return Ok(Self::default());
        }
        let (read, listing) = git_answer(dir, list)?;
        if !read {
            return Err("git cannot read its settings here".into());
        }
        let hook = git_answer(dir, &["rev-parse", "--git-path", "hooks/post-index-change"]);
        let index_hook = matches!(hook, Ok((true, path)) if dir.join(&path).exists());
        Ok(Self::parse(&listing, index_hook))
    }

    fn parse(listing: &str, index_hook: bool) -> Self {
        let entries = listing
            .split('\0')
            .filter(|entry| !entry.is_empty())
            .map(|entry| {
                let (key, value) = entry.split_once('\n').unwrap_or((entry, "true"));
                (key.to_owned(), value.to_owned())
            })
            .collect();
        Self {
            entries,
            index_hook,
        }
    }

    fn any(&self, section: &str, name: &str, counts: fn(&str) -> bool) -> bool {
        self.entries.iter().any(|(key, value)| {
            key.strip_prefix(section)
                .and_then(|rest| rest.strip_suffix(name))
                .is_some_and(|middle| middle.is_empty() || middle.ends_with('.'))
                && counts(value)
        })
    }

    pub fn runs(&self, globals: &[&str], verb: &str, args: &[Word]) -> Runs {
        let options = args.iter().position(|word| word.text == "--");
        let args = &args[..options.unwrap_or(args.len())];
        let has = |flag: &str| args.iter().any(|word| word.text == flag);
        let locks = !globals.contains(&"--no-optional-locks");
        let paged = self.any("core.", "pager", is_program)
            || self
                .entries
                .iter()
                .any(|(key, value)| key.starts_with("pager.") && !is_false(value));
        if paged && !globals.contains(&"--no-pager") {
            return Runs::Unless("git --no-pager");
        }
        if self.any("core.", "fsmonitor", is_program)
            || self.any("remote.", "promisor", |value| !is_false(value))
            || self.any("remote.", "partialclonefilter", |_| true)
            || self.any("extensions.", "partialclone", |_| true)
        {
            return Runs::Something;
        }
        let converts = matches!(
            verb,
            "status" | "diff" | "blame" | "describe" | "ls-files" | "grep"
        );
        if converts
            && ["clean", "smudge", "process"]
                .iter()
                .any(|name| self.any("filter.", name, |v| is_program(v) && !LFS.contains(&v)))
        {
            return Runs::Something;
        }
        let hooked =
            self.index_hook || self.any("hook.", "event", |event| event == "post-index-change");
        if hooked {
            match verb {
                "status" if locks => return Runs::Unless("git --no-optional-locks"),
                "diff" | "describe" => return Runs::Something,
                _ => {}
            }
        }
        if verb == "diff"
            && (self.any("diff.", "external", is_program)
                || self.any("diff.", "command", is_program))
            && !has("--no-ext-diff")
        {
            return Runs::Unless("--no-ext-diff");
        }
        if matches!(verb, "diff" | "log" | "show" | "blame")
            && self.any("diff.", "textconv", is_program)
            && !has("--no-textconv")
        {
            return Runs::Unless("--no-textconv");
        }
        if matches!(verb, "log" | "show") {
            if self.any("log.", "showsignature", |value| !is_false(value))
                && !has("--no-show-signature")
            {
                return Runs::Unless("--no-show-signature");
            }
            if self.any("format.", "pretty", |value| !log_format(value))
                && !args.iter().any(|word| {
                    word.text == "--oneline"
                        || word.text.starts_with("--format=")
                        || word.text.starts_with("--pretty=")
                })
            {
                return Runs::Unless("--format=");
            }
        }
        Runs::Nothing
    }
}

fn is_false(value: &str) -> bool {
    ["", "false", "no", "off", "0"].contains(&value.to_ascii_lowercase().as_str())
}

fn is_program(value: &str) -> bool {
    !is_false(value)
        && !["true", "yes", "on", "1", "cat"].contains(&value.to_ascii_lowercase().as_str())
}
