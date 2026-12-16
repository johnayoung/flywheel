use std::path::Path;

use crate::git;
use crate::proc::FileLock;
use crate::store::{RunRow, RunStatus};
use crate::trial::{ORACLES_DIR, RESULTS_GIT, RESULTS_LOCK};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compaction {
    Skipped(RunStatus),
    Compacted { before: u64, after: u64 },
}

impl Compaction {
    pub fn reclaimed(&self) -> u64 {
        match self {
            Self::Skipped(_) => 0,
            Self::Compacted { before, after } => before.saturating_sub(*after),
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Self::Skipped(status) => {
                format!("skipped: the run is {}, not done", status.as_str())
            }
            Self::Compacted { before, after } => format!(
                "{} -> {}, reclaimed {}",
                human(*before),
                human(*after),
                human(self.reclaimed())
            ),
        }
    }
}

pub fn compact_run(run: &RunRow, run_dir: &Path) -> Result<Compaction, String> {
    if run.status != RunStatus::Done {
        return Ok(Compaction::Skipped(run.status));
    }
    let before = dir_bytes(run_dir);
    let results = run_dir.join(RESULTS_GIT);
    if results.join("HEAD").is_file() {
        let _results = FileLock::exclusive(&run_dir.join(RESULTS_LOCK))
            .map_err(|e| format!("the results lock: {e}"))?;
        git::run(&results, &["gc", "--quiet", "--prune=now"]).map_err(|e| e.to_string())?;
    }
    let oracles = run_dir.join(ORACLES_DIR);
    if run.set_version > 0 && oracles.exists() {
        std::fs::remove_dir_all(&oracles).map_err(|e| format!("{}: {e}", oracles.display()))?;
    }
    Ok(Compaction::Compacted {
        before,
        after: dir_bytes(run_dir),
    })
}

pub fn dir_bytes(dir: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(at) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&at) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if meta.is_dir() {
                stack.push(entry.path());
            } else {
                total += meta.len();
            }
        }
    }
    total
}

pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempRepo;
    use crate::trial::keep_final;
    use chrono::Utc;

    fn run(status: RunStatus, set_version: u32) -> RunRow {
        RunRow {
            run_id: "r".into(),
            set_name: "core".into(),
            set_version,
            set_hash: "h".into(),
            k: 1,
            seed: 0,
            primary_metrics: "success".into(),
            budget_usd: None,
            pipeline: "full".into(),
            parallel: 1,
            status,
            started_at: Utc::now(),
            ended_at: None,
            analysis_md_hash: None,
            options_json: "{}".into(),
        }
    }

    fn history(repo: &TempRepo, commits: usize) {
        for i in 0..commits {
            let body = format!("{i}\n{}\n", "x".repeat(4096 + i));
            repo.commit(&format!("c{i}"), &[(&format!("f{i}.txt"), &body)]);
        }
    }

    fn objects(results: &Path) -> u64 {
        let out = git::run(results, &["count-objects", "-v"]).unwrap();
        out.lines()
            .filter_map(|l| l.split_once(": "))
            .filter(|(k, _)| *k == "count" || *k == "in-pack")
            .map(|(_, v)| v.parse::<u64>().unwrap())
            .sum()
    }

    fn packs(results: &Path) -> usize {
        std::fs::read_dir(results.join("objects/pack"))
            .map(|d| {
                d.flatten()
                    .filter(|e| e.path().extension().is_some_and(|x| x == "pack"))
                    .count()
            })
            .unwrap_or(0)
    }

    fn trial_clone(origin: &TempRepo, at: &Path) -> TempRepo {
        let clone = TempRepo {
            dir: tempfile::tempdir_in(at).unwrap(),
        };
        clone.git(&[
            "clone",
            "--quiet",
            "--no-local",
            &origin.path().display().to_string(),
            ".",
        ]);
        clone.git(&["config", "user.email", "eval@test.invalid"]);
        clone.git(&["config", "user.name", "eval test"]);
        clone.git(&["config", "commit.gpgsign", "false"]);
        clone
    }

    #[test]
    fn a_second_trials_import_sends_only_its_new_commit_not_the_base_history() {
        let origin = TempRepo::new();
        history(&origin, 40);
        let runs = tempfile::tempdir().unwrap();
        let run_dir = runs.path().join("run");
        let a = trial_clone(&origin, runs.path());
        let first = a.commit("trial a", &[("a.txt", "a\n")]);
        keep_final(&run_dir, a.path(), &first, "t-a").unwrap();
        let results = run_dir.join(RESULTS_GIT);
        let after_first = objects(&results);
        assert!(after_first > 120, "the first import holds the history");

        let b = trial_clone(&origin, runs.path());
        let second = b.commit("trial b", &[("b.txt", "b\n")]);
        keep_final(&run_dir, b.path(), &second, "t-b").unwrap();
        let grew = objects(&results) - after_first;
        assert!(grew <= 3, "only commit, tree and blob are new; grew {grew}");
        assert_eq!(git::rev_parse(&results, "refs/trials/t-b").unwrap(), second);
        assert!(
            b.git(&["for-each-ref", "refs/flywheel"]).is_empty(),
            "the temp ref is gone"
        );
        let again = b.commit("trial b retry", &[("b.txt", "b2\n")]);
        keep_final(&run_dir, b.path(), &again, "t-b").unwrap();
        assert_eq!(git::rev_parse(&results, "refs/trials/t-b").unwrap(), again);
    }

    fn bloated_run(runs: &Path, origin: &TempRepo) -> (std::path::PathBuf, Vec<String>) {
        let run_dir = runs.join("run");
        let results = run_dir.join(RESULTS_GIT);
        std::fs::create_dir_all(&results).unwrap();
        git::run(&results, &["init", "--quiet", "--bare"]).unwrap();
        let mut finals = Vec::new();
        for i in 0..3 {
            let clone = trial_clone(origin, runs);
            let commit = clone.commit(&format!("trial {i}"), &[("t.txt", &format!("{i}\n"))]);
            clone.git(&[
                "push",
                "--quiet",
                "--force",
                &results.display().to_string(),
                &format!("{commit}:refs/trials/t{i}"),
            ]);
            finals.push(commit);
        }
        let oracle = run_dir.join(ORACLES_DIR).join("task/verification");
        std::fs::create_dir_all(&oracle).unwrap();
        std::fs::write(oracle.join("oracle.sh"), "true\n").unwrap();
        (run_dir, finals)
    }

    #[test]
    fn compaction_repacks_results_keeps_every_final_and_drops_frozen_oracles() {
        let origin = TempRepo::new();
        history(&origin, 40);
        let runs = tempfile::tempdir().unwrap();
        let (run_dir, finals) = bloated_run(runs.path(), &origin);
        let results = run_dir.join(RESULTS_GIT);
        assert_eq!(packs(&results), 3, "every push resent the history");
        let before = dir_bytes(&run_dir);

        let done = compact_run(&run(RunStatus::Done, 1), &run_dir).unwrap();
        let Compaction::Compacted { before: b, after } = done else {
            panic!("{done:?}");
        };
        assert_eq!(b, before);
        assert!(after < before, "{}", done.describe());
        assert!(done.describe().contains("reclaimed"));
        assert!(packs(&results) <= 1);
        for (i, commit) in finals.iter().enumerate() {
            assert_eq!(
                git::rev_parse(&results, &format!("refs/trials/t{i}")).unwrap(),
                *commit
            );
            assert!(git::ok(
                &results,
                &["cat-file", "-e", &format!("{commit}^{{tree}}")]
            ));
        }
        assert!(git::ok(&results, &["fsck", "--no-progress"]));
        assert!(!run_dir.join(ORACLES_DIR).exists());

        let again = compact_run(&run(RunStatus::Done, 1), &run_dir).unwrap();
        assert!(matches!(again, Compaction::Compacted { .. }));
        assert_eq!(packs(&results), 1);
        for (i, commit) in finals.iter().enumerate() {
            assert_eq!(
                git::rev_parse(&results, &format!("refs/trials/t{i}")).unwrap(),
                *commit
            );
        }
    }

    #[test]
    fn a_run_that_is_not_done_is_left_untouched() {
        let origin = TempRepo::new();
        history(&origin, 5);
        let runs = tempfile::tempdir().unwrap();
        let (run_dir, _) = bloated_run(runs.path(), &origin);
        let results = run_dir.join(RESULTS_GIT);
        let packs_before = packs(&results);
        for status in [RunStatus::Running, RunStatus::Paused] {
            let got = compact_run(&run(status, 1), &run_dir).unwrap();
            assert_eq!(got, Compaction::Skipped(status));
            assert_eq!(got.reclaimed(), 0);
            assert!(got.describe().contains(status.as_str()));
        }
        assert_eq!(packs(&results), packs_before);
        assert!(run_dir.join(ORACLES_DIR).join("task").exists());
    }

    #[test]
    fn a_draft_sets_oracles_are_kept() {
        let origin = TempRepo::new();
        history(&origin, 5);
        let runs = tempfile::tempdir().unwrap();
        let (run_dir, _) = bloated_run(runs.path(), &origin);
        compact_run(&run(RunStatus::Done, 0), &run_dir).unwrap();
        assert!(
            run_dir
                .join(ORACLES_DIR)
                .join("task/verification/oracle.sh")
                .exists()
        );
    }

    #[test]
    fn a_missing_run_dir_compacts_to_nothing() {
        let runs = tempfile::tempdir().unwrap();
        let got = compact_run(&run(RunStatus::Done, 1), &runs.path().join("gone")).unwrap();
        assert_eq!(
            got,
            Compaction::Compacted {
                before: 0,
                after: 0
            }
        );
    }

    #[test]
    fn sizes_read_in_binary_units() {
        assert_eq!(human(512), "512 B");
        assert_eq!(human(2048), "2.0 KiB");
        assert_eq!(human(5 * 1024 * 1024 * 1024 + 512 * 1024 * 1024), "5.5 GiB");
    }
}
