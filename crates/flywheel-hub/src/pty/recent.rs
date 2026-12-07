use axum::body::Bytes;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

pub const RECENT_BYTES: usize = 512 * 1024;

const RESIZE_COST: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecentItem {
    Output(Bytes),
    Resize { cols: u16, rows: u16 },
}

#[derive(Debug)]
pub(crate) struct Recent {
    items: VecDeque<(u64, RecentItem)>,
    bytes: usize,
    start: u64,
}

impl Recent {
    pub(crate) fn new(seq: u64) -> Self {
        Self {
            items: VecDeque::new(),
            bytes: 0,
            start: seq,
        }
    }

    pub(crate) fn push(&mut self, seq: u64, item: RecentItem) {
        if let RecentItem::Resize { .. } = item
            && let Some((at, last @ RecentItem::Resize { .. })) = self.items.back_mut()
            && *at == seq
        {
            *last = item;
            return;
        }
        self.bytes += cost(&item);
        self.items.push_back((seq, item));
        while self.bytes > RECENT_BYTES {
            let Some((at, dropped)) = self.items.pop_front() else {
                break;
            };
            self.bytes -= cost(&dropped);
            let end = match &dropped {
                RecentItem::Output(bytes) => at + bytes.len() as u64,
                RecentItem::Resize { .. } => at + 1,
            };
            self.start = self.start.max(end);
        }
    }

    pub(crate) fn since(&self, seq: u64, end: u64) -> Option<Vec<RecentItem>> {
        if seq < self.start || seq > end {
            return None;
        }
        let mut out = Vec::new();
        for (at, item) in &self.items {
            match item {
                RecentItem::Output(bytes) => {
                    let stop = at + bytes.len() as u64;
                    if stop <= seq {
                        continue;
                    }
                    let from = usize::try_from(seq.saturating_sub(*at)).unwrap_or(usize::MAX);
                    out.push(RecentItem::Output(bytes.slice(from..)));
                }
                RecentItem::Resize { .. } => {
                    if *at >= seq {
                        out.push(item.clone());
                    }
                }
            }
        }
        Some(out)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RecentExport {
    start: u64,
    items: Vec<ExportItem>,
    output: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ExportItem {
    Output { seq: u64, len: usize },
    Resize { seq: u64, cols: u16, rows: u16 },
}

impl Recent {
    pub(crate) fn export(&self) -> RecentExport {
        let mut output = Vec::new();
        let items = self
            .items
            .iter()
            .map(|(seq, item)| match item {
                RecentItem::Output(bytes) => {
                    output.extend_from_slice(bytes);
                    ExportItem::Output {
                        seq: *seq,
                        len: bytes.len(),
                    }
                }
                RecentItem::Resize { cols, rows } => ExportItem::Resize {
                    seq: *seq,
                    cols: *cols,
                    rows: *rows,
                },
            })
            .collect();
        RecentExport {
            start: self.start,
            items,
            output: base64::engine::general_purpose::STANDARD.encode(output),
        }
    }

    pub(crate) fn restore(export: Option<RecentExport>, end: u64) -> Self {
        export
            .and_then(|export| Self::rebuild(export, end))
            .unwrap_or_else(|| Self::new(end))
    }

    fn rebuild(export: RecentExport, end: u64) -> Option<Self> {
        let output = Bytes::from(
            base64::engine::general_purpose::STANDARD
                .decode(export.output)
                .ok()?,
        );
        let mut recent = Self::new(export.start);
        let mut taken = 0usize;
        let mut at = None;
        for item in export.items {
            let (seq, item) = match item {
                ExportItem::Output { seq, len } => {
                    let bytes = output.get(taken..taken.checked_add(len)?)?;
                    taken += len;
                    (seq, RecentItem::Output(output.slice_ref(bytes)))
                }
                ExportItem::Resize { seq, cols, rows } => (seq, RecentItem::Resize { cols, rows }),
            };
            if at.is_some_and(|at| seq != at) || seq > end {
                return None;
            }
            let next = seq + output_len(std::slice::from_ref(&item)) as u64;
            at = Some(next);
            recent.push(seq, item);
        }
        (taken == output.len() && at.unwrap_or(end) == end && recent.start <= end).then_some(recent)
    }
}

fn cost(item: &RecentItem) -> usize {
    match item {
        RecentItem::Output(bytes) => bytes.len(),
        RecentItem::Resize { .. } => RESIZE_COST,
    }
}

pub fn output_len(items: &[RecentItem]) -> usize {
    items
        .iter()
        .map(|item| match item {
            RecentItem::Output(bytes) => bytes.len(),
            RecentItem::Resize { .. } => 0,
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn out(s: &str) -> RecentItem {
        RecentItem::Output(Bytes::copy_from_slice(s.as_bytes()))
    }

    fn joined(items: &[RecentItem]) -> String {
        items
            .iter()
            .map(|i| match i {
                RecentItem::Output(b) => String::from_utf8_lossy(b).into_owned(),
                RecentItem::Resize { cols, rows } => format!("[{cols}x{rows}]"),
            })
            .collect()
    }

    #[test]
    fn replays_from_any_offset_mid_chunk_with_resizes_in_order() {
        let mut recent = Recent::new(100);
        recent.push(100, out("hello "));
        recent.push(106, RecentItem::Resize { cols: 80, rows: 24 });
        recent.push(106, out("world"));
        let end = 111;
        assert_eq!(
            joined(&recent.since(100, end).unwrap()),
            "hello [80x24]world"
        );
        assert_eq!(joined(&recent.since(103, end).unwrap()), "lo [80x24]world");
        assert_eq!(joined(&recent.since(106, end).unwrap()), "[80x24]world");
        assert_eq!(joined(&recent.since(111, end).unwrap()), "");
        assert!(recent.since(99, end).is_none(), "before what is kept");
        assert!(recent.since(112, end).is_none(), "past the output");
    }

    #[test]
    fn export_restores_what_a_viewer_resumes_from() {
        let mut recent = Recent::new(100);
        recent.push(100, out("hello "));
        recent.push(106, RecentItem::Resize { cols: 80, rows: 24 });
        recent.push(106, out("world"));
        let back = Recent::restore(Some(recent.export()), 111);
        assert_eq!(joined(&back.since(103, 111).unwrap()), "lo [80x24]world");
        assert!(back.since(99, 111).is_none());
        let off = Recent::restore(Some(recent.export()), 120);
        assert!(off.since(103, 120).is_none());
        assert_eq!(joined(&off.since(120, 120).unwrap()), "");
        let mut bad = recent.export();
        bad.output.push('!');
        assert!(Recent::restore(Some(bad), 111).since(103, 111).is_none());
        assert!(Recent::restore(None, 111).since(103, 111).is_none());
    }

    #[test]
    fn forgets_the_oldest_beyond_its_budget() {
        let mut recent = Recent::new(0);
        let chunk = "x".repeat(RECENT_BYTES / 4);
        let mut seq = 0;
        for _ in 0..6 {
            recent.push(seq, out(&chunk));
            seq += chunk.len() as u64;
        }
        let kept = recent.since(seq - 4 * chunk.len() as u64, seq).unwrap();
        assert_eq!(output_len(&kept), 4 * chunk.len());
        recent.push(seq, RecentItem::Resize { cols: 10, rows: 5 });
        assert!(recent.since(0, seq).is_none());
        assert!(recent.since(seq - 4 * chunk.len() as u64, seq).is_none());
        let kept = recent.since(seq - 3 * chunk.len() as u64, seq).unwrap();
        assert_eq!(output_len(&kept), 3 * chunk.len());
        assert!(recent.bytes <= RECENT_BYTES);
        let mut recent = Recent::new(0);
        recent.push(0, RecentItem::Resize { cols: 10, rows: 5 });
        recent.push(0, out(&"y".repeat(RECENT_BYTES)));
        recent.push(RECENT_BYTES as u64, out("z"));
        assert!(recent.since(0, RECENT_BYTES as u64 + 1).is_none());
    }

    #[test]
    fn resizes_are_bounded_too() {
        let mut recent = Recent::new(0);
        recent.push(0, out("ab"));
        for n in 0..10_000u16 {
            recent.push(
                2,
                RecentItem::Resize {
                    cols: 80 + n % 2,
                    rows: 24,
                },
            );
        }
        assert_eq!(recent.items.len(), 2);
        assert_eq!(joined(&recent.since(0, 2).unwrap()), "ab[81x24]");
        let mut recent = Recent::new(0);
        let mut seq = 0;
        for n in 0..100_000u64 {
            recent.push(
                seq,
                RecentItem::Resize {
                    cols: 80 + (n % 2) as u16,
                    rows: 24,
                },
            );
            recent.push(seq, out("x"));
            seq += 1;
        }
        assert!(recent.bytes <= RECENT_BYTES);
        assert!(recent.items.len() <= RECENT_BYTES / RESIZE_COST * 2);
        let kept = recent.since(seq - 10, seq).expect("the recent end is kept");
        assert_eq!(output_len(&kept), 10);
    }
}
