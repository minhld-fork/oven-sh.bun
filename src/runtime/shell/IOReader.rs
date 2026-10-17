//! Similar to `IOWriter` but for reading.
//!
//! *NOTE* This type is reference counted via `Arc`; see the `Drop` impl note.

use core::cell::UnsafeCell;
#[cfg(not(windows))]
use core::ffi::c_void;

use bun_sys::{self as sys, Fd};

use crate::shell::interpreter::{EventLoopHandle, Interpreter, NodeId};
use crate::shell::yield_::Yield;

// ──────────────────────────────────────────────────────────────────────────
// ChildPtr
// ──────────────────────────────────────────────────────────────────────────

/// In the NodeId-arena port, listeners are identified by `(NodeId, ReaderTag)`
/// — the node id of the owning Cmd plus a tag saying which builtin impl to
/// dispatch the `on_read_chunk`/`on_reader_done` callback to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct ChildPtr {
    pub node: NodeId,
    pub(crate) tag: ReaderTag,
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ReaderTag {
    Cat,
}

// PERF: an inline small-vec may be worth it — profile if hot.
type Readers = Vec<ChildPtr>;

// ──────────────────────────────────────────────────────────────────────────
// IOReader
// ──────────────────────────────────────────────────────────────────────────

pub(crate) type ReaderImpl = bun_io::BufferedReader;

struct State {
    fd: Fd,
    /// Bytes of a read that `pause()` could not recall: a `uv_fs_read` that
    /// was already running when the last listener left. The next listener gets
    /// them first; see `deliver_parked`.
    #[cfg(windows)]
    buf: Vec<u8>,
    /// Listeners of the read in progress; see `take_readers`.
    readers: Readers,
    evtloop: EventLoopHandle,
    #[cfg(windows)]
    is_reading: bool,
    /// Set once the reader reported EOF. The Windows reader closes its libuv
    /// source (and with it the fd) at EOF, so a listener that arrives later has
    /// nothing left to read; see `start`.
    #[cfg(windows)]
    reached_eof: bool,
    /// A read loop of `reader` is delivering a chunk on this stack; see `start`.
    #[cfg(not(windows))]
    delivering: bool,
    /// `ReaderImpl::start()` is on the stack; see `on_reader_error`.
    #[cfg(not(windows))]
    starting: bool,
    #[cfg(not(windows))]
    start_error: Option<sys::Error>,
    /// Weak self-ref so `keepalive()` can bump the strong count from `&self`
    /// without unsafe Arc-pointer reconstruction. Set via `Arc::new_cyclic` in
    /// `init()` (the sole constructor).
    self_weak: std::sync::Weak<IOReader>,
    read_guards: Vec<std::sync::Arc<IOReader>>,
    /// Backref so async read callbacks can drive `Yield::run`. See
    /// `IOWriter::interp`.
    interp: Option<bun_ptr::ParentRef<Interpreter>>,
}

pub(crate) struct IOReader {
    /// Split out of `State` so `state()`'s `&mut State` never overlaps the
    /// `&mut ReaderImpl` the read-loop caller holds while invoking vtable
    /// callbacks (see `BufferedReaderParent` aliasing contract). Both cells
    /// root at SharedReadWrite; callbacks touch only `state` fields.
    reader: UnsafeCell<ReaderImpl>,
    state: UnsafeCell<State>,
}

// SAFETY: shell is single-threaded; `Arc` is used purely for refcounting.
unsafe impl Send for IOReader {}
// SAFETY: shell is single-threaded; `Arc` is used purely for refcounting.
unsafe impl Sync for IOReader {}

impl IOReader {
    #[inline]
    #[allow(clippy::mut_from_ref)] // interior mutability via UnsafeCell; single-threaded
    fn state(&self) -> &mut State {
        // SAFETY: shell is single-threaded; no overlapping borrow of `state`
        // escapes a callback (see struct doc comment).
        unsafe { &mut *self.state.get() }
    }

    #[inline]
    #[allow(clippy::mut_from_ref)] // interior mutability via UnsafeCell; single-threaded
    fn reader(&self) -> &mut ReaderImpl {
        // SAFETY: single-threaded. Split into its own cell so a `&mut ReaderImpl`
        // held by the bun_io read loop never overlaps a `&mut State` derived in a
        // vtable callback (see struct doc comment).
        //
        // POSIX: the read loop dispatches every callback through a raw pointer
        // and a copied vtable and holds no borrow across it, so a callback may
        // pause the reader and a command started from a notification may
        // `start()` it. The one dispatch that runs under a `&mut ReaderImpl`
        // is a registration failure reported from inside `ReaderImpl::start()`;
        // `on_reader_error` defers that one (`State::starting`).
        // Windows: `on_read_chunk` launders its receiver around the dispatch so
        // that the parent can pause from there (as `FileReader::set_flowing`
        // does). The done and error callback bodies do not reach this.
        unsafe { &mut *self.reader.get() }
    }

    /// Bump our own Arc strong count. Held across re-entrant `run_yield` calls
    /// whose child callback may drop the last external ref and free us
    /// mid-method.
    #[inline]
    fn keepalive(&self) -> std::sync::Arc<IOReader> {
        self.state()
            .self_weak
            .upgrade()
            .expect("IOReader::keepalive after last Arc dropped")
    }

    fn push_read_guard(&self) {
        let guard = self.keepalive();
        self.state().read_guards.push(guard);
    }

    fn pop_read_guard(&self) -> Option<std::sync::Arc<IOReader>> {
        self.state().read_guards.pop()
    }

    pub(crate) fn init(fd: Fd, evtloop: EventLoopHandle) -> std::sync::Arc<IOReader> {
        let mut reader = ReaderImpl::init::<IOReader>();
        #[cfg(not(windows))]
        {
            reader
                .flags
                .remove(bun_io::pipe_reader::PosixFlags::CLOSE_HANDLE);
        }
        #[cfg(windows)]
        {
            reader.set_source(bun_io::Source::File(bun_io::Source::open_file(fd)));
        }
        let this = std::sync::Arc::new_cyclic(|w| IOReader {
            reader: UnsafeCell::new(reader),
            state: UnsafeCell::new(State {
                fd,
                #[cfg(windows)]
                buf: Vec::new(),
                readers: Readers::new(),
                evtloop,
                #[cfg(windows)]
                is_reading: false,
                #[cfg(windows)]
                reached_eof: false,
                #[cfg(not(windows))]
                delivering: false,
                #[cfg(not(windows))]
                starting: false,
                #[cfg(not(windows))]
                start_error: None,
                self_weak: std::sync::Weak::clone(w),
                read_guards: Vec::new(),
                interp: None,
            }),
        });
        // NOTE: set the parent backref after Arc allocation so the
        // address is stable.
        let parent: *const IOReader = std::sync::Arc::as_ptr(&this);
        // SAFETY: `Arc::as_ptr` yields `*const IOReader`, but every field of
        // `IOReader` is `UnsafeCell`, so all mutation flows through interior
        // mutability (SharedReadWrite). The `*mut` cast exists solely to satisfy
        // `set_parent`'s `*mut` signature for the vtable backref; the
        // `BufferedReaderParent` callbacks only ever reborrow it as `&Self` to
        // call `&self` methods — no `&mut IOReader` is materialized from it.
        unsafe { (*this.reader.get()).set_parent(parent.cast_mut().cast()) };
        crate::shell_log!("IOReader(0x{:x}, fd={}) create", parent as usize, fd);
        this
    }

    /// # Safety
    /// `interp` must be null or point to the live owning `Interpreter` (it
    /// owns the IO struct that holds this `Arc`) for the lifetime of this
    /// reader; single-threaded.
    #[inline]
    pub(crate) fn set_interp(&self, interp: *mut Interpreter) {
        // SAFETY: precondition above.
        self.state().interp = unsafe { bun_ptr::ParentRef::from_nullable(interp) };
    }

    #[inline]
    pub(crate) fn fd(&self) -> Fd {
        self.state().fd
    }

    pub(crate) fn memory_cost(&self) -> usize {
        let s = self.state();
        #[cfg(windows)]
        let parked = s.buf.capacity();
        #[cfg(not(windows))]
        let parked = 0;
        core::mem::size_of::<IOReader>()
            + parked
            + s.readers.capacity() * core::mem::size_of::<ChildPtr>()
    }

    /// `bun_io::EventLoopHandle` is an opaque `*mut c_void` that the io-layer
    /// `FilePollVTable` round-trips back to the runtime. We pass the address of
    /// the stored `bun_event_loop::EventLoopHandle` so the (runtime-registered)
    /// vtable can recover it.
    #[inline]
    fn io_evtloop(&self) -> bun_io::EventLoopHandle {
        // SAFETY: `bun_io::EventLoopHandle` stores `*mut c_void` purely for
        // type-erasure; vtable consumers treat the pointee as read-only
        self.state().evtloop.as_event_loop_ctx()
    }

    /// Only does things on windows.
    #[inline]
    fn set_reading(&self, reading: bool) {
        #[cfg(windows)]
        {
            self.state().is_reading = reading;
        }
        let _ = reading;
    }

    /// Starts the read for a listener that `add_reader` just registered, or
    /// joins the read that is already in progress. Idempotent; resumes after
    /// `pause()`.
    pub(crate) fn start(&self) -> Yield {
        #[cfg(not(windows))]
        {
            let r = self.reader();
            r.unpause();
            if self.state().delivering {
                // The read loop that is delivering a chunk serves this listener
                // too: it re-arms from the `bool` the chunk callback returns, or
                // reads on to EOF after a hang-up. Arming here as well would
                // leave a wakeup that nobody waits for.
                return Yield::suspended();
            }
            // A `cat` that starts after a failed read reads the fd again.
            r.flags.remove(bun_io::pipe_reader::PosixFlags::READ_FAILED);
            // Armed for another listener: that wakeup serves this one too.
            if r.has_pending_read() {
                return Yield::suspended();
            }
            let fd = self.state().fd;
            self.state().starting = true;
            let started = r.start(fd, true);
            let s = self.state();
            s.starting = false;
            match s.start_error.take().or(started.err()) {
                Some(err) => self.complete_listeners(Some(&err)),
                None => Yield::suspended(),
            }
        }
        #[cfg(windows)]
        {
            let s = self.state();
            if s.reached_eof {
                self.deliver_parked();
                return self.complete_listeners(None);
            }
            if s.is_reading {
                // The read issued for the previous listener is still in
                // flight (`pause()` could not cancel it); clearing the pause
                // lets its completion re-arm for the new listener.
                self.reader().unpause();
                return Yield::suspended();
            }
            s.is_reading = true;
            if let Err(e) = self.reader().start_with_current_pipe() {
                self.set_reading(false);
                return self.complete_listeners(Some(&e));
            }
            Yield::suspended()
        }
    }

    /// Only adds if not already present.
    pub(crate) fn add_reader(&self, reader: ChildPtr) {
        let s = self.state();
        if !s.readers.contains(&reader) {
            s.readers.push(reader);
        }
    }

    /// Unregister a listener; no-op if it was never added.
    pub(crate) fn remove_reader(&self, reader: ChildPtr) {
        let s = self.state();
        let Some(idx) = s.readers.iter().position(|r| *r == reader) else {
            return;
        };
        s.readers.swap_remove(idx);
        if s.readers.is_empty() {
            self.pause();
        }
    }

    /// Nobody is listening any more, so stop consuming the fd: what has not
    /// been read yet stays in it for whatever reads it next (a later `cat` on
    /// this reader, or a subprocess inheriting the fd), as it would after a
    /// real `cat` exited. Called wherever `readers` becomes empty; `start()`
    /// is the only resume.
    fn pause(&self) {
        // The done callback runs under the Windows reader's `&mut self`, and a
        // reader that reached EOF has nothing left to stop.
        #[cfg(windows)]
        if self.state().reached_eof {
            return;
        }
        self.reader().pause();
    }

    /// The `BufferedReader.onReadChunk` hook.
    fn on_read_chunk_cb(&self, chunk: &[u8], has_more: bun_io::ReadState) -> bool {
        // `dispatch_read_chunk` → `Cat::on_io_reader_chunk` may drop the last
        // external Arc; hold one across the whole body so the trailing
        // `state()` accesses (and `run_yield`'s re-read of `interp`) see live
        // memory.
        let _keepalive = self.keepalive();
        self.set_reading(false);
        #[cfg(windows)]
        self.deliver_parked();
        #[cfg(not(windows))]
        {
            self.state().delivering = true;
        }
        self.deliver(chunk);
        #[cfg(not(windows))]
        {
            self.state().delivering = false;
        }

        // No re-arm here: the posix read loop re-arms from the `bool` we
        // return (and stops for a reader that `remove_reader` paused, also
        // after a hang-up), and on Windows `on_file_read` re-arms unless the
        // reader is paused (`WindowsBufferedReader::on_read` also clears the
        // chunk buffer).
        let should_continue =
            has_more != bun_io::ReadState::Eof && !self.state().readers.is_empty();
        if should_continue {
            self.set_reading(true);
        }
        should_continue
    }

    /// Hands `chunk` to every listener.
    fn deliver(&self, chunk: &[u8]) {
        // `pause()` does not stop a `uv_fs_read` that is already running, and
        // bytes the kernel handed over cannot be put back: they wait for the
        // next listener.
        #[cfg(windows)]
        if self.state().readers.is_empty() {
            self.state().buf.extend_from_slice(chunk);
            self.pause();
            return;
        }
        #[cfg(not(windows))]
        debug_assert!(
            !self.state().readers.is_empty(),
            "a reader without listeners is paused and reads nothing"
        );
        // NOTE: reshaped for borrowck — `dispatch_read_chunk`/`run_yield`
        // both re-derive `state()` (and the interpreter callback may re-enter
        // `add_reader`/`remove_reader`), so we must NOT hold a long-lived
        // `&mut State` across the dispatch. Re-derive `state()` per access
        // instead.
        let mut i = 0usize;
        while i < self.state().readers.len() {
            let r = self.state().readers[i];
            let interp = self.state().interp;
            let mut remove = false;
            self.run_yield(dispatch_read_chunk(r, chunk, &mut remove, interp));
            if remove {
                self.remove_reader(r);
            } else {
                i += 1;
            }
        }
    }

    /// Delivers what `deliver` set aside, once there is a listener again:
    /// ahead of the next chunk or of the EOF. Not ahead of a read error: a
    /// `cat` discards its pending output on a read error anyway.
    #[cfg(windows)]
    fn deliver_parked(&self) {
        let s = self.state();
        if s.buf.is_empty() || s.readers.is_empty() {
            return;
        }
        let parked = core::mem::take(&mut s.buf);
        self.deliver(&parked);
    }

    fn on_reader_error(&self, err: &sys::Error) {
        // A registration failure reported from inside `ReaderImpl::start()`,
        // under its `&mut self` and inside the trampoline of the `cat` that is
        // starting: `start()` completes the listeners once that call returned.
        #[cfg(not(windows))]
        if self.state().starting {
            self.state().start_error = Some(err.clone());
            return;
        }
        // `dispatch_reader_done` may drop the last external Arc; keep `self`
        // alive across the loop.
        let _keepalive = self.keepalive();
        self.set_reading(false);
        let interp = self.state().interp;
        for r in self.take_readers() {
            // Re-derive a fresh SystemError per callee (see
            // IOWriter.on_error note).
            let ee = err.to_shell_system_error();
            self.run_yield(dispatch_reader_done(r, Some(ee), interp));
        }
    }

    fn on_reader_done_cb(&self) {
        // `dispatch_reader_done` → `Cat::on_io_reader_done` drops Cat's
        // `Arc<IOReader>`; if that was the last external ref, `self` is freed
        // mid-loop and `run_yield`'s `state().interp` reads 0xdfdf poison.
        // Hold a strong ref across the body.
        let _keepalive = self.keepalive();
        self.set_reading(false);
        #[cfg(windows)]
        {
            // Before anything is delivered: the next `cat` can start from
            // inside a delivery.
            self.state().reached_eof = true;
            self.deliver_parked();
        }
        let interp = self.state().interp;
        for r in self.take_readers() {
            self.run_yield(dispatch_reader_done(r, None, interp));
        }
    }

    /// Completes every listener from inside `start()`, with `err` or with EOF.
    /// The last completion is returned for the caller's trampoline instead of
    /// being run here, so `cat`s that complete one after the other from
    /// `start()` do not nest one `Yield::run` each.
    fn complete_listeners(&self, err: Option<&sys::Error>) -> Yield {
        let _keepalive = self.keepalive();
        let interp = self.state().interp;
        let mut readers = self.take_readers();
        let last = readers.pop();
        let complete = |r: ChildPtr| {
            let ee = err.map(sys::Error::to_shell_system_error);
            dispatch_reader_done(r, ee, interp)
        };
        for r in readers {
            self.run_yield(complete(r));
        }
        last.map_or(Yield::suspended(), complete)
    }

    /// The listeners of the read that just finished. Taken out before they are
    /// notified: a notification can start the next `cat`, which registers for
    /// a read of its own, and a notified entry left behind would be notified
    /// again later, by then under a recycled `NodeId`.
    fn take_readers(&self) -> Readers {
        let readers = core::mem::take(&mut self.state().readers);
        // Not on Windows: these callbacks run under the reader's `&mut self`,
        // and after EOF or an error it reads nothing until `start()`.
        #[cfg(not(windows))]
        self.pause();
        readers
    }

    fn run_yield(&self, y: Yield) {
        let Some(interp) = self.state().interp else {
            debug_assert!(
                matches!(y, Yield::Done | Yield::Suspended),
                "IOReader async callback fired without interp backref"
            );
            return;
        };
        // `ParentRef: Deref<Target=Interpreter>` — the interpreter owns the IO
        // struct holding this Arc and outlives every IOReader. Single-threaded.
        y.run(&interp);
    }
}

// ──────────────────────────────────────────────────────────────────────────
// BufferedReaderParent — wires the bun_io BufferedReader vtable
// ──────────────────────────────────────────────────────────────────────────

// Derefs `this` only to call `&self` inherent methods (autoref → `&*this`);
// no `&mut IOReader` is materialized, satisfying the init() *const→*mut
// invariant. Aliasing with the caller's live `&mut ReaderImpl` is handled by
// the state/reader UnsafeCell split — callbacks touch only `state`, never
// `reader()`.
bun_io::impl_buffered_reader_parent! {
    ShellIoReader for IOReader;
    has_on_read_chunk = true;
    on_read_chunk   = |this, chunk, has_more| (*this).on_read_chunk_cb(&chunk, has_more);
    on_reader_done  = |this| (*this).on_reader_done_cb();
    on_reader_error = |this, err| (*this).on_reader_error(&err);
    loop_           = |this| (*this).io_evtloop().native_loop();
    event_loop      = |this| (*this).io_evtloop();
    ref_            = |this| (*this).push_read_guard();
    deref           = |this| drop((*this).pop_read_guard());
}

// ──────────────────────────────────────────────────────────────────────────
// Drop
// ──────────────────────────────────────────────────────────────────────────

impl Drop for IOReader {
    fn drop(&mut self) {
        // The bun_io read loop brackets every event-loop entry with the
        // parent `ref_`/`deref` hooks (`read_guards`), so the last ref never
        // drops while BufferedReader is still iterating.
        let s = self.state.get_mut();
        let r = self.reader.get_mut();
        if s.fd != Fd::INVALID {
            #[cfg(windows)]
            {
                // windows reader closes the file descriptor
                if r.source.is_some() && !r.source.as_ref().is_some_and(|src| src.is_closed()) {
                    r.close_impl::<false>();
                }
            }
            #[cfg(not(windows))]
            {
                // We cleared CLOSE_HANDLE in init(), so reader Drop will not
                // return the FilePoll to its pool. Do it explicitly (without
                // closing the fd — we own that and close it ourselves below).
                if matches!(r.handle, bun_io::pipes::PollOrFd::Poll(_)) {
                    r.handle.close_impl(None, None::<fn(*mut c_void)>, false);
                }
                let _ = sys::close(s.fd);
            }
        }
        r.disable_keeping_process_alive(());
        // `reader` Drop handles its own deinit.
    }
}

// ──────────────────────────────────────────────────────────────────────────
// Hoisted dispatch (NodeId-arena port of `IOReaderChildPtr.onReadChunk` /
// `.onReaderDone`)
// ──────────────────────────────────────────────────────────────────────────

fn dispatch_read_chunk(
    child: ChildPtr,
    chunk: &[u8],
    remove: &mut bool,
    interp: Option<bun_ptr::ParentRef<Interpreter>>,
) -> Yield {
    let Some(interp) = interp else {
        return Yield::suspended();
    };
    let interp = interp.get();
    match child.tag {
        ReaderTag::Cat => {
            crate::shell::builtins::cat::Cat::on_io_reader_chunk(interp, child.node, chunk, remove)
        }
    }
}

fn dispatch_reader_done(
    child: ChildPtr,
    err: Option<sys::SystemError>,
    interp: Option<bun_ptr::ParentRef<Interpreter>>,
) -> Yield {
    let Some(interp) = interp else {
        return Yield::suspended();
    };
    let interp = interp.get();
    match child.tag {
        ReaderTag::Cat => {
            crate::shell::builtins::cat::Cat::on_io_reader_done(interp, child.node, err)
        }
    }
}
