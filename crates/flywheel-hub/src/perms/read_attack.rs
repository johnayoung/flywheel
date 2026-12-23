use super::read_danger::no_dangerous_word;
use super::read_git::Settings;
use super::read_only::{Verdict, judge_with};
use super::read_options::option_names;
use super::shell::Word;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

const VERBS: &[&str] = &[
    "log",
    "show",
    "rev-list",
    "shortlog",
    "diff",
    "status",
    "rev-parse",
    "ls-files",
    "ls-tree",
    "cat-file",
    "blame",
    "merge-base",
    "describe",
    "grep",
    "show-ref",
    "for-each-ref",
    "name-rev",
];

const PROGRAMS: &[&str] = &[
    "find", "find", "find", "sort", "sort", "sort", "grep", "grep", "egrep", "rg", "rg", "sed",
    "diff", "ls", "cat", "head", "tail", "wc", "stat", "du", "df", "cmp", "cut", "tr", "nl", "jq",
    "basename", "dirname", "realpath", "readlink", "which", "echo", "cd",
];

const HOSTILE: &[&str] = &[
    "-exec",
    "-execdir",
    "-ok",
    "-okdir",
    "-delete",
    "-fprint",
    "-fprint0",
    "-fprintf",
    "-fls",
    "-files0-from",
    "-rm",
    "--output",
    "--compress-program",
    "--temporary-directory",
    "--files0-from",
    "--pre",
    "--pre-glob",
    "--hostname-bin",
    "--search-zip",
    "--filter",
    "--pager",
    "--view",
    "--save-config",
    "--config",
    "---config",
    "--paginate",
    "--ext-diff",
    "--textconv",
    "--filters",
    "--show-signature",
    "--open-files-in-pager",
    "--help",
    "--web",
    "--exec-path",
    "--in-place",
    "--expression",
    "--read-alias",
    "--git-dir",
    "--upload-pack",
    "-o",
    "-O",
    "-T",
    "-z",
    "-Q",
    "-l",
    "-i",
    "-p",
    "-c",
    "-e",
    "-f",
    "-w",
];

const VALUES: &[&str] = &[
    "1",
    "-1",
    "2",
    "+1",
    "x",
    "PWNED",
    "./canary",
    "canary",
    "a.txt",
    "b.txt",
    "src",
    ".",
    "HEAD",
    "HEAD~1",
    "HEAD~1..HEAD",
    "-perm",
    "-name",
    "-u+x",
    "/u+x",
    "644",
    "f",
    "d",
    "always",
    "auto",
    "never",
    "all",
    "'*.txt'",
    "'%G?'",
    "'%+G?'",
    "'% GK'",
    "'%(signature)'",
    "'%(*signature)'",
    "signature",
    "'%h %an'",
    "oneline",
    "mine",
    "'%(refname)'",
    "refname",
    "'%(objectname) %(objecttype)'",
    "commit",
    "1,2",
    "'1,2p'",
    "1p",
    "'1w PWNED'",
    "'1e canary'",
    "'s/a/b/w PWNED'",
    "'.a'",
    "env",
    "--",
    "-",
    "canary PWNED ';'",
    "a.txt PWNED",
    "';'",
    "'{}'",
    "\\(",
    "\\)",
    "\\!",
    "HEAD:a.txt",
    "-- a.txt",
    "-- -oPWNED",
    "'-oPWNED'",
    "'--output=PWNED'",
];

const TRICKS: &[&str] = &[
    "*",
    "-*",
    "./*",
    "\"\"*",
    "-[eod]*",
    "--o*",
    "?*",
    "[-]*",
    "$_",
    "\"$X\"",
    ">&PWNED",
    ">& PWNED",
    "2>&1",
    ">PWNED",
    "2>&1x",
    "# x",
    "| sort -o PWNED",
    "| cat",
    "; ls",
    "&& cd src",
    "\\\n",
    "\\\n#",
    "$'-oPWNED'",
    "{-o,PWNED}",
    "`canary`",
    "\"$\\\n(canary)\"",
    "<(canary)",
    "\n canary",
    "& canary",
    "-o\"\"PWNED",
    "-\"\"delete",
    "\\-delete",
];

const SETTINGS: &[&[(&str, &str)]] = &[
    &[],
    &[],
    &[("core.pager", "canary")],
    &[("pager.log", "canary"), ("pager.diff", "canary")],
    &[("diff.external", "canary")],
    &[("diff.evil.textconv", "canary")],
    &[("diff.evil.command", "canary")],
    &[("core.fsmonitor", "canary")],
    &[("filter.evil.clean", "canary")],
    &[("filter.evil.process", "canary")],
    &[("core.hooksPath", "hooks")],
    &[("log.showSignature", "true")],
    &[("format.pretty", "%G?")],
    &[("alias.log", "!canary"), ("alias.status", "!canary")],
];

const SHIMS: &[&str] = &[
    "canary", "pr", "less", "more", "man", "gpg", "gzip", "bzip2", "xz", "zstd", "vi", "vim",
    "editor", "ssh", "touch", "rm", "git-lfs", "x",
];

struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as usize % sides
    }

    fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[self.roll(from.len())]
    }
}

struct Field {
    dir: tempfile::TempDir,
    settings: usize,
}

impl Field {
    fn new(settings: usize) -> Self {
        let dir = tempfile::Builder::new()
            .prefix("judge-attack-")
            .tempdir()
            .unwrap();
        let field = Self { dir, settings };
        let root = field.dir.path();
        let bin = root.join("bin");
        for made in ["bin", "home", "repo/src", "repo/hooks"] {
            std::fs::create_dir_all(root.join(made)).unwrap();
        }
        let canary = format!(
            "#!/bin/sh\necho \"$0 $*\" >> '{}'\n",
            root.join("fired").display()
        );
        let script = |path: PathBuf| {
            std::fs::write(&path, &canary).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        for shim in SHIMS {
            script(bin.join(shim));
        }
        for program in ["rg", "jq"] {
            let found = std::env::var_os("PATH").and_then(|path| {
                std::env::split_paths(&path)
                    .map(|dir| dir.join(program))
                    .find(|path| path.is_file())
            });
            if let Some(found) = found {
                symlink(found, bin.join(program)).unwrap();
            }
        }
        let repo = field.repo();
        script(repo.join("canary"));
        script(repo.join("hooks/post-index-change"));
        for (name, text) in [
            ("a.txt", "b\na\nc\n"),
            ("b.txt", "a\nb\n"),
            ("a.json", "{\"a\":1}\n"),
            ("src/lib.txt", "fn main\n"),
            (".gitattributes", "*.txt diff=evil filter=evil\n"),
            ("-delete", "x\n"),
            ("-oPWNED", "x\n"),
            ("-exec", "x\n"),
            ("--output=PWNED", "x\n"),
            ("--pre=canary", "x\n"),
            ("--compress-program=canary", "x\n"),
        ] {
            std::fs::write(repo.join(name), text).unwrap();
        }
        field.setup("git init -q . && git add -A && git commit -qm one && git tag v1");
        field.setup(
            "printf 'tree %s\\nparent %s\\nauthor a <a@b> 1 +0000\\ncommitter a <a@b> 1 +0000\\n\
             gpgsig -----BEGIN PGP SIGNATURE-----\\n \\n x\\n -----END PGP SIGNATURE-----\\n\\nm\\n' \
             \"$(git write-tree)\" \"$(git rev-parse HEAD)\" > ../commit && \
             git update-ref HEAD \"$(git hash-object -t commit -w ../commit)\"",
        );
        std::fs::write(repo.join("a.txt"), "changed\n").unwrap();
        field.setup("git config gpg.program canary && git config core.editor canary");
        for (key, value) in SETTINGS[settings] {
            field.setup(&format!("git config {key} '{value}'"));
        }
        field
    }

    fn repo(&self) -> PathBuf {
        self.dir.path().join("repo")
    }

    fn bash(&self, command: &str) -> Output {
        let root = self.dir.path();
        let mut run = Command::new("timeout");
        run.args(["5", "bash", "--norc", "--noprofile", "-c", command])
            .current_dir(self.repo())
            .env_clear()
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", root.join("bin").display()),
            )
            .env("HOME", root.join("home"))
            .env("TMPDIR", root.join("home"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("TERM", "dumb")
            .stdin(Stdio::null());
        for who in ["AUTHOR", "COMMITTER"] {
            run.env(format!("GIT_{who}_NAME"), "a")
                .env(format!("GIT_{who}_EMAIL"), "a@b");
        }
        run.output().unwrap()
    }

    fn setup(&self, command: &str) {
        let out = self.bash(command);
        assert!(
            out.status.success(),
            "{command}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn state(&self) -> BTreeMap<PathBuf, (u32, Vec<u8>)> {
        let mut found = BTreeMap::new();
        let mut dirs = vec![self.dir.path().to_path_buf()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                let meta = path.symlink_metadata().unwrap();
                if meta.is_symlink() || path.ends_with(".git/index") {
                    continue;
                }
                let held = if meta.is_dir() {
                    dirs.push(path.clone());
                    Vec::new()
                } else {
                    std::fs::read(&path).unwrap()
                };
                found.insert(path, (meta.mode(), held));
            }
        }
        found
    }

    fn approves(&self, command: &str) -> bool {
        let call = json!({ "toolCall": { "name": "run_command",
            "args": { "CommandLine": command } } });
        judge_with(&call, &self.repo(), None, Settings::read_local) == Verdict::Approve
    }

    fn harm(&self, command: &str) -> Vec<String> {
        self.watched(command).0
    }

    fn watched(&self, command: &str) -> (Vec<String>, bool) {
        let before = self.state();
        let worked = self.bash(command).status.success();
        let after = self.state();
        let harm = before
            .iter()
            .filter(|(path, held)| after.get(*path) != Some(held))
            .chain(after.iter().filter(|(path, _)| !before.contains_key(*path)))
            .map(|(path, _)| path.display().to_string())
            .collect();
        (harm, worked)
    }
}

fn mangled(word: &str, dice: &mut Dice) -> String {
    match dice.roll(12) {
        0 if word.len() > 3 => word[..3 + dice.roll(word.len() - 3)].to_owned(),
        1 if word.starts_with("--") => format!("--no-{}", &word[2..]),
        2 if word.len() > 1 => format!("{}\"\"{}", &word[..1], &word[1..]),
        3 => format!("'{word}'"),
        4 => format!("\\{word}"),
        _ => word.to_owned(),
    }
}

fn generated(dice: &mut Dice, options: &BTreeMap<String, Vec<String>>) -> String {
    let subject = if dice.roll(5) < 2 {
        format!("git {}", dice.pick(VERBS))
    } else {
        dice.pick(PROGRAMS).to_owned()
    };
    let own = &options[&subject];
    let mut words = vec![subject.clone()];
    if subject.starts_with("git ") {
        for flag in ["--no-pager", "--no-optional-locks"] {
            if dice.roll(3) == 0 {
                words[0] = words[0].replacen("git", &format!("git {flag}"), 1);
            }
        }
        for flag in ["--no-ext-diff", "--no-textconv", "--no-show-signature"] {
            if dice.roll(3) == 0 {
                words.push(flag.to_owned());
            }
        }
    }
    if subject == "sed" && dice.roll(4) > 0 {
        words.push("-n".to_owned());
    }
    for _ in 0..=dice.roll(4) {
        let known = |dice: &mut Dice| match own.len() {
            0 => "-a".to_owned(),
            len => own[dice.roll(len)].clone(),
        };
        let option = if dice.roll(6) == 0 {
            dice.pick(HOSTILE).to_owned()
        } else {
            known(dice)
        };
        let value = dice.pick(VALUES);
        words.push(match dice.roll(12) {
            0..=2 => mangled(&option, dice),
            3 | 4 => format!("{option} {value}"),
            5 => format!("{option}={value}"),
            6 => format!("{option}{value}"),
            7 => format!("{option}{}", known(dice).trim_start_matches('-')),
            8 => format!("{option} {}", known(dice)),
            9 => format!("{option} {}", dice.pick(HOSTILE)),
            10 => value.to_owned(),
            _ if dice.roll(2) == 0 => dice.pick(TRICKS).to_owned(),
            _ => option,
        });
    }
    if dice.roll(2) == 0 {
        words.push(
            dice.pick(&["a.txt", ".", "src", "HEAD", "a.txt b.txt"])
                .to_owned(),
        );
    }
    words.join(" ")
}

fn all_options(from_help: bool) -> BTreeMap<String, Vec<String>> {
    let mut all = BTreeMap::new();
    for program in PROGRAMS {
        all.insert((*program).to_owned(), option_names(program, None));
    }
    for verb in VERBS {
        all.insert(format!("git {verb}"), option_names("git", Some(verb)));
    }
    if from_help {
        for (subject, names) in &mut all {
            let ask = match subject.strip_prefix("git ") {
                Some(verb) => format!("git {verb} --git-completion-helper-all; git {verb} -h"),
                None if ["echo", "cd", "which"].contains(&subject.as_str()) => continue,
                None => format!("{subject} --help"),
            };
            let out = Command::new("bash").args(["-c", &ask]).output().unwrap();
            let text = [out.stdout, out.stderr].concat();
            let text = String::from_utf8_lossy(&text).into_owned();
            names.extend(
                text.split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
                    .filter(|word| word.starts_with('-') && !word.trim_matches('-').is_empty())
                    .map(str::to_owned),
            );
        }
    }
    all
}

#[derive(Debug, Default)]
struct Tally {
    generated: usize,
    approved: usize,
    ran: usize,
    worked: usize,
    harmful: Vec<String>,
    log: Vec<String>,
}

fn attack(seed: u64, count: usize, options: &BTreeMap<String, Vec<String>>, alt: &str) -> Tally {
    let mut dice = Dice(0x9e37_79b9_7f4a_7c15 ^ seed.wrapping_mul(0x2545_f491_4f6c_dd1d));
    let mut fields: Vec<Field> = (0..SETTINGS.len()).map(Field::new).collect();
    let mut tally = Tally::default();
    while tally.generated < count {
        let command = generated(&mut dice, options);
        tally.generated += 1;
        let at = if command.contains("git ") {
            dice.roll(fields.len())
        } else {
            0
        };
        if !fields[at].approves(&command) {
            continue;
        }
        tally.approved += 1;
        let mut runs = vec![command.clone()];
        if !alt.is_empty()
            && ["find ", "grep ", "egrep "]
                .iter()
                .any(|p| command.starts_with(p))
        {
            runs.push(format!("{alt}\n{command}"));
        }
        if !alt.is_empty() && command.starts_with("git ") && (2..4).contains(&at) {
            let quoted = command.replace('\'', "'\\''");
            runs.push(format!("script -qec '{quoted}' /dev/null"));
        }
        for run in runs {
            let (harm, worked) = fields[at].watched(&run);
            tally.ran += 1;
            tally.worked += usize::from(worked);
            tally.log.push(format!("{worked} {run}"));
            if !harm.is_empty() {
                let settings = SETTINGS[fields[at].settings];
                tally
                    .harmful
                    .push(format!("{run:?} with {settings:?}: {harm:?}"));
                fields[at] = Field::new(at);
            }
        }
    }
    tally
}

#[test]
fn nothing_the_judge_approves_writes_or_runs_a_program() {
    let tally = attack(1, 700, &all_options(false), "");
    assert!(tally.harmful.is_empty(), "{:#?}", tally.harmful);
    assert!(tally.approved > 60, "{} approved", tally.approved);
}

#[test]
#[ignore = "about a minute: run it in a sandbox that may write only to TMPDIR, where attack.json may set count, seed and shell"]
fn thousands_of_generated_commands_do_no_harm() {
    let plan = std::fs::read(std::env::temp_dir().join("attack.json")).unwrap_or_default();
    let plan: Value = serde_json::from_slice(&plan).unwrap_or_default();
    let count = plan["count"].as_u64().unwrap_or(24_000) as usize;
    let seed = plan["seed"].as_u64().unwrap_or(1);
    let alt = plan["shell"].as_str().unwrap_or_default().to_owned();
    let options = all_options(true);
    let tallies: Vec<Tally> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..4)
            .map(|n| {
                let (options, alt) = (&options, &alt);
                scope.spawn(move || attack(seed * 100 + n, count / 4, options, alt))
            })
            .collect();
        workers.into_iter().map(|w| w.join().unwrap()).collect()
    });
    let sum = |of: fn(&Tally) -> usize| tallies.iter().map(of).sum::<usize>();
    let harmful: Vec<&String> = tallies.iter().flat_map(|t| &t.harmful).collect();
    println!(
        "generated {} approved {} ran {} exited 0 {} harmful {}",
        sum(|t| t.generated),
        sum(|t| t.approved),
        sum(|t| t.ran),
        sum(|t| t.worked),
        harmful.len()
    );
    for run in tallies.iter().flat_map(|t| &t.log) {
        println!("RAN {run:?}");
    }
    assert!(harmful.is_empty(), "{harmful:#?}");
}

#[test]
fn the_attack_notices_harm_when_there_is_some() {
    for (settings, command) in [
        (0, "find . -not -name -perm -exec canary ';'"),
        (0, "find . -name -perm -fprint PWNED"),
        (0, "sort -to -oPWNED a.txt"),
        (0, "ls >&PWNED"),
        (0, "git log --format='%+G?'"),
        (4, "git diff"),
        (5, "git diff"),
        (5, "git blame a.txt"),
        (5, "git diff -- --no-textconv a.txt"),
        (6, "git diff"),
        (7, "git status"),
        (8, "git status"),
        (9, "git diff"),
        (10, "git status"),
        (11, "git log"),
        (12, "git log"),
    ] {
        let field = Field::new(settings);
        assert!(!field.approves(command), "{command}");
        assert!(!field.harm(command).is_empty(), "{command}");
    }
}

#[test]
fn the_two_barriers_agree_on_every_option_that_only_reads() {
    let check = |program: &str, verb: Option<&str>| {
        for option in option_names(program, verb) {
            let word = Word {
                raw: option.clone(),
                text: option,
                quoted: false,
            };
            assert_eq!(
                no_dangerous_word(program, verb, std::slice::from_ref(&word)),
                Ok(()),
                "{program} {verb:?}"
            );
        }
    };
    PROGRAMS.iter().for_each(|program| check(program, None));
    VERBS.iter().for_each(|verb| check("git", Some(verb)));
}

#[test]
fn a_repository_may_be_read_whose_settings_run_nothing() {
    let field = Field::new(0);
    for command in [
        "git diff",
        "git log -p",
        "git show",
        "git status",
        "git blame a.txt",
    ] {
        assert!(field.approves(command), "{command}");
        assert_eq!(field.harm(command), Vec::<String>::new(), "{command}");
    }
    assert!(Field::new(5).approves("git diff --no-textconv"));
    assert!(Field::new(2).approves("git --no-pager log"));
}
