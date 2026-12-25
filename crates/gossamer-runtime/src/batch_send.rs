//! Reads from and sends to many sockets at once, none of them waiting.
//!
//! A worker that finds several connections ready reads them all, answers
//! them, and gives the kernel all their responses together. On Linux each of
//! the two goes through `io_uring`, in one system call for the whole batch:
//! every transfer carries `MSG_DONTWAIT`, so each completes inside the call
//! that submits it, and a socket with nothing to read or no room to write
//! answers `EAGAIN` there. Nothing stays pending in the ring between calls,
//! so the kernel holds none of the buffers once a batch returns. Which
//! sockets are ready is still read from the worker's poller.
//!
//! Where there is no `io_uring`, the kernel refuses it (a seccomp profile,
//! `kernel.io_uring_disabled`), a transfer that cannot complete would stay
//! pending (kernels before 5.7), or `GOSSAMER_IO_URING=0` is set, each
//! transfer is a call of its own.

use crate::c_abi::http_server::RawPeerSocket;

/// One socket's share of a batch: `len` bytes from `start` of the batch's
/// bytes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct QueuedSend {
    pub(crate) socket: RawPeerSocket,
    pub(crate) start: usize,
    pub(crate) len: usize,
    /// How many of the bytes the socket took.
    pub(crate) sent: usize,
}

impl QueuedSend {
    pub(crate) fn new(socket: RawPeerSocket, start: usize, len: usize) -> Self {
        Self {
            socket,
            start,
            len,
            sent: 0,
        }
    }
}

/// What one socket's share of a batch of reads came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Arrived {
    /// This many bytes, at the start of the socket's part of the buffer.
    Bytes(usize),
    /// Nothing has arrived yet.
    Nothing,
    /// The peer closed the stream, or the socket failed.
    Ended,
}

/// One socket's share of a batch of reads: up to `len` bytes into the
/// batch's buffer from `start`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct QueuedRead {
    pub(crate) socket: RawPeerSocket,
    pub(crate) start: usize,
    pub(crate) len: usize,
    /// What arrived, once the read has run.
    pub(crate) arrived: Option<Arrived>,
}

impl QueuedRead {
    pub(crate) fn new(socket: RawPeerSocket, start: usize, len: usize) -> Self {
        Self {
            socket,
            start,
            len,
            arrived: None,
        }
    }
}

/// Reads each of `reads` once into its part of `into` without waiting, and
/// records in it what arrived.
///
/// # Safety
///
/// Every socket in `reads` is an open, non-blocking stream socket until this
/// returns.
#[allow(
    unsafe_code,
    reason = "the sockets are named by descriptor, which only the caller can vouch for"
)]
pub(crate) unsafe fn read_batch(into: &mut [u8], reads: &mut [QueuedRead]) {
    #[cfg(target_os = "linux")]
    if reads.len() > 1 {
        // SAFETY: this function's contract is the one the callee states.
        unsafe { ring::read(into, reads) };
    }
    for read in reads.iter_mut().filter(|read| read.arrived.is_none()) {
        let part = &mut into[read.start..read.start + read.len];
        // SAFETY: this function's contract is the one the callee states.
        read.arrived = Some(unsafe { read_now(read.socket, part) });
    }
}

/// Reads what has arrived on `socket` into `into` without waiting.
///
/// # Safety
///
/// `socket` is an open, non-blocking stream socket until this returns.
#[cfg(any(unix, windows))]
#[allow(
    unsafe_code,
    reason = "a view of a socket named by descriptor needs the caller's word that it is open"
)]
unsafe fn read_now(socket: RawPeerSocket, into: &mut [u8]) -> Arrived {
    use std::io::Read;
    // SAFETY: this function's contract is the one the callee states.
    let stream = unsafe { crate::c_abi::http_responses::borrow_stream(socket) };
    loop {
        match (&*stream).read(into) {
            Ok(0) => return Arrived::Ended,
            Ok(n) => return Arrived::Bytes(n),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Arrived::Nothing,
            Err(_) => return Arrived::Ended,
        }
    }
}

/// Reads nothing: this platform names no socket a batch could read from.
///
/// # Safety
///
/// None; the signature is the one the other platforms have.
#[cfg(not(any(unix, windows)))]
#[allow(unsafe_code, reason = "shares its signature with the other platforms")]
unsafe fn read_now(_socket: RawPeerSocket, _into: &mut [u8]) -> Arrived {
    Arrived::Ended
}

/// Sends each of `sends` from `bytes` without waiting, and records in it how
/// much its socket took. What a socket did not take, for want of room or
/// because it failed, is left to the caller's own write.
///
/// # Safety
///
/// Every socket in `sends` is an open, non-blocking stream socket until this
/// returns.
#[allow(
    unsafe_code,
    reason = "the sockets are named by descriptor, which only the caller can vouch for"
)]
pub(crate) unsafe fn send_batch(bytes: &[u8], sends: &mut [QueuedSend]) {
    #[cfg(target_os = "linux")]
    // SAFETY: this function's contract is the one the callee states.
    if sends.len() > 1 && unsafe { ring::send(bytes, sends) } {
        return;
    }
    for send in sends {
        let rest = &bytes[send.start + send.sent..send.start + send.len];
        // SAFETY: this function's contract is the one the callee states.
        send.sent += unsafe { send_now(send.socket, rest) };
    }
}

/// Sends what `socket` takes of `bytes` without waiting, and answers how much
/// that was.
///
/// # Safety
///
/// `socket` is an open, non-blocking stream socket until this returns.
#[cfg(any(unix, windows))]
#[allow(
    unsafe_code,
    reason = "a view of a socket named by descriptor needs the caller's word that it is open"
)]
unsafe fn send_now(socket: RawPeerSocket, bytes: &[u8]) -> usize {
    use std::io::Write;
    // SAFETY: this function's contract is the one the callee states.
    let stream = unsafe { crate::c_abi::http_responses::borrow_stream(socket) };
    let mut sent = 0;
    while sent < bytes.len() {
        match (&*stream).write(&bytes[sent..]) {
            Ok(0) => break,
            Ok(n) => sent += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    sent
}

/// Sends nothing: this platform names no socket a batch could write to.
///
/// # Safety
///
/// None; the signature is the one the other platforms have.
#[cfg(not(any(unix, windows)))]
#[allow(unsafe_code, reason = "shares its signature with the other platforms")]
unsafe fn send_now(_socket: RawPeerSocket, _bytes: &[u8]) -> usize {
    0
}

#[cfg(target_os = "linux")]
#[allow(
    unsafe_code,
    reason = "`io_uring` is reached by raw system calls and memory shared with the kernel"
)]
mod ring {
    use std::cell::RefCell;
    use std::os::fd::RawFd;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::{Arrived, QueuedRead, QueuedSend};

    /// One transfer as a ring runs it: the descriptor, and the address and
    /// length of its bytes.
    type Transfer = (RawFd, u64, u32);

    /// Transfers a ring submits in one call; a larger batch takes several.
    const ENTRIES: u32 = 64;

    const IORING_OP_SEND: u8 = 26;
    const IORING_OP_RECV: u8 = 27;
    const IORING_OFF_SQ_RING: libc::off_t = 0;
    const IORING_OFF_SQES: libc::off_t = 0x1000_0000;
    const IORING_FEAT_SINGLE_MMAP: u32 = 1;
    const IORING_ENTER_GETEVENTS: libc::c_uint = 1;

    #[repr(C)]
    #[derive(Default)]
    struct SqOffsets {
        head: u32,
        tail: u32,
        ring_mask: u32,
        ring_entries: u32,
        flags: u32,
        dropped: u32,
        array: u32,
        resv1: u32,
        user_addr: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct CqOffsets {
        head: u32,
        tail: u32,
        ring_mask: u32,
        ring_entries: u32,
        overflow: u32,
        cqes: u32,
        flags: u32,
        resv1: u32,
        user_addr: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct Params {
        sq_entries: u32,
        cq_entries: u32,
        flags: u32,
        sq_thread_cpu: u32,
        sq_thread_idle: u32,
        features: u32,
        wq_fd: u32,
        resv: [u32; 3],
        sq_off: SqOffsets,
        cq_off: CqOffsets,
    }

    #[repr(C)]
    #[derive(Default)]
    struct Sqe {
        opcode: u8,
        flags: u8,
        ioprio: u16,
        fd: i32,
        off: u64,
        addr: u64,
        len: u32,
        msg_flags: u32,
        user_data: u64,
        buf_index: u16,
        personality: u16,
        splice_fd_in: i32,
        pad: [u64; 2],
    }

    #[repr(C)]
    struct Cqe {
        user_data: u64,
        res: i32,
        flags: u32,
    }

    /// One thread's ring. Its submission and completion queues are empty
    /// whenever no call of [`Ring::send`] is running.
    struct Ring {
        fd: RawFd,
        map: *mut libc::c_void,
        map_len: usize,
        sqes: *mut Sqe,
        sqes_len: usize,
        sq_tail: *const AtomicU32,
        sq_mask: u32,
        sq_array: *mut u32,
        cq_head: *const AtomicU32,
        cq_tail: *const AtomicU32,
        cq_mask: u32,
        cqes: *const Cqe,
    }

    impl Drop for Ring {
        fn drop(&mut self) {
            // SAFETY: the mappings and the descriptor are this ring's own,
            // made in `Ring::open`, and nothing uses them after this.
            unsafe {
                if !self.sqes.is_null() {
                    libc::munmap(self.sqes.cast(), self.sqes_len);
                }
                if !self.map.is_null() {
                    libc::munmap(self.map, self.map_len);
                }
                libc::close(self.fd);
            }
        }
    }

    impl Ring {
        fn open() -> Option<Self> {
            let mut params = Params::default();
            // SAFETY: `params` is the structure the call fills in, zeroed as
            // it asks.
            let fd = unsafe { libc::syscall(libc::SYS_io_uring_setup, ENTRIES, &raw mut params) };
            let fd = RawFd::try_from(fd).ok().filter(|fd| *fd >= 0)?;
            let mut ring = Self {
                fd,
                map: std::ptr::null_mut(),
                map_len: 0,
                sqes: std::ptr::null_mut(),
                sqes_len: 0,
                sq_tail: std::ptr::null(),
                sq_mask: 0,
                sq_array: std::ptr::null_mut(),
                cq_head: std::ptr::null(),
                cq_tail: std::ptr::null(),
                cq_mask: 0,
                cqes: std::ptr::null(),
            };
            if params.features & IORING_FEAT_SINGLE_MMAP == 0 {
                return None;
            }
            let sq_len = params.sq_off.array as usize
                + params.sq_entries as usize * std::mem::size_of::<u32>();
            let cq_len = params.cq_off.cqes as usize
                + params.cq_entries as usize * std::mem::size_of::<Cqe>();
            ring.map_len = sq_len.max(cq_len);
            ring.map = map_shared(fd, ring.map_len, IORING_OFF_SQ_RING)?;
            ring.sqes_len = params.sq_entries as usize * std::mem::size_of::<Sqe>();
            ring.sqes = map_shared(fd, ring.sqes_len, IORING_OFF_SQES)?.cast();
            let base = ring.map.cast::<u8>();
            // SAFETY: the kernel answered these offsets for the mapping just
            // made, which is as long as the queues they name.
            unsafe {
                ring.sq_tail = base.add(params.sq_off.tail as usize).cast();
                ring.sq_mask = word_at(base, params.sq_off.ring_mask);
                ring.sq_array = base.add(params.sq_off.array as usize).cast();
                ring.cq_head = base.add(params.cq_off.head as usize).cast();
                ring.cq_tail = base.add(params.cq_off.tail as usize).cast();
                ring.cq_mask = word_at(base, params.cq_off.ring_mask);
                ring.cqes = base.add(params.cq_off.cqes as usize).cast();
            }
            Some(ring)
        }

        /// Runs `transfers`, at most [`ENTRIES`] of them, each `opcode` on a
        /// descriptor and the bytes at an address, and writes each one's
        /// result, as the kernel answers it, to `results`. Answers `false`
        /// when the ring failed; every transfer it accepted has completed by
        /// then all the same, and one it did not accept has the result
        /// `-ECANCELED`.
        ///
        /// # Safety
        ///
        /// Every descriptor is an open, non-blocking stream socket, and every
        /// address is good for its length (to read for a send, to write for
        /// a receive), until this returns.
        unsafe fn run(&mut self, opcode: u8, transfers: &[Transfer], results: &mut [i32]) -> bool {
            debug_assert!(transfers.len() <= ENTRIES as usize);
            results.fill(-libc::ECANCELED);
            // SAFETY: the queue pointers are into this ring's own mappings.
            // Only this thread writes the submission tail and the completion
            // head, and the submission queue is empty between calls, so the
            // entries written here are free.
            let tail = unsafe { (*self.sq_tail).load(Ordering::Relaxed) };
            let mut queued = 0_u32;
            for (index, &(fd, addr, len)) in transfers.iter().enumerate() {
                let slot = tail.wrapping_add(queued) & self.sq_mask;
                // SAFETY: as above; `slot` is within the queue by its mask.
                unsafe {
                    self.sqes.add(slot as usize).write(Sqe {
                        opcode,
                        fd,
                        addr,
                        len,
                        msg_flags: (libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL).cast_unsigned(),
                        user_data: index as u64,
                        ..Sqe::default()
                    });
                    self.sq_array.add(slot as usize).write(slot);
                }
                queued += 1;
            }
            // SAFETY: as above.
            unsafe { (*self.sq_tail).store(tail.wrapping_add(queued), Ordering::Release) };
            let mut left = queued;
            let mut working = true;
            while left > 0 {
                // The kernel stops at a transfer it cannot start, having
                // completed it with its error, so the rest take another call.
                match self.enter(left, 0) {
                    Some(taken) if taken > 0 => left = left.saturating_sub(taken),
                    _ => {
                        working = false;
                        break;
                    }
                }
            }
            let mut pending = queued - left;
            loop {
                pending = pending.saturating_sub(self.reap(results));
                // A transfer still pending uses its buffer, which the caller
                // reuses once this returns.
                if pending == 0 || self.enter(0, pending).is_none() {
                    break;
                }
            }
            working && pending == 0
        }

        /// Reads the completions that have arrived into `results`, and
        /// answers how many there were.
        fn reap(&mut self, results: &mut [i32]) -> u32 {
            // SAFETY: the queue pointers are into this ring's own mappings;
            // the kernel publishes the completion tail after the entries
            // before it.
            let (mut head, tail) = unsafe {
                (
                    (*self.cq_head).load(Ordering::Relaxed),
                    (*self.cq_tail).load(Ordering::Acquire),
                )
            };
            let mut seen = 0;
            while head != tail {
                // SAFETY: as above; the index is within the queue by its mask.
                let (index, result) = unsafe {
                    let cqe = &*self.cqes.add((head & self.cq_mask) as usize);
                    (cqe.user_data, cqe.res)
                };
                if let Some(slot) = usize::try_from(index)
                    .ok()
                    .and_then(|index| results.get_mut(index))
                {
                    *slot = result;
                }
                head = head.wrapping_add(1);
                seen += 1;
            }
            // SAFETY: as above.
            unsafe { (*self.cq_head).store(head, Ordering::Release) };
            seen
        }

        /// Submits `submit` queued transfers, waiting for `complete`
        /// completions.
        /// Answers how many the kernel took, or `None` when the call failed.
        fn enter(&self, submit: u32, complete: u32) -> Option<u32> {
            let flags = if complete > 0 {
                IORING_ENTER_GETEVENTS
            } else {
                0
            };
            loop {
                // SAFETY: the descriptor is this ring's own, and the call
                // reads only the queues mapped from it.
                let taken = unsafe {
                    libc::syscall(
                        libc::SYS_io_uring_enter,
                        self.fd,
                        submit,
                        complete,
                        flags,
                        std::ptr::null::<libc::sigset_t>(),
                        0_usize,
                    )
                };
                if taken >= 0 {
                    return u32::try_from(taken).ok();
                }
                if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                    return None;
                }
            }
        }

        /// Whether a send to a socket with no room completes at once, with
        /// `EAGAIN`, as this module needs.
        fn completes_full_sockets_at_once(&mut self) -> bool {
            let mut pair: [RawFd; 2] = [0; 2];
            // SAFETY: `pair` is the two descriptors the call fills in.
            let made = unsafe {
                libc::socketpair(
                    libc::AF_UNIX,
                    libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                    0,
                    pair.as_mut_ptr(),
                )
            };
            if made != 0 {
                return false;
            }
            let fill = [0_u8; 16 * 1024];
            let mut result = [0_i32];
            // SAFETY: both descriptors are open until closed below, and
            // `fill` outlives every call that reads it.
            let at_once = unsafe {
                while libc::send(
                    pair[0],
                    fill.as_ptr().cast(),
                    fill.len(),
                    libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
                ) > 0
                {}
                let at_once = self.run(
                    IORING_OP_SEND,
                    &[(pair[0], fill.as_ptr().expose_provenance() as u64, 1)],
                    &mut result,
                );
                // Closing the sockets ends a send that did stay pending.
                libc::close(pair[0]);
                libc::close(pair[1]);
                at_once
            };
            at_once && result[0] == -libc::EAGAIN
        }
    }

    /// The 32-bit word `offset` bytes into a ring mapping.
    ///
    /// # Safety
    ///
    /// `base` is the start of a mapping at least `offset + 4` bytes long.
    unsafe fn word_at(base: *const u8, offset: u32) -> u32 {
        // SAFETY: within the mapping, by this function's contract. The kernel
        // aligns the word; an unaligned read asks for nothing more.
        unsafe { base.add(offset as usize).cast::<u32>().read_unaligned() }
    }

    fn map_shared(fd: RawFd, len: usize, offset: libc::off_t) -> Option<*mut libc::c_void> {
        // SAFETY: a new shared mapping of the ring's own descriptor, placed
        // by the kernel.
        let map = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | libc::MAP_POPULATE,
                fd,
                offset,
            )
        };
        (map != libc::MAP_FAILED).then_some(map)
    }

    /// Whether this process may use a ring at all, found out by the first
    /// thread that needs one.
    fn allowed() -> bool {
        static ALLOWED: OnceLock<bool> = OnceLock::new();
        *ALLOWED.get_or_init(|| {
            if std::env::var_os("GOSSAMER_IO_URING").is_some_and(|v| v == "0") {
                return false;
            }
            Ring::open().is_some_and(|mut ring| ring.completes_full_sockets_at_once())
        })
    }

    /// A thread's ring, opened the first time the thread sends a batch.
    enum Slot {
        Unopened,
        Unavailable,
        Open(Ring),
    }

    thread_local! {
        static RING: RefCell<Slot> = const { RefCell::new(Slot::Unopened) };
    }

    /// Runs `transfers` through this thread's ring, `results` taking each
    /// one's. Answers `false` when there is none, or it failed, in which case
    /// a transfer with the result `-ECANCELED` did not run.
    ///
    /// # Safety
    ///
    /// As [`Ring::run`].
    // Must not be inlined: a goroutine can resume on another thread, where
    // the thread-local is a different one.
    #[inline(never)]
    unsafe fn run(opcode: u8, transfers: &[Transfer], results: &mut [i32]) -> bool {
        RING.with_borrow_mut(|slot| {
            if matches!(slot, Slot::Unopened) {
                *slot = allowed()
                    .then(Ring::open)
                    .flatten()
                    .map_or(Slot::Unavailable, Slot::Open);
            }
            let Slot::Open(ring) = slot else {
                return false;
            };
            for (chunk, results) in transfers
                .chunks(ENTRIES as usize)
                .zip(results.chunks_mut(ENTRIES as usize))
            {
                // SAFETY: this function's contract is the one the callee
                // states.
                if !unsafe { ring.run(opcode, chunk, results) } {
                    *slot = Slot::Unavailable;
                    return false;
                }
            }
            true
        })
    }

    thread_local! {
        /// The transfers and results of the batch a thread is running, kept
        /// between batches for their storage.
        static SCRATCH: RefCell<(Vec<Transfer>, Vec<i32>)> =
            const { RefCell::new((Vec::new(), Vec::new())) };
    }

    /// Sends `sends` through this thread's ring. Answers `false` when there
    /// is none, or it failed, in which case what a socket took so far is
    /// recorded and the rest is the caller's to send.
    ///
    /// # Safety
    ///
    /// As [`super::send_batch`].
    #[inline(never)]
    pub(super) unsafe fn send(bytes: &[u8], sends: &mut [QueuedSend]) -> bool {
        SCRATCH.with_borrow_mut(|(transfers, results)| {
            transfers.clear();
            transfers.extend(sends.iter().map(|send| {
                let rest = &bytes[send.start + send.sent..send.start + send.len];
                (
                    send.socket,
                    rest.as_ptr().expose_provenance() as u64,
                    u32::try_from(rest.len()).unwrap_or(u32::MAX),
                )
            }));
            results.clear();
            results.resize(sends.len(), -libc::ECANCELED);
            // SAFETY: the sockets are as this function's contract states, and
            // each address is `bytes`' own, for no more than is left of it.
            let ran = unsafe { run(IORING_OP_SEND, transfers, results) };
            for (send, result) in sends.iter_mut().zip(&*results) {
                if let Ok(sent) = usize::try_from(*result) {
                    send.sent += sent.min(send.len - send.sent);
                }
            }
            ran
        })
    }

    /// Reads `reads` through this thread's ring, and records what arrived in
    /// each one that ran. Without a ring, or once it has failed, the rest are
    /// left for the caller to read.
    ///
    /// # Safety
    ///
    /// As [`super::read_batch`].
    #[inline(never)]
    pub(super) unsafe fn read(into: &mut [u8], reads: &mut [QueuedRead]) {
        SCRATCH.with_borrow_mut(|(transfers, results)| {
            transfers.clear();
            transfers.extend(reads.iter().map(|read| {
                let part = &mut into[read.start..read.start + read.len];
                (
                    read.socket,
                    part.as_mut_ptr().expose_provenance() as u64,
                    u32::try_from(part.len()).unwrap_or(u32::MAX),
                )
            }));
            results.clear();
            results.resize(reads.len(), -libc::ECANCELED);
            // SAFETY: the sockets are as this function's contract states, and
            // each address is its own part of `into`, for no more than its
            // length.
            unsafe { run(IORING_OP_RECV, transfers, results) };
            for (read, result) in reads.iter_mut().zip(&*results) {
                read.arrived = match *result {
                    0 => Some(Arrived::Ended),
                    taken if taken > 0 => Some(Arrived::Bytes(taken.cast_unsigned() as usize)),
                    refused if refused == -libc::EAGAIN => Some(Arrived::Nothing),
                    unread if unread == -libc::ECANCELED => None,
                    _ => Some(Arrived::Ended),
                };
            }
        });
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::io::{Read, Write};
        use std::os::fd::AsRawFd;

        fn connected() -> (std::net::TcpStream, std::net::TcpStream) {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            let client = std::net::TcpStream::connect(listener.local_addr().expect("addr"))
                .expect("connect");
            let (server, _) = listener.accept().expect("accept");
            server.set_nonblocking(true).expect("nonblocking");
            (client, server)
        }

        /// Whether this machine lets the test's thread have a ring.
        fn has_ring() -> bool {
            let (_client, server) = connected();
            let mut sends = [QueuedSend::new(server.as_raw_fd(), 0, 1); 2];
            // SAFETY: the socket is open until the end of the function.
            unsafe { send(b"x", &mut sends) }
        }

        /// Writes to `socket` until it has taken nothing for a while, so its
        /// send buffer and its peer's window are both full.
        fn fill(socket: &std::net::TcpStream) {
            let zeros = vec![0_u8; 64 * 1024];
            loop {
                let mut took = false;
                while matches!((&*socket).write(&zeros), Ok(n) if n > 0) {
                    took = true;
                }
                if !took {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }

        #[test]
        #[cfg_attr(miri, ignore)] // Miri has no io_uring and no loopback sockets.
        fn a_ring_sends_each_socket_its_own_bytes() {
            if !has_ring() {
                return;
            }
            let pairs: Vec<_> = (0..5).map(|_| connected()).collect();
            let bytes = b"onetwothreefourfive";
            let cuts = [(0, 3), (3, 3), (6, 5), (11, 4), (15, 4)];
            let mut sends: Vec<_> = pairs
                .iter()
                .zip(cuts)
                .map(|((_, server), (start, len))| QueuedSend::new(server.as_raw_fd(), start, len))
                .collect();
            // SAFETY: the sockets are open until `pairs` is dropped.
            assert!(unsafe { send(bytes, &mut sends) });
            for (((mut client, _), (start, len)), sent) in pairs.into_iter().zip(cuts).zip(&sends) {
                assert_eq!(sent.sent, len);
                let mut got = vec![0_u8; len];
                client.read_exact(&mut got).expect("read");
                assert_eq!(got, &bytes[start..start + len]);
            }
        }

        #[test]
        #[cfg_attr(miri, ignore)] // Miri has no io_uring and no loopback sockets.
        fn a_full_socket_takes_nothing_and_holds_nothing() {
            if !has_ring() {
                return;
            }
            let (_client, full) = connected();
            let (mut reader, open) = connected();
            fill(&full);
            let mut sends = [
                QueuedSend::new(full.as_raw_fd(), 0, 4),
                QueuedSend::new(open.as_raw_fd(), 0, 4),
            ];
            // SAFETY: both sockets are open until the end of the test.
            assert!(unsafe { send(b"data", &mut sends) });
            assert_eq!(sends[0].sent, 0, "a full socket takes nothing");
            assert_eq!(sends[1].sent, 4);
            let mut got = [0_u8; 4];
            reader.read_exact(&mut got).expect("read");
            assert_eq!(&got, b"data");
        }

        #[test]
        #[cfg_attr(miri, ignore)] // Miri has no io_uring and no loopback sockets.
        fn a_closed_descriptor_does_not_stop_the_transfers_after_it() {
            if !has_ring() {
                return;
            }
            let (mut reader, open) = connected();
            let mut sends = [
                QueuedSend::new(-1, 0, 4),
                QueuedSend::new(open.as_raw_fd(), 0, 4),
            ];
            // SAFETY: the one real socket is open until the end of the test,
            // and the kernel refuses the descriptor that names none.
            assert!(unsafe { send(b"data", &mut sends) });
            assert_eq!(sends[0].sent, 0);
            assert_eq!(sends[1].sent, 4);
            let mut got = [0_u8; 4];
            reader.read_exact(&mut got).expect("read");
            assert_eq!(&got, b"data");
        }

        #[test]
        #[cfg_attr(miri, ignore)] // Miri has no io_uring and no loopback sockets.
        fn a_ring_reads_what_each_socket_has_and_tells_the_rest_apart() {
            if !has_ring() {
                return;
            }
            let (mut writer, with_bytes) = connected();
            let (_quiet_client, quiet) = connected();
            let (closed_client, closed) = connected();
            writer.write_all(b"hello").expect("write");
            drop(closed_client);
            // The bytes and the close cross loopback before they are read.
            std::thread::sleep(std::time::Duration::from_millis(50));
            let mut into = [0_u8; 24];
            let mut reads = [
                QueuedRead::new(with_bytes.as_raw_fd(), 0, 8),
                QueuedRead::new(quiet.as_raw_fd(), 8, 8),
                QueuedRead::new(closed.as_raw_fd(), 16, 8),
            ];
            // SAFETY: the sockets are open until the end of the test.
            unsafe { read(&mut into, &mut reads) };
            assert_eq!(reads[0].arrived, Some(Arrived::Bytes(5)));
            assert_eq!(&into[..5], b"hello");
            assert_eq!(reads[1].arrived, Some(Arrived::Nothing));
            assert_eq!(reads[2].arrived, Some(Arrived::Ended));
        }
    }
}
