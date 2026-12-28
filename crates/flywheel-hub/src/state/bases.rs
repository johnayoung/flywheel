use super::*;
use crate::sweep::reap::Link;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    at: DateTime<Utc>,
    worktree: WorktreeRef,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Base {
    link: Link,
    #[serde(flatten)]
    first: Entry,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    others: Vec<Entry>,
}

impl Base {
    pub(super) fn repo(&self) -> &Path {
        &self.first.worktree.repo
    }

    fn branch(&self, branch: &str) -> Option<&Entry> {
        std::iter::once(&self.first)
            .chain(&self.others)
            .find(|e| e.worktree.branch == branch)
    }
}

impl StateDoc {
    pub(super) fn recorded_base(&self, path: &Path, branch: &str, link: &Link) -> Option<String> {
        let retained = self
            .worktree_bases
            .get(path)
            .filter(|b| b.link == *link)
            .and_then(|b| b.branch(branch));
        let records = self
            .sessions
            .iter()
            .filter_map(|s| {
                let live = !matches!(s.state, SessionState::Exited { .. });
                s.worktree.as_ref().map(|w| (live, s.created_at, w))
            })
            .chain(self.changes.iter().map(|c| (false, c.at, &c.worktree)))
            .filter(|(_, _, w)| w.branch == branch && w.link.as_ref() == Some(link));
        crate::sweep::reap::newest_base(
            path,
            records
                .chain(retained.map(|e| (false, e.at, &e.worktree)))
                .filter(|(_, at, _)| *at >= link.created),
        )
    }

    pub(super) fn restore_bases(&mut self, legacy: bool) -> bool {
        let mut changed = false;
        let records = self
            .sessions
            .iter_mut()
            .filter_map(|s| s.worktree.as_mut().map(|w| (s.created_at, w)))
            .chain(self.changes.iter_mut().map(|c| (c.at, &mut c.worktree)));
        for (at, worktree) in records {
            if legacy && worktree.link.is_none() {
                worktree.link = worktree.path.canonical().ok().and_then(|path| {
                    self.worktree_bases
                        .get(&path)
                        .map(|b| b.link.clone())
                        .or_else(|| Link::read(&path))
                        .filter(|link| at >= link.created)
                });
            }
            changed |= remember(&mut self.worktree_bases, worktree, at).is_some();
        }
        changed
    }
}

pub(super) fn remember(
    bases: &mut BTreeMap<PathBuf, Base>,
    worktree: &WorktreeRef,
    at: DateTime<Utc>,
) -> Option<impl FnOnce(&mut StateDoc) + use<>> {
    let link = worktree.link.as_ref()?;
    let path = worktree.path.canonical().ok()?;
    if at < link.created || Link::read(&path).as_ref() != Some(link) {
        return None;
    }
    let current = bases.get(&path).filter(|b| b.link == *link);
    if current
        .and_then(|b| b.branch(&worktree.branch))
        .is_some_and(|e| e.at >= at)
    {
        return None;
    }
    let entry = Entry {
        at,
        worktree: worktree.clone(),
    };
    let mut others = Vec::new();
    if let Some(base) = current {
        others.extend(
            std::iter::once(&base.first)
                .chain(&base.others)
                .filter(|e| e.worktree.branch != worktree.branch)
                .cloned(),
        );
    }
    let previous = bases.insert(
        path.clone(),
        Base {
            link: link.clone(),
            first: entry,
            others,
        },
    );
    Some(move |doc: &mut StateDoc| {
        if let Some(old) = previous {
            doc.worktree_bases.insert(path, old);
        } else {
            doc.worktree_bases.remove(&path);
        }
    })
}
