//! Owned, bounded staging for the pull-based snapshot decoder.
//!
//! [`Decoder`](super::Decoder) pulls its input synchronously through a
//! borrowed reader. Nonblocking transports instead receive a snapshot in
//! fragments; [`FeedDecoder`] owns those fragments in a bounded buffer and
//! hands them to the stock native decoder only when the caller says enough
//! input has arrived.
use std::{io::Read, mem::MaybeUninit};

use super::ProgressKind;
use crate::{
    alloc::{Allocator, Object},
    error::{Error, Result, from_result},
    ffi,
    screen::Screen,
    terminal::Terminal,
};

use ffi::{SnapshotDecoderData as Data, SnapshotDecoderOption as Opt};

/// Own callback storage through its original raw pointer. A movable Box is not
/// enough: deriving userdata from a mutable Box reborrow and then reborrowing
/// through that Box can invalidate the retained pointer's aliasing provenance.
#[derive(Debug)]
struct CallbackContext<T>(std::ptr::NonNull<T>);

impl<T> CallbackContext<T> {
    fn new(value: T) -> Self {
        // Box::into_raw yields a non-null, independently owned base pointer.
        Self(std::ptr::NonNull::from(Box::leak(Box::new(value))))
    }

    fn as_ptr(&self) -> *mut T {
        self.0.as_ptr()
    }
}

impl<T> std::ops::Deref for CallbackContext<T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: The allocation is owned here. Native accesses are synchronous
        // and never overlap one of these short-lived Rust reborrows.
        unsafe { self.0.as_ref() }
    }
}

impl<T> std::ops::DerefMut for CallbackContext<T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: As above, rooted at the same raw base native retains.
        unsafe { self.0.as_mut() }
    }
}

impl<T> Drop for CallbackContext<T> {
    fn drop(&mut self) {
        // SAFETY: Native owners release their callback before this field drops.
        // The pointer came from a leaked Box and is reclaimed exactly once.
        unsafe { drop(Box::from_raw(self.0.as_ptr())) };
    }
}

#[derive(Debug)]
struct FeedReader {
    bytes: Vec<u8>,
    offset: usize,
    max_bytes: usize,
}

impl FeedReader {
    fn new(max_bytes: usize) -> Result<Self> {
        if max_bytes == 0 {
            return Err(Error::InvalidValue);
        }
        Ok(Self {
            bytes: Vec::new(),
            offset: 0,
            max_bytes,
        })
    }

    fn feed(&mut self, bytes: &[u8]) -> Result<()> {
        self.feed_parts(bytes, &[])
    }

    fn feed_parts(&mut self, first: &[u8], second: &[u8]) -> Result<()> {
        let additional = first
            .len()
            .checked_add(second.len())
            .ok_or(Error::LimitExceeded)?;
        let Some(total) = self.bytes.len().checked_add(additional) else {
            return Err(Error::LimitExceeded);
        };
        if total > self.max_bytes {
            return Err(Error::LimitExceeded);
        }
        self.bytes
            .try_reserve(additional)
            .map_err(|_| Error::OutOfMemory)?;
        self.bytes.extend_from_slice(first);
        self.bytes.extend_from_slice(second);
        Ok(())
    }

    fn finish_operation(&mut self) {
        // Stock next may read ahead into a following record. Keep every unread
        // byte, regardless of record boundaries; native owns any lookahead it
        // already consumed. Fully consumed staging releases its allocation.
        self.bytes.drain(..self.offset);
        self.offset = 0;
        if self.bytes.is_empty() {
            self.bytes.shrink_to_fit();
        }
    }
}

impl Read for FeedReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let remaining = &self.bytes[self.offset..];
        let len = remaining.len().min(buf.len());
        buf[..len].copy_from_slice(&remaining[..len]);
        self.offset += len;
        Ok(len)
    }
}

#[derive(Debug)]
struct FeedCore<'alloc> {
    inner: Object<'alloc, ffi::SnapshotDecoderImpl>,
    // Native retains the original raw userdata pointer. Moving the owner does
    // not retag the pointee; Drop frees native state before this allocation.
    source: CallbackContext<FeedReader>,
    failed: bool,
}

impl FeedCore<'_> {
    unsafe fn new_inner(alloc: *const ffi::Allocator, max_staged_bytes: usize) -> Result<Self> {
        crate::sys::GATE.freeze();

        let source = CallbackContext::new(FeedReader::new(max_staged_bytes)?);
        // SAFETY: Source owns the raw base pointer, moves without retagging
        // its pointee, and outlives the native decoder's synchronous callbacks.
        let reader = unsafe { crate::io::to_reader_raw(source.as_ptr()) };
        let mut raw: ffi::SnapshotDecoder = std::ptr::null_mut();
        let result = unsafe { ffi::ghostty_snapshot_decoder_new(alloc, &raw mut raw, reader) };
        from_result(result)?;
        Ok(Self {
            inner: Object::new(raw)?,
            source,
            failed: false,
        })
    }

    fn feed(&mut self, bytes: &[u8]) -> Result<()> {
        if self.failed {
            return Err(Error::InvalidValue);
        }
        self.source.feed(bytes)
    }

    fn feed_parts(&mut self, first: &[u8], second: &[u8]) -> Result<()> {
        if self.failed {
            return Err(Error::InvalidValue);
        }
        self.source.feed_parts(first, second)
    }

    fn complete_operation(&mut self, result: ffi::Result::Type) -> Result<()> {
        if result != ffi::Result::SUCCESS {
            self.failed = true;
            self.source.bytes.clear();
            self.source.offset = 0;
        }
        self.source.finish_operation();
        from_result(result)
    }

    fn set<T>(&mut self, option: Opt::Type, value: &T) -> Result<()> {
        crate::sys::GATE.freeze();
        let result = unsafe {
            ffi::ghostty_snapshot_decoder_set(
                self.inner.as_raw(),
                option,
                std::ptr::from_ref(value).cast(),
            )
        };
        from_result(result)
    }

    fn get<T>(&self, tag: Data::Type) -> Result<T> {
        crate::sys::GATE.freeze();
        let mut value = MaybeUninit::<T>::zeroed();
        let result = unsafe {
            ffi::ghostty_snapshot_decoder_get(self.inner.as_raw(), tag, value.as_mut_ptr().cast())
        };
        from_result(result)?;
        // SAFETY: A successful typed getter initializes its output.
        Ok(unsafe { value.assume_init() })
    }
}

impl Drop for FeedCore<'_> {
    fn drop(&mut self) {
        crate::sys::GATE.freeze();
        // End native access to the separately owned callback context before
        // CallbackContext reclaims its Rust allocation. The native decoder does
        // not own, and does not touch, a terminal it returned at READY.
        unsafe { ffi::ghostty_snapshot_decoder_free(self.inner.as_raw()) };
    }
}

/// An owned, bounded staging source for the pull-based snapshot decoder.
///
/// Network or other nonblocking input should be accumulated with [`Self::feed`]
/// and [`Self::ready`] called only when enough input is available. This is an
/// ownership adapter, not a transport parser: it does not inspect framing,
/// checksums, or advertised row counts before calling the native decoder.
///
/// Native reads remain synchronous and zero bytes mean permanent EOF, not
/// temporary starvation. Callers must supply enough input for each operation,
/// including any lookahead required by [`FeedIncrementalDecoder::next`].
/// Unread bytes survive operations; fully consumed staging releases its storage.
#[derive(Debug)]
pub struct FeedDecoder<'alloc> {
    core: FeedCore<'alloc>,
}

impl FeedDecoder<'static> {
    /// Create a decoder using the default allocator.
    ///
    /// `max_staged_bytes` bounds the unread input held at any time and must
    /// be nonzero.
    pub fn new(max_staged_bytes: usize) -> Result<Self> {
        // SAFETY: NULL selects the process-lifetime default allocator.
        unsafe { Self::new_inner(std::ptr::null(), max_staged_bytes) }
    }
}

impl<'alloc> FeedDecoder<'alloc> {
    /// Create a decoder using a custom allocator.
    pub fn new_with_alloc<'ctx: 'alloc>(
        alloc: &'alloc Allocator<'ctx>,
        max_staged_bytes: usize,
    ) -> Result<Self> {
        // SAFETY: The returned decoder cannot outlive the borrowed allocator.
        unsafe { Self::new_inner(alloc.to_raw(), max_staged_bytes) }
    }

    unsafe fn new_inner(alloc: *const ffi::Allocator, max_staged_bytes: usize) -> Result<Self> {
        Ok(Self {
            core: unsafe { FeedCore::new_inner(alloc, max_staged_bytes)? },
        })
    }

    /// Append a bounded fragment to the owned input.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<&mut Self> {
        self.core.feed(bytes)?;
        Ok(self)
    }

    /// Current number of bytes waiting for the next decoding operation.
    #[must_use]
    pub fn staged_bytes(&self) -> usize {
        self.core.source.bytes.len()
    }

    /// Allocated capacity retained by the staging buffer.
    #[must_use]
    pub fn staged_capacity_bytes(&self) -> usize {
        self.core.source.bytes.capacity()
    }

    /// Set the largest accepted non-ground parser continuation.
    ///
    /// See [`Decoder::set_max_continuation_bytes`](super::Decoder::set_max_continuation_bytes).
    pub fn set_max_continuation_bytes(&mut self, value: usize) -> Result<&mut Self> {
        self.core.set(Opt::MAX_CONTINUATION_BYTES, &value)?;
        Ok(self)
    }

    /// Retain continuation tracking on the terminal returned at READY.
    ///
    /// Like [`Decoder::set_retain_continuation`](super::Decoder::set_retain_continuation),
    /// this uses the configured maximum continuation size as the terminal's
    /// ongoing tracking limit. Tracking is disabled by default.
    pub fn set_retain_continuation(&mut self, value: bool) -> Result<&mut Self> {
        self.core.set(Opt::RETAIN_CONTINUATION, &value)?;
        Ok(self)
    }

    /// Decode the staged prefix through READY, retaining any unread input.
    pub fn ready(mut self) -> Result<FeedIncrementalDecoder<'alloc>> {
        crate::sys::GATE.freeze();

        let mut raw: ffi::Terminal = std::ptr::null_mut();
        let result =
            unsafe { ffi::ghostty_snapshot_decoder_ready(self.core.inner.as_raw(), &raw mut raw) };
        self.core.complete_operation(result)?;
        let terminal = unsafe { Terminal::from_raw(raw)? };
        Ok(FeedIncrementalDecoder {
            core: self.core,
            ready_terminal: terminal.inner.as_raw(),
            terminal,
            finished: false,
        })
    }
}

/// Native progress from a decoded history page or image.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FeedProgress {
    /// Whether this unit restored a history page or image pixels.
    pub kind: ProgressKind,
    /// Screen associated with the decoded page or image payload.
    pub screen: Screen,
    /// Rows retained in the live terminal, or zero when local history limits,
    /// an incompatible resize, or a live reset/scrollback clear discard the
    /// page. This is not the row count advertised in a transport frame.
    pub rows: usize,
    /// Pages remaining in this screen's HISTORY sequence, or zero for images.
    pub remaining: u32,
}

/// A READY terminal plus an owned staged source for history records.
///
/// Unlike [`IncrementalDecoder`](super::IncrementalDecoder), the live terminal
/// is mutably reachable through [`Self::terminal_mut`] so PTY output can be
/// applied between history units.
#[derive(Debug)]
pub struct FeedIncrementalDecoder<'alloc> {
    // Drop order is explicit in FeedCore and into_terminal.
    core: FeedCore<'alloc>,
    terminal: Terminal<'alloc>,
    // The native handle READY returned, which the native decoder retains and
    // dereferences on every `next`. `terminal_mut` lets a caller swap another
    // Terminal into `terminal` (e.g. `mem::replace`) and even drop the
    // original, so `next` refuses to run unless the owned terminal's handle
    // is still this one. Equality proves the handle native dereferences is
    // the live terminal owned here, so native can never reach a freed one.
    // If a freed handle's address were reused by a swapped-in terminal, native
    // would resolve to that live terminal: memory-safe, because the native
    // decoder keeps no pointers into terminal state between calls and
    // revalidates screen generations, width, and limits on every call.
    ready_terminal: ffi::Terminal,
    finished: bool,
}

impl<'alloc> FeedIncrementalDecoder<'alloc> {
    /// Append bounded input for subsequent decoding operations.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<&mut Self> {
        self.feed_parts(bytes, &[])
    }

    /// Append two adjacent input slices with one combined capacity reservation.
    ///
    /// Both slices count against the staging limit. Rejection leaves existing
    /// staged input unchanged, and a short suffix does not double a fresh
    /// payload buffer merely because it is appended separately.
    pub fn feed_parts(&mut self, first: &[u8], second: &[u8]) -> Result<&mut Self> {
        if self.finished {
            return Err(Error::InvalidValue);
        }
        self.core.feed_parts(first, second)?;
        Ok(self)
    }

    /// Current number of bytes waiting for [`Self::next`].
    #[must_use]
    pub fn staged_bytes(&self) -> usize {
        self.core.source.bytes.len()
    }

    /// Allocated capacity retained by the staging buffer.
    #[must_use]
    pub fn staged_capacity_bytes(&self) -> usize {
        self.core.source.bytes.capacity()
    }

    /// Decode one history page or image, or validate FINISH.
    ///
    /// This calls the stock native decoder. A page may require the following
    /// record header as lookahead to determine whether placements follow it.
    /// Supply that lookahead (or the complete placements record) before calling;
    /// an exhausted source is permanent EOF and cannot be repaired by feeding
    /// more bytes. Unread bytes and native lookahead survive successful calls.
    ///
    /// `Ok(None)` means native validated FINISH; repeated calls return
    /// `Ok(None)`. A decoding error poisons the decoder, but the live terminal
    /// remains usable. Transport-specific prevalidation belongs to the caller.
    ///
    /// Returns [`Error::InvalidValue`] without consuming input if the terminal
    /// returned at READY was swapped out through [`Self::terminal_mut`].
    #[expect(
        clippy::should_implement_trait,
        reason = "decoding is fallible and mutates the separately accessible live terminal"
    )]
    pub fn next(&mut self) -> Result<Option<FeedProgress>> {
        if self.core.failed {
            return Err(Error::InvalidValue);
        }
        if self.finished {
            return Ok(None);
        }
        if self.terminal.inner.as_raw() != self.ready_terminal {
            return Err(Error::InvalidValue);
        }
        crate::sys::GATE.freeze();
        let result = unsafe { ffi::ghostty_snapshot_decoder_next(self.core.inner.as_raw()) };
        if result == ffi::Result::NO_VALUE {
            self.core.complete_operation(ffi::Result::SUCCESS)?;
            self.finished = true;
            return Ok(None);
        }
        self.core.complete_operation(result)?;
        self.progress().map(Some)
    }

    fn progress_kind(&self) -> Result<ProgressKind> {
        match self
            .core
            .get::<ffi::SnapshotDecoderProgressKind::Type>(Data::PROGRESS_KIND)?
        {
            ffi::SnapshotDecoderProgressKind::PAGE => Ok(ProgressKind::Page {
                rows: self.core.get(Data::PROGRESS_ROWS)?,
                remaining: self.core.get(Data::PROGRESS_REMAINING)?,
            }),
            ffi::SnapshotDecoderProgressKind::IMAGE => Ok(ProgressKind::Image {
                id: self.core.get(Data::PROGRESS_IMAGE_ID)?,
                frame: self.core.get(Data::PROGRESS_IMAGE_FRAME)?,
                bytes: self.core.get(Data::PROGRESS_IMAGE_BYTES)?,
            }),
            _ => Err(Error::Unsupported),
        }
    }

    fn progress(&self) -> Result<FeedProgress> {
        let kind = self.progress_kind()?;
        let (rows, remaining) = match kind {
            ProgressKind::Page { rows, remaining } => (rows, remaining),
            ProgressKind::Image { .. } => (0, 0),
        };
        Ok(FeedProgress {
            kind,
            screen: self
                .core
                .get::<ffi::TerminalScreen::Type>(Data::PROGRESS_SCREEN)?
                .try_into()
                .map_err(|_| Error::InvalidValue)?,
            rows,
            remaining,
        })
    }

    /// Borrow the renderable terminal while history is arriving.
    #[must_use]
    pub const fn terminal(&self) -> &Terminal<'alloc> {
        &self.terminal
    }

    /// Mutably borrow the terminal for live PTY writes between history units.
    pub fn terminal_mut(&mut self) -> &mut Terminal<'alloc> {
        &mut self.terminal
    }

    /// Stop history decoding and take ownership of the live terminal.
    #[must_use]
    pub fn into_terminal(self) -> Terminal<'alloc> {
        let Self { core, terminal, .. } = self;
        drop(core);
        terminal
    }
}

#[cfg(test)]
mod feed_reader_tests {
    use super::*;

    #[test]
    fn adjacent_parts_reserve_the_complete_unit_once() {
        let payload = [0_u8; 4096];
        let suffix = [1_u8; 16];
        let size = payload.len() + suffix.len();
        let mut reader = FeedReader::new(size).unwrap();
        reader.feed_parts(&payload, &suffix).unwrap();
        assert_eq!(reader.bytes.len(), size);
        assert!(
            reader.bytes.capacity() <= size,
            "a short suffix must not double staging"
        );
        assert_eq!(&reader.bytes[..payload.len()], payload.as_slice());
        assert_eq!(&reader.bytes[payload.len()..], suffix.as_slice());
    }

    #[test]
    fn combined_limit_rejection_does_not_append_either_part() {
        let mut reader = FeedReader::new(5).unwrap();
        reader.feed(b"x").unwrap();
        let capacity = reader.bytes.capacity();
        assert!(matches!(
            reader.feed_parts(b"12", b"345"),
            Err(Error::LimitExceeded)
        ));
        assert_eq!(reader.bytes, b"x");
        assert_eq!(reader.bytes.capacity(), capacity);
    }
}

#[cfg(all(test, miri))]
mod miri_soundness {
    use super::*;

    #[test]
    fn retained_reader_context_survives_moves_and_short_reborrows() {
        let context = CallbackContext::new(FeedReader::new(32).unwrap());
        // SAFETY: Context owns the raw base, and all callbacks below are
        // synchronous and finish before the context is dropped.
        let reader = unsafe { crate::io::to_reader_raw(context.as_ptr()) };
        let mut owner = Some(context);
        for _ in 0..3 {
            let mut moved = owner.take().unwrap();
            moved.feed(b"data").unwrap();
            let mut buffer = MaybeUninit::<[u8; 8]>::uninit();
            let mut read = 0;
            // SAFETY: Reader receives writable, possibly uninitialized bytes
            // and a valid out pointer, matching native's callback contract.
            assert!(unsafe {
                reader.read.unwrap()(
                    reader.userdata,
                    buffer.as_mut_ptr().cast(),
                    8,
                    &raw mut read,
                )
            });
            assert_eq!(read, 4);
            // SAFETY: The adapter initializes the complete destination slice.
            assert_eq!(unsafe { buffer.assume_init() }, *b"data\0\0\0\0");
            moved.finish_operation();
            assert!(moved.bytes.is_empty());
            owner = Some(moved);
        }
    }
}

#[cfg(all(test, not(miri)))]
mod feed_tests {
    use super::*;
    use crate::snapshot::Decoder;

    fn snapshot() -> Vec<u8> {
        let mut source = Terminal::new(200, 3).unwrap();
        source.set_scrollback_max_lines(Some(1000)).unwrap();
        source.set_scrollback_max_bytes(Some(usize::MAX)).unwrap();
        source.vt_write(&b"history\r\n".repeat(500));
        let mut bytes = Vec::new();
        source.encode_snapshot(&mut bytes).unwrap();
        bytes
    }

    #[test]
    fn full_input_survives_ready_and_native_page_lookahead() {
        let bytes = snapshot();
        let mut stock = Decoder::new_buf(&bytes).unwrap().ready().unwrap();
        let mut feed = FeedDecoder::new(bytes.len()).unwrap();
        for fragment in bytes.chunks(17) {
            feed.feed(fragment).unwrap();
        }
        let mut feed = feed.ready().unwrap();
        assert!(feed.staged_bytes() > 0, "READY retains unread history");
        let mut pages = 0;
        while let Some(expected) = stock.next().unwrap() {
            let actual = feed.next().unwrap().unwrap();
            assert_eq!(actual.kind, expected.kind().unwrap());
            assert_eq!(actual.screen, expected.screen().unwrap());
            pages += 1;
        }
        assert!(pages > 1, "exercise successive native lookahead headers");
        assert!(feed.next().unwrap().is_none());
        assert!(feed.next().unwrap().is_none());
        assert_eq!(feed.staged_bytes(), 0);
        assert_eq!(feed.staged_capacity_bytes(), 0);
        assert_eq!(
            feed.terminal().scrollback_rows().unwrap(),
            stock.terminal().scrollback_rows().unwrap()
        );
    }

    /// Test-only fixture adapter. Production `FeedDecoder` never parses records.
    /// Add empty primary-screen placements after each bare PAGE so stock next
    /// has a complete suffix without borrowing a later record as lookahead.
    #[cfg(feature = "kitty-graphics")]
    fn page_units(bytes: &[u8], prefix: usize) -> Vec<Vec<u8>> {
        const EMPTY_PLACEMENTS: [u8; 16] = [10, 0, 6, 0, 0, 0, 112, 62, 204, 119, 0, 0, 0, 0, 0, 0];
        let mut units = Vec::new();
        let mut unit = Vec::new();
        let mut offset = prefix;
        while offset < bytes.len() {
            let header = &bytes[offset..offset + 10];
            let tag = u16::from_le_bytes(header[..2].try_into().unwrap());
            let len = u32::from_le_bytes(header[2..6].try_into().unwrap()) as usize;
            let end = offset + 10 + len;
            unit.extend_from_slice(&bytes[offset..end]);
            offset = end;
            if tag == 3 {
                unit.extend_from_slice(&EMPTY_PLACEMENTS);
            }
            if tag != 4 {
                units.push(std::mem::take(&mut unit));
            }
        }
        assert_eq!(unit, [] as [u8; 0]);
        units
    }

    #[test]
    #[cfg(feature = "kitty-graphics")]
    fn owned_feed_accepts_complete_page_suffixes_without_reading_ahead() {
        let bytes = snapshot();
        let mut stock = Decoder::new_buf(&bytes).unwrap().ready().unwrap();
        let prefix = stock.decoder().source_offset().unwrap();
        let mut feed = FeedDecoder::new(bytes.len() + 16).unwrap();
        feed.feed(&bytes[..prefix]).unwrap();
        let mut feed = feed.ready().unwrap();
        assert_eq!(feed.staged_capacity_bytes(), 0);
        feed.terminal_mut().vt_write(b"\rLIVE");
        for unit in page_units(&bytes, prefix) {
            for fragment in unit.chunks(11) {
                feed.feed(fragment).unwrap();
            }
            let expected = stock.next().unwrap().map(|p| p.kind().unwrap());
            assert_eq!(feed.next().unwrap().map(|p| p.kind), expected);
            assert_eq!(feed.staged_bytes(), 0);
            assert_eq!(feed.staged_capacity_bytes(), 0);
        }
        let terminal = feed.into_terminal();
        assert!(terminal.scrollback_rows().unwrap() > 0);
    }

    #[test]
    fn bytes_after_finish_are_left_unread() {
        let mut bytes = snapshot();
        bytes.extend_from_slice(b"trailing");
        let mut feed = FeedDecoder::new(bytes.len()).unwrap();
        feed.feed(&bytes).unwrap();
        let mut feed = feed.ready().unwrap();
        while feed.next().unwrap().is_some() {}
        assert_eq!(feed.staged_bytes(), 8);
        assert_eq!(feed.core.source.bytes, b"trailing");
        assert!(matches!(feed.feed(b"more"), Err(Error::InvalidValue)));
    }

    #[test]
    #[cfg(feature = "kitty-graphics")]
    fn full_input_reports_native_image_progress() {
        let mut source = Terminal::new(8, 3).unwrap();
        source.vt_write(b"\x1b_Ga=t,f=32,s=1,v=1,i=7;/wAA/w==\x1b\\");
        let mut bytes = Vec::new();
        source.encode_snapshot(&mut bytes).unwrap();
        let mut feed = FeedDecoder::new(bytes.len()).unwrap();
        feed.feed(&bytes).unwrap();
        let mut feed = feed.ready().unwrap();
        let progress = feed.next().unwrap().unwrap();
        assert_eq!(
            progress.kind,
            ProgressKind::Image {
                id: 7,
                frame: 1,
                bytes: 4
            }
        );
        assert_eq!(progress.screen, Screen::Primary);
        assert_eq!((progress.rows, progress.remaining), (0, 0));
        assert!(feed.next().unwrap().is_none());
    }

    #[test]
    fn live_clear_or_incompatible_resize_discards_native_history() {
        let bytes = snapshot();
        for clear in [false, true] {
            let mut feed = FeedDecoder::new(bytes.len()).unwrap();
            feed.feed(&bytes).unwrap();
            let mut feed = feed.ready().unwrap();
            if clear {
                feed.terminal_mut().vt_write(b"\x1b[3J");
            } else {
                feed.terminal_mut().resize(201, 3, 0, 0).unwrap();
            }
            let mut pages = 0;
            while let Some(progress) = feed.next().unwrap() {
                assert_eq!(progress.rows, 0);
                assert!(matches!(progress.kind, ProgressKind::Page { rows: 0, .. }));
                pages += 1;
            }
            assert!(pages > 1);
        }
    }

    #[test]
    fn bound_counts_unread_input_and_rejection_does_not_poison() {
        assert!(matches!(FeedDecoder::new(0), Err(Error::InvalidValue)));
        let mut feed = FeedDecoder::new(4).unwrap();
        feed.feed(b"1234").unwrap();
        assert!(matches!(feed.feed(b"5"), Err(Error::LimitExceeded)));
        assert_eq!(feed.staged_bytes(), 4);

        let mut reader = FeedReader::new(4).unwrap();
        reader.feed(b"1234").unwrap();
        reader.read_exact(&mut [0; 2]).unwrap();
        reader.finish_operation();
        reader.feed(b"56").unwrap();
        assert_eq!(reader.bytes, b"3456");
    }

    #[test]
    fn swapped_terminal_is_rejected_without_consuming_input() {
        let bytes = snapshot();
        let mut feed = FeedDecoder::new(bytes.len()).unwrap();
        feed.feed(&bytes).unwrap();
        let mut feed = feed.ready().unwrap();
        let before = feed.staged_bytes();
        let original = std::mem::replace(feed.terminal_mut(), Terminal::new(200, 3).unwrap());
        assert!(matches!(feed.next(), Err(Error::InvalidValue)));
        assert_eq!(feed.staged_bytes(), before);
        *feed.terminal_mut() = original;
        assert!(feed.next().unwrap().is_some());
    }

    #[test]
    fn decoding_error_releases_input_and_poisons_the_feed() {
        let bytes = snapshot();
        let ready = Decoder::new_buf(&bytes).unwrap().ready().unwrap();
        let prefix = ready.decoder().source_offset().unwrap();
        let mut feed = FeedDecoder::new(bytes.len()).unwrap();
        feed.feed(&bytes[..prefix]).unwrap();
        let mut feed = feed.ready().unwrap();
        feed.feed(&[0xff]).unwrap();
        assert!(feed.next().is_err());
        assert_eq!(feed.staged_capacity_bytes(), 0);
        assert!(matches!(feed.feed(b"more"), Err(Error::InvalidValue)));
        assert!(matches!(feed.next(), Err(Error::InvalidValue)));
    }

    #[test]
    fn retained_continuation_is_live_at_ready() {
        for pending in [b"".as_slice(), b"\x1b[31"] {
            let mut source = Terminal::new(8, 2).unwrap();
            source.set_continuation_max_bytes(1024).unwrap();
            source.vt_write(pending);
            let mut bytes = Vec::new();
            source.encode_snapshot(&mut bytes).unwrap();
            let mut feed = FeedDecoder::new(bytes.len()).unwrap();
            feed.set_max_continuation_bytes(1024).unwrap();
            feed.set_retain_continuation(true).unwrap();
            feed.feed(&bytes).unwrap();
            let mut feed = feed.ready().unwrap();
            assert_eq!(feed.terminal().continuation_max_bytes().unwrap(), 1024);
            let mut continuation = [0; 16];
            let len = feed.terminal().continuation_buf(&mut continuation).unwrap();
            assert_eq!(len.unwrap_or(0), pending.len());
            assert_eq!(&continuation[..pending.len()], pending);
            feed.terminal_mut().vt_write(b"m");
            assert!(feed.next().unwrap().is_none());
        }
    }
}
