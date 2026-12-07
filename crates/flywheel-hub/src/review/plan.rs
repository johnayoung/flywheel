use super::model::{FileChange, Remote, left_right, read};
use super::runner;
use super::suspects::Suspect;
use super::suspects::suspects;
use super::{COMMIT_TIMEOUT, Git, MAX_FILES, PUSH_TIMEOUT, READ_LIMIT, Target, Tools};
use crate::util::plural;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Planned {
    pub dir: PathBuf,
    pub program: String,
    pub args: Vec<String>,
    pub display: String,
    #[serde(skip)]
    pub(super) stdin: Option<Vec<u8>>,
    #[serde(skip)]
    pub(super) timeout: Duration,
}

impl Planned {
    pub(super) fn new(program: &str, dir: &Path, args: Vec<String>, timeout: Duration) -> Self {
        let dir_text = dir.to_string_lossy().into_owned();
        let name = program_name(program);
        let shown = if name == "git" {
            let mut with_dir = vec!["-C".to_owned(), dir_text];
            with_dir.extend(args.iter().cloned());
            runner::display("git", &with_dir)
        } else {
            format!(
                "(cd {} && {})",
                runner::quote(&dir_text),
                runner::display(name, &args)
            )
        };
        Self {
            dir: dir.to_path_buf(),
            program: program.to_owned(),
            args,
            display: shown,
            stdin: None,
            timeout,
        }
    }

    pub(super) fn with_stdin(mut self, bytes: Vec<u8>, what: &str) -> Self {
        self.display = format!("{} < {what}", self.display);
        self.stdin = Some(bytes);
        self
    }
}

fn program_name(program: &str) -> &str {
    Path::new(program)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(program)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Plan {
    pub action: &'static str,
    pub summary: String,
    pub details: Vec<String>,
    pub warnings: Vec<String>,
    pub commands: Vec<Planned>,
    pub fingerprint: String,
    pub refusal: Option<String>,
    pub needs_rebase: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub defaults: Option<PrDefaults>,
    #[serde(skip)]
    pub contents: Vec<(String, String)>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub suspects: Vec<Suspect>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub excluded: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<FileCount>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct FileCount {
    pub total: usize,
    pub listed: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PrDefaults {
    pub title: String,
    pub body: String,
    pub base: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Ran {
    pub display: String,
    pub code: Option<i32>,
    pub output: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Outcome {
    pub action: &'static str,
    pub ok: bool,
    pub summary: String,
    pub ran: Vec<Ran>,
    pub conflicts: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub head: Option<String>,
}

pub(super) fn fingerprint(parts: &[&str]) -> String {
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    for part in parts {
        digest.update(part.as_bytes());
        digest.update([0]);
    }
    digest.finalize()[..12]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub(super) fn tree_state(git: &Git<'_>) -> Result<String, String> {
    Ok(tree_snapshot(git)?.0)
}

type Snapshot = (String, Vec<(String, String)>, Vec<u8>);

fn tree_snapshot(git: &Git<'_>) -> Result<Snapshot, String> {
    let status = porcelain(git, &["--branch"])?;
    let mut state = String::from_utf8_lossy(&status).into_owned();
    let contents = path_contents(git, &status);
    for (path, hash) in &contents {
        state.push('\u{1}');
        state.push_str(path);
        state.push('\u{2}');
        state.push_str(hash);
    }
    Ok((state, contents, status))
}

fn porcelain(git: &Git<'_>, extra: &[&str]) -> Result<Vec<u8>, String> {
    let mut args = vec![
        "status",
        "--porcelain=v2",
        "-z",
        "--untracked-files=all",
        "--no-renames",
    ];
    args.extend_from_slice(extra);
    let status = git.raw(&args, STATUS_LIMIT)?;
    if !status.success() {
        return Err(status.error_text());
    }
    if status.truncated {
        return Err(too_many_changes(git));
    }
    Ok(status.stdout)
}

const STATUS_LIMIT: usize = 64 * 1024 * 1024;

pub(super) fn too_many_changes(git: &Git<'_>) -> String {
    let base = format!(
        "too many changes to plan against (git status is over {} MiB)",
        STATUS_LIMIT / (1024 * 1024)
    );
    let collapsed = git.raw(
        &[
            "status",
            "--porcelain=v2",
            "-z",
            "--untracked-files=normal",
            "--no-renames",
        ],
        READ_LIMIT,
    );
    let dirs: Vec<String> = match collapsed {
        Ok(out) if out.success() => status_entries(&out.stdout)
            .into_iter()
            .filter(|(entry, path)| entry.first() == Some(&b'?') && path.ends_with('/'))
            .map(|(_, path)| path)
            .collect(),
        _ => Vec::new(),
    };
    if dirs.is_empty() {
        return format!("{base}; commit in the terminal");
    }
    let shown: Vec<&str> = dirs.iter().take(3).map(String::as_str).collect();
    let more = match dirs.len() {
        n if n > 3 => format!(" and {} more", n - 3),
        _ => String::new(),
    };
    format!(
        "{base}: untracked {} {}{more}; list what is not source (node_modules/, build output) in .gitignore",
        if dirs.len() == 1 {
            "directory"
        } else {
            "directories"
        },
        shown.join(", ")
    )
}

fn path_contents(git: &Git<'_>, status: &[u8]) -> Vec<(String, String)> {
    status_paths(status)
        .into_iter()
        .map(|path| {
            let hash = content_hash(&git.dir.join(&path));
            (path, hash)
        })
        .collect()
}

pub(super) fn staged_as_planned(
    git: &Git<'_>,
    planned: &[(String, String)],
    excluded: &[String],
) -> Result<bool, String> {
    let status = porcelain(git, &[])?;
    let left_out = |path: &str| excluded.iter().any(|e| covers(e, path));
    let fully_staged = status_entries(&status).into_iter().all(|(entry, path)| {
        left_out(&path)
            || match entry.first() {
                Some(b'1') => entry.get(3) == Some(&b'.'),
                _ => false,
            }
    });
    if !fully_staged {
        return Ok(false);
    }
    let mut now: Vec<(String, String)> = path_contents(git, &status)
        .into_iter()
        .filter(|(path, _)| !left_out(path))
        .collect();
    let mut planned = planned.to_vec();
    now.sort();
    planned.sort();
    Ok(now == planned)
}

fn staged_paths(status: &[u8]) -> Vec<String> {
    status_entries(status)
        .into_iter()
        .filter(|(entry, _)| {
            matches!(entry.first(), Some(b'1' | b'2')) && entry.get(2) != Some(&b'.')
        })
        .map(|(_, path)| path)
        .collect()
}

pub(super) fn status_paths(status: &[u8]) -> Vec<String> {
    status_entries(status)
        .into_iter()
        .map(|(_, path)| path)
        .collect()
}

fn status_entries(status: &[u8]) -> Vec<(&[u8], String)> {
    let mut paths = Vec::new();
    let mut tokens = status.split(|b| *b == 0).filter(|t| !t.is_empty());
    while let Some(raw) = tokens.next() {
        let entry = String::from_utf8_lossy(raw);
        let (fields, renamed) = match entry.as_bytes().first() {
            Some(b'1') => (8, false),
            Some(b'2') => (9, true),
            Some(b'u') => (10, false),
            Some(b'?') => (1, false),
            _ => continue,
        };
        if let Some(path) = entry.splitn(fields + 1, ' ').nth(fields) {
            paths.push((raw, path.to_owned()));
        }
        if renamed {
            tokens.next();
        }
    }
    paths
}

const HASH_FILE_LIMIT: u64 = 64 * 1024 * 1024;

fn content_hash(path: &Path) -> String {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let Ok(meta) = path.symlink_metadata() else {
        return "gone".into();
    };
    let mut digest = Sha256::new();
    if meta.file_type().is_symlink() {
        match std::fs::read_link(path) {
            Ok(to) => digest.update(to.to_string_lossy().as_bytes()),
            Err(_) => return "unreadable link".into(),
        }
    } else if meta.is_file() && meta.len() > HASH_FILE_LIMIT {
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        return format!("large {} {modified}", meta.len());
    } else if meta.is_file() {
        let Ok(mut file) = std::fs::File::open(path) else {
            return format!("unreadable {}", meta.len());
        };
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => digest.update(&buf[..n]),
                Err(_) => return format!("unreadable {}", meta.len()),
            }
        }
    } else {
        return "not a file".into();
    }
    digest
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn change_line(prefix: &str, f: &FileChange) -> String {
    let counts = match (f.insertions, f.deletions) {
        (Some(a), Some(d)) => format!(" +{a} -{d}"),
        _ if f.binary => " binary".to_owned(),
        _ => String::new(),
    };
    match &f.old_path {
        Some(old) => format!("{prefix}{} {old} -> {}{counts}", f.status, f.path),
        None => format!("{prefix}{} {}{counts}", f.status, f.path),
    }
}

pub(super) fn covers(exclude: &str, path: &str) -> bool {
    exclude == path || (exclude.ends_with('/') && path.starts_with(exclude))
}

fn literal_spec(magic: &str, exclude: &str) -> String {
    format!(
        ":(top,literal{magic}){}",
        exclude.strip_suffix('/').unwrap_or(exclude)
    )
}

pub(super) fn no_identity(git: &Git<'_>) -> Option<String> {
    for var in ["GIT_AUTHOR_IDENT", "GIT_COMMITTER_IDENT"] {
        if git.out(&["var", var]).is_err() {
            return Some(
                "git has no identity to commit with here (Author identity unknown): set it with \
                 `git config user.name ...` and `git config user.email ...`, then try again"
                    .into(),
            );
        }
    }
    None
}

fn add_args(excluded: &[String]) -> Vec<String> {
    let mut args = vec!["add".to_owned(), "-A".to_owned()];
    if !excluded.is_empty() {
        args.push("--".into());
        args.push(":/".into());
        args.extend(excluded.iter().map(|p| literal_spec(",exclude", p)));
    }
    args
}

pub fn plan_commit(
    tools: &Tools,
    target: &Target,
    message: &str,
    exclude: Option<&[String]>,
) -> Result<Plan, String> {
    let git = Git::new(tools, &target.dir);
    let review = read(tools, target)?;
    let (state, contents, status) = tree_snapshot(&git)?;
    let mut refusal = None;
    if let Some(op) = &review.operation {
        refusal = Some(format!(
            "a {op} is in progress in {}; finish or abort it in the terminal first",
            target.dir.display()
        ));
    } else if !review.conflicts.is_empty() {
        refusal = Some(format!(
            "{} unresolved: {}",
            plural(review.conflicts.len(), "conflict"),
            review.conflicts.join(", ")
        ));
    } else if review.clean() {
        refusal = Some("nothing to commit: the work tree is clean".into());
    } else if message.trim().is_empty() {
        refusal = Some("write a commit message".into());
    } else if let Some(why) = no_identity(&git) {
        refusal = Some(why);
    }
    let changed: Vec<&str> = contents.iter().map(|(path, _)| path.as_str()).collect();
    if let Some(unknown) = exclude
        .unwrap_or_default()
        .iter()
        .find(|e| !changed.iter().any(|p| covers(e, p)))
    {
        refusal.get_or_insert_with(|| format!("{unknown} has no change to leave out"));
    }
    let suspects = suspects(&target.dir, &changed, exclude);
    let excluded: Vec<String> = match exclude {
        Some(list) => list.to_vec(),
        None => suspects
            .iter()
            .filter(|s| s.excluded)
            .map(|s| s.path.clone())
            .collect(),
    };
    let left_out = |path: &str| excluded.iter().any(|e| covers(e, path));
    let mut details = Vec::new();
    let mut named = std::collections::HashSet::new();
    for (prefix, set) in [("staged ", &review.staged), ("", &review.unstaged)] {
        for f in set.files.iter().filter(|f| !left_out(&f.path)) {
            details.push(change_line(prefix, f));
            named.insert(f.path.as_str());
            named.extend(f.old_path.as_deref());
        }
    }
    for u in review.untracked.iter().filter(|u| !left_out(&u.path)) {
        details.push(format!("new {}", u.path));
        named.insert(u.path.as_str());
    }
    let committed: Vec<&str> = changed.iter().copied().filter(|p| !left_out(p)).collect();
    let files = committed.len();
    let listed = committed.iter().filter(|p| named.contains(*p)).count();
    let out = changed.len() - files;
    if files == 0 && refusal.is_none() {
        refusal = Some("every change is left out: nothing to commit".into());
    }
    let branch = review
        .branch
        .clone()
        .unwrap_or_else(|| "a detached HEAD".into());
    let mut warnings = Vec::new();
    if review.branch.is_none() {
        warnings.push("HEAD is detached: the commit is on no branch".into());
    }
    if listed < files
        && (review.untracked_truncated || review.unstaged.truncated || review.staged.truncated)
    {
        warnings.push(format!(
            "{} to commit, {listed} of them listed (cut at {MAX_FILES} per set; what is left out was checked against all)",
            plural(files, "file")
        ));
    }
    if out > 0 {
        warnings.push(format!(
            "{} left out (still in the work tree; list {} in .gitignore to keep {} out)",
            plural(out, "file"),
            if excluded.len() == 1 { "it" } else { "them" },
            if excluded.len() == 1 { "it" } else { "them" },
        ));
    }
    let kept: Vec<&Suspect> = suspects.iter().filter(|s| !s.excluded).collect();
    if let Some(first) = kept.first() {
        let looks = match first.kind {
            "secret" => "like a secret",
            "personal" => "like an agent's personal settings",
            "junk" => "like an OS or log file",
            "generated" => "generated",
            "build" => "like build output",
            _ => "large (5 MiB or more)",
        };
        let more = match kept.len() {
            1 => String::new(),
            n => format!(" ({} more like it)", n - 1),
        };
        let what = if first.files > 1 {
            format!("{} ({})", first.path, plural(first.files, "file"))
        } else {
            first.path.clone()
        };
        warnings.push(format!("{what} looks {looks} and is committed{more}"));
    }
    let dir = &target.dir;
    let mut add = vec![Planned::new(
        &tools.git,
        dir,
        add_args(&excluded),
        COMMIT_TIMEOUT,
    )];
    let staged = staged_paths(&status);
    let staged_out: Vec<String> = excluded
        .iter()
        .filter(|e| staged.iter().any(|p| covers(e, p)))
        .map(|e| literal_spec("", e))
        .collect();
    if !staged_out.is_empty() {
        let mut args: Vec<String> = if review.head.is_some() {
            vec!["reset".into(), "-q".into(), "--".into()]
        } else {
            vec![
                "rm".into(),
                "--cached".into(),
                "-q".into(),
                "-r".into(),
                "--".into(),
            ]
        };
        args.extend(staged_out);
        add.push(Planned::new(&tools.git, dir, args, COMMIT_TIMEOUT));
    }
    let commit = Planned::new(
        &tools.git,
        dir,
        vec!["commit".into(), "-F".into(), "-".into()],
        COMMIT_TIMEOUT,
    )
    .with_stdin(message.as_bytes().to_vec(), "the message");
    let contents: Vec<(String, String)> = contents
        .into_iter()
        .filter(|(path, _)| !left_out(path))
        .collect();
    add.push(commit);
    let excluded_key = excluded.join("\u{0}");
    Ok(Plan {
        action: "commit",
        summary: match (out, files) {
            (0, _) => format!(
                "Stage all {} and commit them on {branch}",
                plural(files, "file")
            ),
            (out, 1) => format!("Stage 1 file (leaving {out} out) and commit it on {branch}"),
            (out, _) => format!(
                "Stage {} (leaving {out} out) and commit them on {branch}",
                plural(files, "file")
            ),
        },
        details,
        warnings,
        commands: add,
        fingerprint: fingerprint(&["commit", &state, message, &excluded_key]),
        refusal,
        needs_rebase: false,
        defaults: None,
        contents,
        suspects,
        excluded,
        files: Some(FileCount {
            total: files,
            listed,
        }),
    })
}

pub(super) struct PushTo {
    pub(super) remote: String,
    dest: String,
    tracked: bool,
    set_upstream: bool,
    tracking: Option<String>,
}

pub(super) fn push_destination(
    git: &Git<'_>,
    branch: &str,
    remotes: &[Remote],
    wanted: Option<&str>,
) -> Result<PushTo, String> {
    let names: Vec<&str> = remotes.iter().map(|r| r.name.as_str()).collect();
    if names.is_empty() {
        return Err("the repository has no remotes: add one (git remote add)".into());
    }
    let config = |key: &str| git.maybe(&["config", "--get", key]);
    let upstream_remote = config(&format!("branch.{branch}.remote"));
    let upstream_merge = config(&format!("branch.{branch}.merge"));
    let remote = match wanted.map(str::trim).filter(|w| !w.is_empty()) {
        Some(w) if names.contains(&w) => w.to_owned(),
        Some(w) => {
            return Err(format!(
                "no remote named {w:?} (remotes: {})",
                names.join(", ")
            ));
        }
        None => config(&format!("branch.{branch}.pushRemote"))
            .or_else(|| config("remote.pushDefault"))
            .or_else(|| upstream_remote.clone())
            .filter(|r| names.contains(&r.as_str()))
            .or_else(|| names.contains(&"origin").then(|| "origin".to_owned()))
            .or_else(|| (names.len() == 1).then(|| names[0].to_owned()))
            .ok_or_else(|| format!("pick a remote: {}", names.join(", ")))?,
    };
    let dest = format!("refs/heads/{branch}");
    let same_remote = upstream_remote.as_deref() == Some(remote.as_str());
    let tracked = same_remote && upstream_merge.as_deref() == Some(dest.as_str());
    let tracking = match (&upstream_remote, &upstream_merge) {
        (Some(r), Some(m)) if !tracked => Some(format!(
            "{r}/{}",
            m.strip_prefix("refs/heads/").unwrap_or(m)
        )),
        _ => None,
    };
    Ok(PushTo {
        set_upstream: !tracked && (upstream_remote.is_none() || same_remote),
        remote,
        dest,
        tracked,
        tracking,
    })
}

pub fn plan_push(tools: &Tools, target: &Target, remote: Option<&str>) -> Result<Plan, String> {
    let git = Git::new(tools, &target.dir);
    let review = read(tools, target)?;
    let head = review.head.clone().unwrap_or_default();
    let mut refusal = None;
    let mut commands = Vec::new();
    let mut details = Vec::new();
    let mut summary = "Push the branch".to_owned();
    let mut chosen = String::new();
    match &review.branch {
        None => refusal = Some("HEAD is detached: there is no branch to push".into()),
        Some(_) if review.head.is_none() => {
            refusal = Some("the branch has no commits yet".into());
        }
        Some(branch) => match push_destination(&git, branch, &review.remotes, remote) {
            Err(why) => refusal = Some(why),
            Ok(to) => {
                let name = &to.remote;
                let args = vec![
                    "push".to_owned(),
                    name.clone(),
                    format!("{head}:{}", to.dest),
                ];
                commands.push(Planned::new(&tools.git, &target.dir, args, PUSH_TIMEOUT));
                if to.set_upstream {
                    commands.push(Planned::new(
                        &tools.git,
                        &target.dir,
                        vec![
                            "branch".into(),
                            format!("--set-upstream-to={name}/{branch}"),
                            branch.clone(),
                        ],
                        COMMIT_TIMEOUT,
                    ));
                }
                let url = review
                    .remotes
                    .iter()
                    .find(|r| r.name == *name)
                    .map(|r| r.url.clone())
                    .unwrap_or_default();
                summary = format!("Push {branch} to {name}/{branch} ({url})");
                let there = format!("{name}/{branch}");
                let known = git
                    .maybe(&[
                        "rev-parse",
                        "--verify",
                        "-q",
                        &format!("refs/remotes/{there}^{{commit}}"),
                    ])
                    .is_some();
                if known {
                    let (behind, ahead) = left_right(&git, &format!("refs/remotes/{there}...HEAD"));
                    if ahead == 0 && behind == 0 {
                        refusal = Some(format!("{branch} is up to date with {there}"));
                    } else {
                        details.push(format!(
                            "{} ahead of {there}",
                            plural(ahead as usize, "commit")
                        ));
                    }
                    if behind > 0 {
                        details.push(format!(
                            "{there} has {} this branch lacks: the push is refused unless you pull or rebase first (it is never forced)",
                            plural(behind as usize, "commit")
                        ));
                    }
                } else {
                    details.push(format!("creates {there}"));
                }
                match (&to.tracking, to.set_upstream) {
                    (_, false) if to.tracked => {}
                    (Some(old), true) => details.push(format!(
                        "sets {there} as the upstream of {branch} (it tracks {old} now, which is not pushed to)"
                    )),
                    (None, true) => {
                        details.push(format!("sets {there} as the upstream of {branch}"));
                    }
                    (Some(old), false) => {
                        details.push(format!("{branch} keeps tracking {old}"));
                    }
                    (None, false) => {}
                }
                chosen = format!("{name}\u{1}{}\u{1}{}", to.dest, to.set_upstream);
            }
        },
    }
    let mut warnings = Vec::new();
    if !review.clean() {
        warnings.push("uncommitted changes are not pushed (commit them first)".into());
    }
    Ok(Plan {
        action: "push",
        summary,
        details,
        warnings,
        commands,
        fingerprint: fingerprint(&["push", &head, &chosen]),
        refusal,
        needs_rebase: false,
        defaults: None,
        contents: Vec::new(),
        suspects: Vec::new(),
        excluded: Vec::new(),
        files: None,
    })
}

pub(super) fn refused(action: &'static str, why: &str) -> Plan {
    Plan {
        action,
        summary: why.to_owned(),
        details: Vec::new(),
        warnings: Vec::new(),
        commands: Vec::new(),
        fingerprint: fingerprint(&[action, "refused"]),
        refusal: Some(why.to_owned()),
        needs_rebase: false,
        defaults: None,
        contents: Vec::new(),
        suspects: Vec::new(),
        excluded: Vec::new(),
        files: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_exclusion_covers_what_is_under_it() {
        assert!(covers("node_modules/", "node_modules/a/b.js"));
        assert!(covers("a.txt", "a.txt"));
        assert!(!covers("node_modules/", "node_modules_old/a.js"));
        assert!(!covers("a", "a/b"));
        assert_eq!(
            literal_spec(",exclude", "node_modules/"),
            ":(top,literal,exclude)node_modules"
        );
    }
}
