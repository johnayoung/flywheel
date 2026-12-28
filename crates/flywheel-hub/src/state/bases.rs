use super::*;
use crate::sweep::reap::Link;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Base {
    link: Link,
    at: DateTime<Utc>,
    pub(super) worktree: WorktreeRef,
}

impl StateDoc {
    fn records(&self) -> impl Iterator<Item = (bool, DateTime<Utc>, &WorktreeRef)> {
        self.sessions
            .iter()
            .filter_map(|s| {
                let live = !matches!(s.state, SessionState::Exited { .. });
                s.worktree.as_ref().map(|w| (live, s.created_at, w))
            })
            .chain(self.changes.iter().map(|c| (false, c.at, &c.worktree)))
    }

    pub(super) fn recorded_base(&self, path: &Path, branch: &str, link: &Link) -> Option<String> {
        let retained = self.worktree_bases.get(path);
        if retained.is_some_and(|b| b.link != *link) {
            return None;
        }
        crate::sweep::reap::newest_base(
            path,
            self.records()
                .chain(retained.map(|b| (false, b.at, &b.worktree)))
                .filter(|(_, at, w)| w.branch == branch && *at >= link.created),
        )
    }

    pub(super) fn restore_bases(&mut self) -> bool {
        let mut missing = BTreeMap::new();
        for (_, at, worktree) in self.records() {
            if worktree
                .path
                .canonical()
                .is_ok_and(|path| !self.worktree_bases.contains_key(&path))
            {
                drop(remember(&mut missing, worktree, at));
            }
        }
        let changed = !missing.is_empty();
        self.worktree_bases.append(&mut missing);
        changed
    }
}

pub(super) fn remember(
    bases: &mut BTreeMap<PathBuf, Base>,
    worktree: &WorktreeRef,
    at: DateTime<Utc>,
) -> Option<impl FnOnce(&mut StateDoc) + use<>> {
    let path = worktree.path.canonical().ok()?;
    let link = Link::read(&path)?;
    if at < link.created
        || bases
            .get(&path)
            .is_some_and(|b| b.link == link && b.at >= at)
    {
        return None;
    }
    let previous = bases.insert(
        path.clone(),
        Base {
            link,
            at,
            worktree: worktree.clone(),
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
