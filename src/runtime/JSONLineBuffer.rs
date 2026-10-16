use bun_collections::VecExt;
use bun_core::strings;

/// Buffer for newline-delimited data that tracks scan positions to avoid O(n²) scanning.
/// Each byte is scanned exactly once. We track:
/// - newline_pos: position of first known newline (if any)
/// - scanned_pos: how far we've scanned (bytes before this have been checked)
/// - head: offset into the buffer where unconsumed data starts (avoids copying on each consume)
///
/// When data arrives, we only scan the NEW bytes.
/// When we consume a message, we just advance `head` instead of copying.
/// Compaction only happens when head exceeds a threshold.
///
/// A line holds at most `max_line` bytes, newline excluded. The bytes that would take the
/// first unconsumed line past that are refused before they are stored, so a peer that never
/// sends a newline cannot make the buffer hold more than one line.
pub(crate) struct JSONLineBuffer {
    data: Vec<u8>,
    /// Offset into data where unconsumed content starts.
    head: usize,
    /// Position of a known upcoming newline relative to head, if any. At most `max_line`.
    newline_pos: Option<usize>,
    /// How far we've scanned for newlines relative to head. With no known newline this is
    /// the length of the unfinished line, at most `max_line`.
    scanned_pos: usize,
    /// Longest line handed out, newline excluded.
    max_line: usize,
    /// Sticky: a line passed `max_line`. The storage is freed and later bytes are dropped.
    too_long: bool,
}

/// Return type of [`JSONLineBuffer::line`]: the state of the first unconsumed line.
pub(crate) enum Line<'a> {
    /// A complete line, newline excluded.
    Ready(&'a [u8]),
    /// The line has no newline yet.
    Pending,
    /// A line, finished or not, passed `max_line` bytes. Nothing more is handed out.
    TooLong,
}

impl JSONLineBuffer {
    /// Compact the buffer when head exceeds this threshold.
    const COMPACTION_THRESHOLD: usize = 16 * 1024 * 1024; // 16 MB

    pub(crate) fn new(max_line: usize) -> Self {
        Self {
            data: Vec::new(),
            head: 0,
            newline_pos: None,
            scanned_pos: 0,
            max_line,
            too_long: false,
        }
    }

    /// Get the active (unconsumed) portion of the buffer.
    fn active_slice(&self) -> &[u8] {
        &self.data.slice()[self.head..]
    }

    /// Scan for newline in unscanned portion of the buffer. Refuses the first line when the
    /// scan shows that it passed `max_line`.
    fn scan_for_newline(&mut self) {
        if self.newline_pos.is_some() {
            return;
        }
        let slice = self.active_slice();
        let active_len = slice.len();
        if self.scanned_pos >= active_len {
            return;
        }

        let unscanned = &slice[self.scanned_pos..];
        let line_len = if let Some(local_idx) = strings::index_of_char_usize(unscanned, b'\n') {
            let pos = self.scanned_pos + local_idx;
            self.newline_pos = Some(pos);
            self.scanned_pos = pos + 1; // Only scanned up to (and including) the newline
            pos
        } else {
            self.scanned_pos = active_len; // No newline, scanned everything
            active_len
        };
        if line_len > self.max_line {
            self.refuse();
        }
    }

    /// Refuse the first unconsumed line and everything behind it. The storage is freed here:
    /// the channel is about to close and nothing buffered is read again.
    fn refuse(&mut self) {
        *self = Self {
            too_long: true,
            ..Self::new(self.max_line)
        };
    }

    /// Make room for `additional` more bytes. The capacity doubles as in `Vec`, but not past
    /// what the longest line and its newline need, so a line that nears `max_line` does not
    /// reserve twice the limit.
    fn reserve(&mut self, additional: usize) {
        let required = self.data.len() + additional;
        if required <= self.data.capacity() {
            return;
        }
        let ceiling = self.head.saturating_add(self.max_line).saturating_add(1);
        let target = required.max((self.data.capacity() * 2).min(ceiling));
        self.data.reserve_exact(target - self.data.len());
    }

    /// Compact the buffer by moving data to the front. Called when head exceeds threshold.
    fn compact(&mut self) {
        if self.head == 0 {
            return;
        }
        self.data.drain_front(self.head);
        self.head = 0;
    }

    /// Append bytes to the buffer, scanning only new data for newline. The scan runs before
    /// the copy: bytes that take the unfinished line past `max_line` are not stored.
    pub(crate) fn append(&mut self, bytes: &[u8]) {
        if self.too_long {
            return;
        }
        if self.newline_pos.is_some() {
            // A complete line still waits to be consumed. What follows it is scanned then.
            self.reserve(bytes.len());
            self.data.extend_from_slice(bytes);
            return;
        }
        // No newline is known, so everything unconsumed is one unfinished line.
        let pending = self.scanned_pos;
        debug_assert_eq!(pending, self.data.len() - self.head);
        let newline = strings::index_of_char_usize(bytes, b'\n');
        if pending + newline.unwrap_or(bytes.len()) > self.max_line {
            self.refuse();
            return;
        }
        self.reserve(bytes.len());
        self.data.extend_from_slice(bytes);
        if let Some(local_idx) = newline {
            let pos = pending + local_idx;
            self.newline_pos = Some(pos);
            self.scanned_pos = pos + 1; // Only scanned up to (and including) the newline
        } else {
            self.scanned_pos = pending + bytes.len(); // No newline, scanned everything
        }
    }

    /// The state of the first unconsumed line.
    pub(crate) fn line(&self) -> Line<'_> {
        if self.too_long {
            return Line::TooLong;
        }
        match self.newline_pos {
            Some(pos) => Line::Ready(&self.active_slice()[..pos]),
            None => Line::Pending,
        }
    }

    /// Consume the line that [`JSONLineBuffer::line`] returned as `Ready`, with its newline.
    /// Just advances head offset - no copying until compaction threshold is reached.
    pub(crate) fn consume_line(&mut self) {
        let Some(pos) = self.newline_pos.take() else {
            return;
        };
        self.head += pos + 1;
        // The scan stopped right behind that newline.
        self.scanned_pos = 0;

        // Check if we've consumed everything
        if self.head >= self.data.len() {
            // Free memory if capacity exceeds threshold, otherwise just reset
            if self.data.capacity() >= Self::COMPACTION_THRESHOLD {
                self.data = Vec::<u8>::default();
            } else {
                self.data.clear();
            }
            self.head = 0;
            return;
        }

        self.scan_for_newline();

        // Compact if head exceeds threshold to avoid unbounded memory growth
        if self.head >= Self::COMPACTION_THRESHOLD {
            self.compact();
        }
    }

    /// libuv `uv_alloc_cb`: spare capacity for the next read. At most `suggested` bytes, and
    /// at most one byte more than the unfinished line may still take. That byte is enough for
    /// [`JSONLineBuffer::commit`] to see the line pass `max_line`, so the buffer does not
    /// reserve the frame length that the peer declares. Empty once a line was refused.
    ///
    /// # Safety
    /// The returned bytes are uninitialised. The caller reports how many it wrote with
    /// [`JSONLineBuffer::commit`] and does not touch the buffer in between.
    #[cfg(windows)]
    pub(crate) unsafe fn spare(&mut self, suggested: usize) -> &mut [u8] {
        if self.too_long {
            return &mut [];
        }
        let pending = if self.newline_pos.is_some() {
            0
        } else {
            self.scanned_pos
        };
        let len = suggested.min((self.max_line - pending).saturating_add(1));
        self.reserve(len);
        // SAFETY: forwarded caller contract.
        let spare = unsafe { bun_core::vec::spare_bytes_mut(&mut self.data) };
        &mut spare[..len]
    }

    /// Notify the buffer that `nread` bytes were written into the slice that
    /// [`JSONLineBuffer::spare`] returned.
    ///
    /// Takes a length, not a `&[u8]`, because the only caller's slice would
    /// alias `&mut self.data` — and only the length is used here. Passing the
    /// slice through would re-introduce the Stacked-Borrows hazard the
    /// `on_read` refactor removed.
    ///
    /// # Safety
    /// The preceding [`JSONLineBuffer::spare`] returned at least `nread` bytes and the caller
    /// wrote the first `nread` of them.
    #[cfg(windows)]
    pub(crate) unsafe fn commit(&mut self, nread: usize) {
        // SAFETY: forwarded caller contract.
        unsafe { bun_core::vec::commit_spare(&mut self.data, nread) };
        self.scan_for_newline();
    }
}

// `pub fn deinit` dropped: Vec<u8>'s Drop frees the backing allocation (global mimalloc).
