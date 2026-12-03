//! `fw spec`: the cwd project's authored specs.
//!
//! Specs live centrally under `$FLYWHEEL_HOME/projects/<id>/specs/` (print
//! it with `fw project path --specs`); nothing is read from or written into
//! the repo tree unless the operator asks:
//!
//! * `fw spec ls [--json]` -- every spec file, relative to the specs dir.
//! * `fw spec export DIR [--force]` -- copy the specs tree (including
//!   `archive/`) into DIR byte-for-byte, creating DIR. A differing existing
//!   file is refused (nothing is written) unless `--force`; identical files
//!   are left as they are.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::project::cwd_bound_project;

/// The verb name.
pub const SPEC_VERB: &str = "spec";

/// `fw spec --help`.
pub const SPEC_USAGE: &str = "usage: fw spec <ls [--json] | export DIR [--force]>

Specs live under $FLYWHEEL_HOME/projects/<id>/specs/ (see
`fw project path --specs`), never in the repo tree.

  ls [--json]         list the current repo's spec files, relative to the
                      specs dir (JSON: [{\"path\", \"archived\"}])
  export DIR          copy the specs tree (including archive/) into DIR
                      byte-for-byte, creating DIR; prints each file written
  export DIR --force  also overwrite files in DIR that differ (without it,
                      any differing file aborts the export before a write)
";

/// Failures of `fw spec`.
#[derive(Debug, thiserror::Error)]
pub enum SpecError {
    #[error(transparent)]
    Config(#[from] flywheel_orchestrator::config::ConfigError),
    #[error("{}: {message}", path.display())]
    Io { path: PathBuf, message: String },
    #[error("{0}")]
    Invalid(String),
}

fn io_err(path: &Path) -> impl FnOnce(std::io::Error) -> SpecError + '_ {
    move |err| SpecError::Io {
        path: path.to_path_buf(),
        message: err.to_string(),
    }
}

/// Every regular file under `root`, as sorted paths relative to it
/// (empty when `root` does not exist). Symlinks are not followed.
pub fn spec_files(root: &Path) -> Result<Vec<PathBuf>, SpecError> {
    let mut out = Vec::new();
    if !root.is_dir() {
        return Ok(out);
    }
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let dir = root.join(&rel);
        for entry in fs::read_dir(&dir).map_err(io_err(&dir))? {
            let entry = entry.map_err(io_err(&dir))?;
            let kind = entry.file_type().map_err(io_err(&entry.path()))?;
            let child = rel.join(entry.file_name());
            if kind.is_dir() {
                stack.push(child);
            } else if kind.is_file() {
                out.push(child);
            }
        }
    }
    out.sort();
    Ok(out)
}

/// What one [`export_specs`] wrote.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExportReport {
    /// Files created or overwritten, as paths under the destination.
    pub written: Vec<PathBuf>,
    /// Files already byte-identical at the destination.
    pub unchanged: Vec<PathBuf>,
}

/// Copy every file under `src` into `dest` (same relative paths, same
/// bytes), creating `dest`.
///
/// Every target is checked before anything is written: a differing file
/// (or a directory where a file belongs) aborts the export unless `force`,
/// and a directory is never overwritten. `dest` inside `src` is refused.
pub fn export_specs(src: &Path, dest: &Path, force: bool) -> Result<ExportReport, SpecError> {
    if let (Ok(src_real), Some(dest_real)) = (src.canonicalize(), canonical_prefix(dest))
        && dest_real.starts_with(&src_real)
    {
        return Err(SpecError::Invalid(format!(
            "{} is inside the specs dir {}; export to a directory outside it",
            dest.display(),
            src.display()
        )));
    }
    let files = spec_files(src)?;
    let mut plan = Vec::new();
    let mut conflicts = Vec::new();
    let mut report = ExportReport::default();
    for rel in files {
        let from = src.join(&rel);
        let to = dest.join(&rel);
        let bytes = fs::read(&from).map_err(io_err(&from))?;
        match fs::symlink_metadata(&to) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => plan.push((to, bytes)),
            Err(err) => return Err(io_err(&to)(err)),
            Ok(meta) if meta.is_dir() => {
                return Err(SpecError::Invalid(format!(
                    "{} is a directory; cannot export {} over it",
                    to.display(),
                    rel.display()
                )));
            }
            Ok(_) => {
                let existing = fs::read(&to).map_err(io_err(&to))?;
                if existing == bytes {
                    report.unchanged.push(to);
                } else if force {
                    plan.push((to, bytes));
                } else {
                    conflicts.push(to);
                }
            }
        }
    }
    if !conflicts.is_empty() {
        let list: Vec<String> = conflicts
            .iter()
            .map(|p| format!("  {}", p.display()))
            .collect();
        return Err(SpecError::Invalid(format!(
            "refusing to overwrite {} differing file(s) (pass --force to overwrite; nothing \
             was written):\n{}",
            conflicts.len(),
            list.join("\n")
        )));
    }
    fs::create_dir_all(dest).map_err(io_err(dest))?;
    for (to, bytes) in plan {
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent).map_err(io_err(parent))?;
        }
        fs::write(&to, &bytes).map_err(io_err(&to))?;
        report.written.push(to);
    }
    Ok(report)
}

/// `path` canonicalized through its deepest existing ancestor (the
/// not-yet-created tail re-appended), so containment checks work before
/// the destination exists.
fn canonical_prefix(path: &Path) -> Option<PathBuf> {
    let mut tail = Vec::new();
    let mut cursor = path;
    loop {
        if let Ok(real) = cursor.canonicalize() {
            let mut out = real;
            for part in tail.iter().rev() {
                out.push(part);
            }
            return Some(out);
        }
        tail.push(cursor.file_name()?.to_owned());
        cursor = cursor.parent()?;
        if cursor.as_os_str().is_empty() {
            cursor = Path::new(".");
        }
    }
}

/// One `fw spec ls --json` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct SpecRow {
    path: PathBuf,
    archived: bool,
}

/// Run `fw spec ...` (`args` excludes the verb); returns the exit code.
pub fn run_with(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let Some(sub) = args.first() else {
        let _ = err.write_all(SPEC_USAGE.as_bytes());
        return 2;
    };
    let rest = &args[1..];
    if sub == "-h" || sub == "--help" || rest.iter().any(|a| a == "-h" || a == "--help") {
        let _ = out.write_all(SPEC_USAGE.as_bytes());
        return 0;
    }
    let result = match sub.as_str() {
        "ls" => match rest {
            [] => ls(false, out),
            [flag] if flag == "--json" => ls(true, out),
            _ => return usage_error(err, &format!("unexpected arguments: {}", rest.join(" "))),
        },
        "export" => {
            let force = rest.iter().any(|a| a == "--force");
            let positional: Vec<&String> = rest.iter().filter(|a| *a != "--force").collect();
            match positional.as_slice() {
                [dir] if !dir.starts_with('-') => export(dir, force, out),
                [] => return usage_error(err, "export needs a destination DIR"),
                _ => {
                    return usage_error(
                        err,
                        &format!(
                            "unexpected arguments: {}",
                            positional
                                .iter()
                                .map(|s| s.as_str())
                                .collect::<Vec<_>>()
                                .join(" ")
                        ),
                    );
                }
            }
        }
        other => return usage_error(err, &format!("unknown subcommand: {other}")),
    };
    match result {
        Ok(()) => 0,
        Err(failure) => {
            let _ = writeln!(err, "fw spec: error: {failure}");
            1
        }
    }
}

fn usage_error(err: &mut dyn Write, message: &str) -> i32 {
    let _ = err.write_all(SPEC_USAGE.as_bytes());
    let _ = writeln!(err, "fw spec: error: {message}");
    2
}

fn write_out(out: &mut dyn Write, line: std::fmt::Arguments<'_>) -> Result<(), SpecError> {
    out.write_fmt(line)
        .and_then(|()| out.write_all(b"\n"))
        .map_err(|e| SpecError::Invalid(e.to_string()))
}

fn ls(json: bool, out: &mut dyn Write) -> Result<(), SpecError> {
    let project = cwd_bound_project()?;
    let dir = project.paths.specs();
    let files = spec_files(&dir)?;
    if json {
        let rows: Vec<SpecRow> = files
            .into_iter()
            .map(|path| SpecRow {
                archived: path
                    .components()
                    .next()
                    .is_some_and(|c| c.as_os_str() == "archive" && path.components().count() > 1),
                path,
            })
            .collect();
        let text = serde_json::to_string(&rows).map_err(|e| SpecError::Invalid(e.to_string()))?;
        return write_out(out, format_args!("{text}"));
    }
    if files.is_empty() {
        return write_out(out, format_args!("(no specs in {})", dir.display()));
    }
    for file in files {
        write_out(out, format_args!("{}", file.display()))?;
    }
    Ok(())
}

fn export(dir: &str, force: bool, out: &mut dyn Write) -> Result<(), SpecError> {
    let cwd = std::env::current_dir().map_err(io_err(Path::new(".")))?;
    let joined = cwd.join(dir);
    // Printed paths are canonical (no `..`), through the deepest existing
    // ancestor.
    let dest = canonical_prefix(&joined).unwrap_or(joined);
    let project = cwd_bound_project()?;
    let src = project.paths.specs();
    let report = export_specs(&src, &dest, force)?;
    for path in &report.written {
        write_out(out, format_args!("wrote {}", path.display()))?;
    }
    write_out(
        out,
        format_args!(
            "exported {} file(s) from {} to {} ({} written, {} unchanged)",
            report.written.len() + report.unchanged.len(),
            src.display(),
            dest.display(),
            report.written.len(),
            report.unchanged.len()
        ),
    )
}

/// The number a new spec in `root` takes: one past the highest leading
/// 5-digit number of any file in `root` or `root/archive`, 1 when none.
fn next_spec_number(root: &Path) -> Result<u32, SpecError> {
    let mut highest = 0;
    for dir in [root.to_path_buf(), root.join("archive")] {
        if !dir.is_dir() {
            continue;
        }
        for entry in fs::read_dir(&dir).map_err(io_err(&dir))? {
            let name = entry.map_err(io_err(&dir))?.file_name();
            let name = name.to_string_lossy();
            let digits: String = name.chars().take_while(char::is_ascii_digit).collect();
            if digits.len() == 5
                && let Ok(n) = digits.parse::<u32>()
            {
                highest = highest.max(n);
            }
        }
    }
    Ok(highest + 1)
}

/// Write `markdown` into the specs dir `root` (created when missing) as
/// `NNNNN-FEATURE-<slug>.md` under the next free number, never over an
/// existing file; the path written.
pub fn write_numbered_spec(root: &Path, slug: &str, markdown: &str) -> Result<PathBuf, SpecError> {
    let slug_ok = !slug.is_empty()
        && slug
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !slug.starts_with('-');
    if !slug_ok {
        return Err(SpecError::Invalid(format!(
            "spec name {slug:?} is not a kebab slug"
        )));
    }
    fs::create_dir_all(root).map_err(io_err(root))?;
    // Writers with different slugs would both pass create_new on the same
    // number, so the scan and the write happen under a lock file.
    let _lock = NumberLock::take(root)?;
    let mut number = next_spec_number(root)?;
    for _ in 0..100 {
        let path = root.join(format!("{number:05}-FEATURE-{slug}.md"));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                file.write_all(markdown.as_bytes())
                    .and_then(|()| file.sync_all())
                    .map_err(io_err(&path))?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => number += 1,
            Err(e) => return Err(io_err(&path)(e)),
        }
    }
    Err(SpecError::Invalid(format!(
        "no free spec number in {}",
        root.display()
    )))
}

/// The specs dir's numbering lock: `.spec-number.lock`, created exclusively
/// and removed on drop. A lock older than a minute is a dead writer's and is
/// taken over: renamed aside to a name only this taker uses (one rename of
/// it can succeed), then created afresh. A taker whose rename moved a live
/// lock instead (another taker already replaced the stale one) puts it back.
struct NumberLock(PathBuf);

/// How old a lock must be to count as a dead writer's.
const STALE_LOCK: std::time::Duration = std::time::Duration::from_secs(60);

fn is_stale(path: &Path) -> bool {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age > STALE_LOCK)
}

/// A name in `root` no other taker uses.
fn aside_name(root: &Path) -> PathBuf {
    static TAKES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = TAKES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    root.join(format!(
        ".spec-number.lock.stale-{}-{nanos}-{n}",
        std::process::id()
    ))
}

/// Move the stale lock at `path` out of the way. Whether the lock was
/// moved (or is gone): the caller then races `create_new` for it.
fn take_over_stale(root: &Path, path: &Path) -> Result<(), SpecError> {
    let aside = aside_name(root);
    match fs::rename(path, &aside) {
        Ok(()) => {}
        // Another taker moved it first.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(io_err(path)(e)),
    }
    if is_stale(&aside) {
        let _ = fs::remove_file(&aside);
        return Ok(());
    }
    // The rename moved a live lock another taker had just made: put it
    // back without replacing anything there now.
    let restored = fs::hard_link(&aside, path);
    let _ = fs::remove_file(&aside);
    match restored {
        Ok(()) => Ok(()),
        Err(e) => Err(SpecError::Invalid(format!(
            "{}: a live lock was moved aside and could not be put back: {e}",
            path.display()
        ))),
    }
}

impl NumberLock {
    fn take(root: &Path) -> Result<Self, SpecError> {
        let path = root.join(".spec-number.lock");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(_) => return Ok(Self(path)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    if is_stale(&path) {
                        take_over_stale(root, &path)?;
                        continue;
                    }
                    if std::time::Instant::now() > deadline {
                        return Err(SpecError::Invalid(format!(
                            "{} is held by another writer",
                            path.display()
                        )));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(e) => return Err(io_err(&path)(e)),
            }
        }
    }
}

impl Drop for NumberLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn writers_with_different_slugs_never_share_a_number() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().to_path_buf();
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let root = root.clone();
                std::thread::spawn(move || {
                    write_numbered_spec(&root, &format!("s{i}"), "x").unwrap()
                })
            })
            .collect();
        let mut numbers: Vec<String> = handles
            .into_iter()
            .map(|h| h.join().unwrap().file_name().unwrap().to_string_lossy()[..5].to_owned())
            .collect();
        numbers.sort();
        numbers.dedup();
        assert_eq!(numbers.len(), 8, "duplicate spec numbers: {numbers:?}");
        assert!(!root.join(".spec-number.lock").exists());
    }

    #[test]
    fn stale_lock_race() {
        // The interleaving that lost a lock: taker B moves the stale lock
        // aside and takes a fresh one; taker A, which saw the stale lock
        // before that, takes over late. A must leave B's live lock alone.
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let lock = root.join(".spec-number.lock");
        let file = fs::File::create(&lock).unwrap();
        file.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(120))
            .unwrap();
        drop(file);
        take_over_stale(root, &lock).unwrap();
        assert!(!lock.exists(), "the stale lock is moved aside");
        let held = NumberLock::take(root).unwrap();
        fs::write(&lock, "b").unwrap();
        take_over_stale(root, &lock).unwrap();
        assert_eq!(fs::read_to_string(&lock).unwrap(), "b", "B's lock was lost");
        let names: Vec<_> = fs::read_dir(root).unwrap().collect();
        assert_eq!(names.len(), 1, "nothing left aside");
        drop(held);
        assert!(!lock.exists());

        // Two approves race one dead writer's lock, many times over: each
        // exports under its own number and neither file is lost.
        for round in 0..40 {
            let dir = TempDir::new().unwrap();
            let root = dir.path().to_path_buf();
            let lock = root.join(".spec-number.lock");
            let file = fs::File::create(&lock).unwrap();
            file.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(120))
                .unwrap();
            drop(file);
            assert!(is_stale(&lock));
            let start = std::sync::Arc::new(std::sync::Barrier::new(2));
            let handles: Vec<_> = ["one", "two"]
                .into_iter()
                .map(|slug| {
                    let (root, start) = (root.clone(), std::sync::Arc::clone(&start));
                    std::thread::spawn(move || {
                        start.wait();
                        write_numbered_spec(&root, slug, &format!("# {slug}\n")).unwrap()
                    })
                })
                .collect();
            let paths: Vec<PathBuf> = handles.into_iter().map(|h| h.join().unwrap()).collect();
            let numbers: Vec<String> = paths
                .iter()
                .map(|p| p.file_name().unwrap().to_string_lossy()[..5].to_owned())
                .collect();
            assert_ne!(numbers[0], numbers[1], "round {round}: one number twice");
            for (path, slug) in paths.iter().zip(["one", "two"]) {
                assert_eq!(fs::read_to_string(path).unwrap(), format!("# {slug}\n"));
            }
            let left: Vec<String> = fs::read_dir(&root)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with('.'))
                .collect();
            assert!(left.is_empty(), "round {round}: left behind {left:?}");
        }
    }

    fn run(args: &[&str]) -> (i32, String, String) {
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_with(&args, &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    fn put(root: &Path, rel: &str, bytes: &[u8]) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn help_and_usage_errors() {
        let (code, out, _) = run(&["--help"]);
        assert_eq!((code, out.as_str()), (0, SPEC_USAGE));
        assert_eq!(run(&["export", "--help"]).0, 0);
        assert_eq!(run(&[]).0, 2);
        let (code, _, err) = run(&["frob"]);
        assert_eq!(code, 2);
        assert!(err.contains("unknown subcommand: frob"), "{err}");
        assert_eq!(run(&["ls", "--yaml"]).0, 2);
        let (code, _, err) = run(&["export"]);
        assert_eq!(code, 2);
        assert!(err.contains("export needs a destination DIR"), "{err}");
        assert_eq!(run(&["export", "a", "b"]).0, 2);
        assert_eq!(run(&["export", "--frob"]).0, 2);
    }

    #[test]
    fn export_copies_the_tree_byte_for_byte_and_creates_dest() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("specs");
        let body: &[u8] = b"# Feature: probe\n\r\nbinary \x00\xff tail";
        put(&src, "00001-FEATURE-probe.md", body);
        put(&src, "archive/00000-FEATURE-old.md", b"old\n");
        let dest = tmp.path().join("out").join("nested");
        let report = export_specs(&src, &dest, false).unwrap();
        assert_eq!(
            report.written,
            vec![
                dest.join("00001-FEATURE-probe.md"),
                dest.join("archive/00000-FEATURE-old.md"),
            ]
        );
        assert_eq!(fs::read(dest.join("00001-FEATURE-probe.md")).unwrap(), body);
        assert_eq!(
            fs::read(dest.join("archive/00000-FEATURE-old.md")).unwrap(),
            b"old\n"
        );

        // A re-run is a no-op: identical files are reported unchanged.
        let again = export_specs(&src, &dest, false).unwrap();
        assert!(again.written.is_empty());
        assert_eq!(again.unchanged.len(), 2);
    }

    #[test]
    fn export_refuses_a_differing_file_unless_forced() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("specs");
        put(&src, "00001-FEATURE-a.md", b"new\n");
        put(&src, "00002-FEATURE-b.md", b"b\n");
        let dest = tmp.path().join("out");
        put(&dest, "00001-FEATURE-a.md", b"local edit\n");

        let err = export_specs(&src, &dest, false).unwrap_err().to_string();
        assert!(
            err.contains("refusing to overwrite 1 differing file"),
            "{err}"
        );
        assert!(err.contains("00001-FEATURE-a.md"), "{err}");
        // Nothing was written, not even the non-conflicting file.
        assert!(!dest.join("00002-FEATURE-b.md").exists());
        assert_eq!(
            fs::read(dest.join("00001-FEATURE-a.md")).unwrap(),
            b"local edit\n"
        );

        let report = export_specs(&src, &dest, true).unwrap();
        assert_eq!(report.written.len(), 2);
        assert_eq!(fs::read(dest.join("00001-FEATURE-a.md")).unwrap(), b"new\n");
    }

    #[test]
    fn export_refuses_a_directory_in_a_files_place_and_a_dest_inside_src() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("specs");
        put(&src, "00001-FEATURE-a.md", b"a\n");
        let dest = tmp.path().join("out");
        fs::create_dir_all(dest.join("00001-FEATURE-a.md")).unwrap();
        let err = export_specs(&src, &dest, true).unwrap_err().to_string();
        assert!(err.contains("is a directory"), "{err}");

        let err = export_specs(&src, &src.join("copy"), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("inside the specs dir"), "{err}");
        assert!(!src.join("copy").exists());
    }

    #[test]
    fn export_of_a_missing_specs_dir_creates_an_empty_dest() {
        let tmp = TempDir::new().unwrap();
        let dest = tmp.path().join("out");
        let report = export_specs(&tmp.path().join("absent"), &dest, false).unwrap();
        assert_eq!(report, ExportReport::default());
        assert!(dest.is_dir());
    }

    #[test]
    fn spec_files_lists_sorted_relative_paths() {
        let tmp = TempDir::new().unwrap();
        put(tmp.path(), "b.md", b"");
        put(tmp.path(), "archive/a.md", b"");
        put(tmp.path(), "a.md", b"");
        assert_eq!(
            spec_files(tmp.path()).unwrap(),
            vec![
                PathBuf::from("a.md"),
                PathBuf::from("archive/a.md"),
                PathBuf::from("b.md"),
            ]
        );
        assert!(spec_files(&tmp.path().join("nope")).unwrap().is_empty());
    }

    #[test]
    fn a_numbered_spec_takes_the_next_free_number_and_never_overwrites() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("specs");
        let first = write_numbered_spec(&root, "first", "# a\n").unwrap();
        assert_eq!(first, root.join("00001-FEATURE-first.md"));
        put(&root, "00007-graders.sh", b"x\n");
        put(&root, "archive/00009-FEATURE-old.md", b"x\n");
        let next = write_numbered_spec(&root, "next", "# b\n").unwrap();
        assert_eq!(next, root.join("00010-FEATURE-next.md"));
        assert_eq!(fs::read_to_string(&next).unwrap(), "# b\n");
        assert_eq!(fs::read_to_string(&first).unwrap(), "# a\n");
        let err = write_numbered_spec(&root, "Bad Name", "x").unwrap_err();
        assert!(err.to_string().contains("kebab"), "{err}");
    }
}
