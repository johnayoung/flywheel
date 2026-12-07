use crate::agent::SessionKind;
use crate::agentlog::Format;
pub use crate::agentlog::{MAX_LINE_BYTES, Role, tool_text};
use crate::commands::Command;
use crate::hub::{Hub, HubError, SessionView};
use crate::pty::PtySession;
use crate::state::{SessionState, StateError};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

mod page;
mod scan;
mod transcripts;

pub use page::{PageMessage, TranscriptPage};
pub use scan::{Matcher, Snippet, snippet};
pub use transcripts::{Extracted, MessageMeta, claude_messages, codex_messages, messages_of};

use scan::{Corpus, head_chars, scan};
use transcripts::TranscriptIndex;

pub const MAX_QUERY_BYTES: usize = 1024;
pub const DEFAULT_LIMIT: usize = 200;
pub const MAX_LIMIT: usize = 2000;
pub const DEFAULT_PER_SESSION: usize = 20;
pub const MAX_PER_SESSION: usize = 1000;
pub const TIME_BUDGET: Duration = Duration::from_millis(1500);
pub const REGEX_SIZE_LIMIT: usize = 1 << 20;
pub const MAX_CONCURRENT: usize = 2;
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;
pub const MAX_TRANSCRIPT_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_INDEX_BYTES: usize = 256 * 1024 * 1024;
pub const TRANSCRIPT_IDLE: Duration = Duration::from_secs(10 * 60);
pub const MAX_OFFSET: usize = 100_000;
pub const MAX_PAGE_MESSAGES: usize = 200;
const BEFORE_CHARS: usize = 160;
const SNIPPET_CHARS: usize = 320;
const MATCH_CHARS: usize = 200;
const MATCH_TEXT_CHARS: usize = 1000;
const LOCATE_RETRY: Duration = Duration::from_secs(5);
const CLOCK_EVERY: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Scrollback,
    Transcript,
    Commands,
}

impl Source {
    pub const ALL: [Self; 3] = [Self::Scrollback, Self::Transcript, Self::Commands];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Scrollback => "scrollback",
            Self::Transcript => "transcript",
            Self::Commands => "commands",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.as_str() == name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Screen {
    Primary,
    Alternate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    Text,
    Tool,
    Result,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum Hit {
    Scrollback {
        screen: Screen,
        index: usize,
        from_end: usize,
        matches: usize,
        match_text: String,
        occurrence: usize,
        #[serde(flatten)]
        snippet: Snippet,
    },
    Transcript {
        index: u64,
        message_id: String,
        role: Role,
        kind: MessageKind,
        #[serde(skip_serializing_if = "Option::is_none")]
        tool: Option<String>,
        timestamp: Option<String>,
        matches: usize,
        #[serde(flatten)]
        snippet: Snippet,
    },
    Commands {
        seq: u64,
        lang: Option<String>,
        shell: bool,
        timestamp: Option<String>,
        matches: usize,
        #[serde(flatten)]
        snippet: Snippet,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Counts {
    pub scrollback: usize,
    pub transcript: usize,
    pub commands: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionGroup {
    pub session_id: String,
    pub session: String,
    pub workspace_id: String,
    pub workspace: String,
    pub kind: SessionKind,
    pub state: &'static str,
    pub terminal: bool,
    pub conversation: Option<String>,
    pub hits: Vec<Hit>,
    pub counts: Counts,
    pub more: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Searched {
    pub sessions: usize,
    pub lines: usize,
    pub messages: usize,
    pub commands: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchResponse {
    pub query: String,
    pub regex: bool,
    pub case_sensitive: bool,
    pub sources: Vec<Source>,
    pub groups: Vec<SessionGroup>,
    pub hits: usize,
    pub truncated: bool,
    pub offset: usize,
    pub partial: bool,
    pub elapsed_ms: u64,
    pub searched: Searched,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct SearchRequest {
    pub query: String,
    pub regex: bool,
    pub case_sensitive: bool,
    pub workspace: Option<String>,
    pub session: Option<String>,
    pub kinds: Vec<SessionKind>,
    pub sources: Vec<Source>,
    pub limit: usize,
    pub per_session: usize,
    pub offset: usize,
    pub budget: Duration,
}

impl SearchRequest {
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            regex: false,
            case_sensitive: false,
            workspace: None,
            session: None,
            kinds: Vec::new(),
            sources: Source::ALL.to_vec(),
            limit: DEFAULT_LIMIT,
            per_session: DEFAULT_PER_SESSION,
            offset: 0,
            budget: TIME_BUDGET,
        }
    }
}

#[derive(Debug)]
struct TranscriptSlot {
    format: Format,
    index: Mutex<TranscriptIndex>,
    bytes: AtomicUsize,
    used: Mutex<Instant>,
}

impl TranscriptSlot {
    fn lock(&self) -> MutexGuard<'_, TranscriptIndex> {
        *self.used.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
        self.index.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn settle(&self, index: &TranscriptIndex) {
        self.bytes.store(index.footprint(), Ordering::Relaxed);
    }

    fn used(&self) -> Instant {
        *self.used.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Debug)]
struct ScrollEntry {
    primary: Corpus,
    alternate: Option<Corpus>,
}

#[derive(Debug, Clone)]
struct Located {
    conversation: Option<String>,
    file: Option<(PathBuf, Format)>,
    at: Instant,
}

#[derive(Debug)]
pub struct SearchIndex {
    permits: Arc<tokio::sync::Semaphore>,
    located: Mutex<HashMap<String, Located>>,
    transcripts: Mutex<HashMap<PathBuf, Arc<TranscriptSlot>>>,
}

impl Default for SearchIndex {
    fn default() -> Self {
        Self {
            permits: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT)),
            located: Mutex::new(HashMap::new()),
            transcripts: Mutex::new(HashMap::new()),
        }
    }
}

impl SearchIndex {
    pub async fn permit(&self) -> tokio::sync::OwnedSemaphorePermit {
        Arc::clone(&self.permits)
            .acquire_owned()
            .await
            .expect("the search semaphore is never closed")
    }

    fn scroll_entry(pty: &PtySession) -> ScrollEntry {
        let text = pty.search_text();
        ScrollEntry {
            primary: Corpus {
                text: text.primary.text,
                starts: text.primary.starts,
            },
            alternate: text.alternate.as_ref().map(Corpus::from_units),
        }
    }

    fn transcript(&self, path: &Path, format: Format) -> Arc<TranscriptSlot> {
        let mut transcripts = self
            .transcripts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(slot) = transcripts.get(path).filter(|s| s.format == format) {
            return Arc::clone(slot);
        }
        let slot = Arc::new(TranscriptSlot {
            format,
            index: Mutex::new(TranscriptIndex::new(path.to_path_buf(), format)),
            bytes: AtomicUsize::new(0),
            used: Mutex::new(Instant::now()),
        });
        transcripts.insert(path.to_path_buf(), Arc::clone(&slot));
        slot
    }

    #[cfg(test)]
    pub fn transcript_bytes(&self) -> usize {
        self.transcripts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .map(|s| s.bytes.load(Ordering::Relaxed))
            .sum()
    }

    #[cfg(test)]
    pub fn transcript_count(&self) -> usize {
        self.transcripts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    pub fn sweep(&self) {
        self.sweep_with(MAX_INDEX_BYTES, TRANSCRIPT_IDLE);
    }

    fn sweep_with(&self, cap: usize, idle: Duration) {
        let mut transcripts = self
            .transcripts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let free = |slot: &Arc<TranscriptSlot>| Arc::strong_count(slot) == 1;
        transcripts.retain(|_, slot| !free(slot) || slot.used().elapsed() < idle);
        let mut total: usize = transcripts
            .values()
            .map(|s| s.bytes.load(Ordering::Relaxed))
            .sum();
        if total <= cap {
            return;
        }
        let mut oldest: Vec<(Instant, PathBuf, usize)> = transcripts
            .iter()
            .filter(|(_, slot)| free(slot))
            .map(|(path, slot)| {
                (
                    slot.used(),
                    path.clone(),
                    slot.bytes.load(Ordering::Relaxed),
                )
            })
            .collect();
        oldest.sort();
        for (_, path, bytes) in oldest {
            if total <= cap {
                break;
            }
            transcripts.remove(&path);
            total -= bytes;
        }
    }

    fn prune(&self, sessions: &HashSet<String>) {
        let mut located = self.located.lock().unwrap_or_else(PoisonError::into_inner);
        located.retain(|id, _| sessions.contains(id));
        let used: HashSet<PathBuf> = located
            .values()
            .filter_map(|l| l.file.as_ref().map(|(p, _)| p.clone()))
            .collect();
        drop(located);
        self.transcripts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|path, _| used.contains(path));
    }
}

#[derive(Debug, Clone, Copy)]
struct Page {
    skip: usize,
    take: usize,
}

impl Page {
    fn keep(self) -> usize {
        self.skip + self.take
    }
}

fn state_name(state: &SessionState) -> &'static str {
    match state {
        SessionState::Running => "running",
        SessionState::Exited { .. } => "exited",
        SessionState::Stopped { .. } => "stopped",
    }
}
impl Hub {
    fn transcript_of(&self, view: &SessionView, asked: bool) -> Option<(PathBuf, Format)> {
        let record = &view.record;
        if !record.kind.is_agent() {
            return None;
        }
        let index = self.search_index();
        let cached = index
            .located
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&record.id)
            .cloned();
        if let Some(found) = cached.filter(|l| {
            l.conversation == record.agent_session_id
                && (l.file.is_some() || (!asked && l.at.elapsed() < LOCATE_RETRY))
        }) {
            return found.file;
        }
        let file = self.command_book().transcript_file(record);
        index
            .located
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                record.id.clone(),
                Located {
                    conversation: record.agent_session_id.clone(),
                    file: file.clone(),
                    at: Instant::now(),
                },
            );
        file
    }

    pub fn search(&self, request: &SearchRequest) -> Result<SearchResponse, HubError> {
        let started = Instant::now();
        let deadline = started + request.budget;
        let matcher = Matcher::new(&request.query, request.regex, request.case_sensitive)
            .map_err(StateError::Invalid)?;
        let limit = request.limit.clamp(1, MAX_LIMIT);
        let per_session = request.per_session.clamp(1, MAX_PER_SESSION);
        let offset = request.offset.min(MAX_OFFSET);
        let sources: Vec<Source> = Source::ALL
            .into_iter()
            .filter(|s| request.sources.contains(s))
            .collect();
        if let Some(id) = &request.workspace {
            self.workspace(id)?;
        }
        if let Some(id) = &request.session {
            self.session(id)?;
        }
        let workspaces: HashMap<String, String> = self
            .workspaces()
            .into_iter()
            .map(|w| (w.id, w.name))
            .collect();
        let all = self.sessions(None);
        let ids: HashSet<String> = all.iter().map(|s| s.record.id.clone()).collect();
        self.search_index().prune(&ids);

        let mut response = SearchResponse {
            query: request.query.clone(),
            regex: request.regex,
            case_sensitive: request.case_sensitive,
            sources: sources.clone(),
            groups: Vec::new(),
            hits: 0,
            truncated: false,
            offset,
            partial: false,
            elapsed_ms: 0,
            searched: Searched::default(),
            notes: Vec::new(),
        };
        let wanted = all.into_iter().filter(|view| {
            let r = &view.record;
            request
                .workspace
                .as_ref()
                .is_none_or(|w| &r.workspace_id == w)
                && request.session.as_ref().is_none_or(|s| &r.id == s)
                && (request.kinds.is_empty() || request.kinds.contains(&r.kind))
        });
        for view in wanted {
            if Instant::now() >= deadline {
                response.partial = true;
                break;
            }
            let counting = response.hits >= limit;
            if counting {
                response.truncated = true;
            }
            let page = if counting {
                Page { skip: 0, take: 0 }
            } else {
                Page {
                    skip: offset,
                    take: per_session,
                }
            };
            response.searched.sessions += 1;
            let record = &view.record;
            let mut group = SessionGroup {
                session_id: record.id.clone(),
                session: record.name.clone(),
                workspace_id: record.workspace_id.clone(),
                workspace: workspaces
                    .get(&record.workspace_id)
                    .cloned()
                    .unwrap_or_default(),
                kind: record.kind,
                state: state_name(&record.state),
                terminal: view.live.is_some(),
                conversation: record.agent_session_id.clone(),
                hits: Vec::new(),
                counts: Counts::default(),
                more: false,
            };
            for &source in &sources {
                if Instant::now() >= deadline {
                    response.partial = true;
                    break;
                }
                let complete = match source {
                    Source::Scrollback => self.search_scrollback(
                        &view,
                        &matcher,
                        page,
                        deadline,
                        &mut group,
                        &mut response.searched,
                    ),
                    Source::Transcript => self.search_transcript(
                        &view,
                        &matcher,
                        page,
                        deadline,
                        &mut group,
                        &mut response,
                    ),
                    Source::Commands => {
                        self.search_commands(
                            &view,
                            &matcher,
                            page,
                            &mut group,
                            &mut response.searched,
                        );
                        true
                    }
                };
                if !complete {
                    response.partial = true;
                }
            }
            if group.hits.is_empty() && !group.more {
                continue;
            }
            let room = limit.saturating_sub(response.hits);
            if group.hits.len() > room {
                group.hits.truncate(room);
                group.more = true;
                response.truncated = true;
            }
            response.hits += group.hits.len();
            response.groups.push(group);
        }
        response.elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(response)
    }

    fn search_scrollback(
        &self,
        view: &SessionView,
        matcher: &Matcher,
        page: Page,
        deadline: Instant,
        group: &mut SessionGroup,
        searched: &mut Searched,
    ) -> bool {
        let keep = page.keep();
        let Some(pty) = self.live_session(&view.record.id) else {
            return true;
        };
        let entry = SearchIndex::scroll_entry(&pty);
        let mut complete = true;
        let mut hits = Vec::new();
        let screens = entry
            .alternate
            .as_ref()
            .map(|c| (Screen::Alternate, c))
            .into_iter()
            .chain(std::iter::once((Screen::Primary, &entry.primary)));
        for (screen, corpus) in screens {
            searched.lines += corpus.len();
            let found = scan(corpus, matcher, keep.saturating_sub(hits.len()), deadline);
            complete &= found.complete;
            group.counts.scrollback += found.units;
            for hit in found.hits.iter().rev() {
                let line = corpus.unit(hit.unit);
                let (match_text, _) = head_chars(&line[hit.start..hit.end], MATCH_TEXT_CHARS);
                hits.push(Hit::Scrollback {
                    screen,
                    index: hit.unit,
                    from_end: corpus.len() - 1 - hit.unit,
                    matches: hit.matches,
                    occurrence: line[..hit.start].matches(match_text).count(),
                    match_text: match_text.to_owned(),
                    snippet: snippet(line, hit.start, hit.end),
                });
            }
            if !complete {
                break;
            }
        }
        group.more |= group.counts.scrollback > hits.len();
        group.hits.extend(hits.into_iter().skip(page.skip));
        complete
    }

    fn search_transcript(
        &self,
        view: &SessionView,
        matcher: &Matcher,
        page: Page,
        deadline: Instant,
        group: &mut SessionGroup,
        response: &mut SearchResponse,
    ) -> bool {
        let Some((path, format)) = self.transcript_of(view, false) else {
            return true;
        };
        let slot = self.search_index().transcript(&path, format);
        let mut index = slot.lock();
        let read = index.update(deadline);
        slot.settle(&index);
        if let Some(error) = &index.error {
            response
                .notes
                .push(format!("{}: {error}", view.record.label()));
        }
        response.searched.messages += index.messages.len();
        let found = scan(&index.corpus, matcher, page.keep(), deadline);
        group.counts.transcript += found.units;
        group.more |= found.units > found.hits.len();
        for hit in found.hits.iter().rev().skip(page.skip) {
            let meta = &index.messages[hit.unit];
            let text = index.corpus.unit(hit.unit);
            group.hits.push(Hit::Transcript {
                index: meta.index,
                message_id: meta.message_id.clone(),
                role: meta.role,
                kind: meta.kind,
                tool: meta.tool.clone(),
                timestamp: meta.timestamp.clone(),
                matches: hit.matches,
                snippet: snippet(text, hit.start, hit.end),
            });
        }
        drop(index);
        drop(slot);
        self.search_index().sweep();
        read && found.complete
    }

    fn search_commands(
        &self,
        view: &SessionView,
        matcher: &Matcher,
        page: Page,
        group: &mut SessionGroup,
        searched: &mut Searched,
    ) {
        let keep = page.keep();
        if !view.record.kind.is_agent() {
            return;
        }
        let running = view.live.as_ref().is_some_and(|l| l.pid.is_some());
        if running {
            self.refresh_commands(&view.record);
        }
        let mut hits = Vec::new();
        let mut count = 0;
        self.command_book()
            .visit_commands(&view.record.id, |command: &Command| {
                searched.commands += 1;
                let mut matches = matcher.find_iter(&command.text);
                if let Some((start, end)) = matches.next() {
                    count += 1;
                    if hits.len() < keep {
                        hits.push(Hit::Commands {
                            seq: command.seq,
                            lang: command.lang.clone(),
                            shell: command.shell,
                            timestamp: command.timestamp.clone(),
                            matches: 1 + matches.count(),
                            snippet: snippet(&command.text, start, end),
                        });
                    }
                }
                true
            });
        group.counts.commands += count;
        group.more |= count > hits.len();
        group.hits.extend(hits.into_iter().skip(page.skip));
    }
}

#[cfg(test)]
mod tests;
