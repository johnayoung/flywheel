use super::{MAX_LINE_BYTES, READ_CHUNK};
use std::fs::File;
use std::io::{Read as _, Seek, SeekFrom};
use std::path::PathBuf;
use std::time::Instant;

#[derive(Debug, PartialEq, Eq)]
pub enum Read<'a> {
    Restart,
    Line { bytes: &'a [u8], start: u64 },
}

#[derive(Debug, Default)]
pub struct JsonlTail {
    pub(crate) path: PathBuf,
    offset: u64,
    line_start: u64,
    identity: Option<(u64, u64)>,
    pub(crate) pending: Vec<u8>,
    skipping: bool,
}

impl JsonlTail {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            ..Self::default()
        }
    }

    pub fn resume(path: PathBuf, offset: u64, identity: Option<(u64, u64)>) -> Self {
        Self {
            path,
            offset,
            line_start: offset,
            identity,
            ..Self::default()
        }
    }

    pub fn position(&self) -> u64 {
        self.line_start
    }

    pub fn identity(&self) -> Option<(u64, u64)> {
        self.identity
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    pub fn read(
        &mut self,
        deadline: Option<Instant>,
        each: &mut dyn FnMut(Read<'_>),
    ) -> std::io::Result<bool> {
        let mut file = File::open(&self.path)?;
        let meta = file.metadata()?;
        let identity = crate::util::open_identity(&file)?;
        if self.identity.is_some_and(|known| known != identity) || meta.len() < self.offset {
            self.offset = 0;
            self.line_start = 0;
            self.pending.clear();
            self.skipping = false;
            each(Read::Restart);
        }
        self.identity = Some(identity);
        if meta.len() == self.offset {
            return Ok(true);
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let mut chunk = vec![0u8; READ_CHUNK];
        loop {
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Ok(false);
            }
            let n = file.read(&mut chunk)?;
            if n == 0 {
                return Ok(true);
            }
            let base = self.offset;
            self.offset += n as u64;
            let mut rest = &chunk[..n];
            let mut at_in_chunk = 0usize;
            while let Some(at) = rest.iter().position(|&b| b == b'\n') {
                let (head, tail) = rest.split_at(at);
                rest = &tail[1..];
                at_in_chunk += at + 1;
                let start = self.line_start;
                self.line_start = base + at_in_chunk as u64;
                if self.skipping {
                    self.skipping = false;
                    continue;
                }
                if self.pending.len() + head.len() > MAX_LINE_BYTES {
                    self.pending = Vec::new();
                } else if self.pending.is_empty() {
                    each(Read::Line { bytes: head, start });
                } else {
                    self.pending.extend_from_slice(head);
                    let line = std::mem::take(&mut self.pending);
                    each(Read::Line {
                        bytes: &line,
                        start,
                    });
                }
            }
            if !self.skipping {
                if self.pending.len() + rest.len() > MAX_LINE_BYTES {
                    self.pending = Vec::new();
                    self.skipping = true;
                } else {
                    self.pending.extend_from_slice(rest);
                }
            }
        }
    }
}
