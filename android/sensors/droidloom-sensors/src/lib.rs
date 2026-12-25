//! The writer end of the message queue Android's sensor service reads its
//! events from.
//!
//! Android makes the queue and passes it as shared memory: a ring of records
//! of one size, a count of the bytes read, one of the bytes written, and a
//! futex word the reader sleeps on. The layout is libfmq's for one reader and
//! one writer (`SynchronizedReadWrite`), which is fixed between Android's
//! system and its vendor services. This is the part of libfmq a sensor
//! service needs, without its C++.

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// Where one part of the queue lies in shared memory.
#[derive(Clone, Copy, Debug)]
pub struct Part<'a> {
    /// The memory.
    pub fd: BorrowedFd<'a>,
    /// Bytes from its start.
    pub offset: usize,
    /// Bytes long.
    pub length: usize,
}

/// A shared mapping that starts at a [`Part`].
struct Mapping {
    base: *mut libc::c_void,
    mapped: usize,
    skipped: usize,
}

impl Mapping {
    /// Maps `part`, which must hold at least `length` bytes aligned to `align`.
    fn new(part: &Part<'_>, length: usize, align: usize) -> io::Result<Self> {
        if part.length < length || length == 0 || part.offset % align != 0 {
            return Err(io::Error::other("a queue part of the wrong shape"));
        }
        // SAFETY: sysconf takes no pointers.
        let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
            .map_err(io::Error::other)?;
        let skipped = part.offset % page;
        let mapped = skipped + part.length;
        // SAFETY: a new shared mapping of an open descriptor, checked below.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                mapped,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                part.fd.as_raw_fd(),
                libc::off_t::try_from(part.offset - skipped).map_err(io::Error::other)?,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            base,
            mapped,
            skipped,
        })
    }

    fn start(&self) -> *mut u8 {
        // SAFETY: `new` mapped the skipped bytes and the part behind them.
        unsafe { self.base.byte_add(self.skipped).cast() }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: exactly the mapping made in `new`; no borrow outlives self.
        unsafe { libc::munmap(self.base, self.mapped) };
    }
}

/// The writer end of a queue.
pub struct Writer {
    read: Mapping,
    written: Mapping,
    ring: Mapping,
    /// Bytes in the ring.
    size: usize,
    /// Bytes of one record.
    record: usize,
    flag: Mapping,
}

// SAFETY: the pointers are to shared mappings of the writer's own, which any
// thread may use; writing takes `&mut self`.
unsafe impl Send for Writer {}

impl Writer {
    /// Takes the writer end of the queue whose parts are, in libfmq's order,
    /// the read count, the written count, the ring and the event flag's word,
    /// and empties it.
    ///
    /// # Errors
    /// Without all four parts, with a ring that does not hold whole records,
    /// or when the memory cannot be mapped.
    pub fn new(parts: &[Part<'_>], record: usize) -> io::Result<Self> {
        let [read, written, ring, flag] = parts else {
            return Err(io::Error::other("not a queue with an event flag"));
        };
        let size = ring.length;
        if record == 0 || size % record != 0 {
            return Err(io::Error::other("a ring of other records"));
        }
        let writer = Self {
            read: Mapping::new(read, 8, 8)?,
            written: Mapping::new(written, 8, 8)?,
            ring: Mapping::new(ring, record, 8)?,
            size,
            record,
            flag: Mapping::new(flag, 4, 4)?,
        };
        writer.read_count().store(0, Ordering::Release);
        writer.written_count().store(0, Ordering::Release);
        Ok(writer)
    }

    fn read_count(&self) -> &AtomicU64 {
        // SAFETY: eight aligned shared bytes that live as long as self and
        // that both ends use only as an atomic.
        unsafe { AtomicU64::from_ptr(self.read.start().cast()) }
    }

    fn written_count(&self) -> &AtomicU64 {
        // SAFETY: as in `read_count`.
        unsafe { AtomicU64::from_ptr(self.written.start().cast()) }
    }

    fn flag_word(&self) -> &AtomicU32 {
        // SAFETY: as in `read_count`, with four bytes.
        unsafe { AtomicU32::from_ptr(self.flag.start().cast()) }
    }

    /// Queues `records`, whole ones after each other, and wakes the readers
    /// that wait for a bit of `wake`. False without queueing any when they do
    /// not fit: the reader is that far behind.
    ///
    /// # Panics
    /// When `records` does not hold whole records.
    pub fn write(&mut self, records: &[u8], wake: u32) -> bool {
        assert!(records.len() % self.record == 0, "whole records only");
        let written = self.written_count().load(Ordering::Relaxed);
        let read = self.read_count().load(Ordering::Acquire);
        // The reader's count is its to break: then nothing fits.
        let free = written
            .checked_sub(read)
            .and_then(|waiting| self.size.checked_sub(usize::try_from(waiting).ok()?))
            .unwrap_or(0);
        if records.len() > free {
            return false;
        }
        for (index, record) in records.chunks_exact(self.record).enumerate() {
            // Below the ring's size, which is a usize.
            #[allow(clippy::cast_possible_truncation)]
            let place = ((written + (index * self.record) as u64) % self.size as u64) as usize;
            // SAFETY: the ring holds whole records, so one starting inside it
            // ends inside it; the reader leaves the free part alone.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    record.as_ptr(),
                    self.ring.start().add(place),
                    self.record,
                );
            }
        }
        self.written_count()
            .store(written + records.len() as u64, Ordering::Release);
        self.wake(wake);
        true
    }

    /// As libfmq's `EventFlag::wake`.
    fn wake(&self, bits: u32) {
        let word = self.flag_word();
        if word.fetch_or(bits, Ordering::SeqCst) & bits == bits {
            return;
        }
        // SAFETY: a wake uses the word's address only; the unused arguments
        // are null.
        unsafe {
            libc::syscall(
                libc::SYS_futex,
                word.as_ptr(),
                libc::FUTEX_WAKE_BITSET,
                libc::c_int::MAX,
                std::ptr::null::<libc::timespec>(),
                std::ptr::null::<u32>(),
                bits,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::{AsFd, FromRawFd, OwnedFd};

    const RECORD: usize = 96;
    const COUNT: usize = 4;
    const WAKE: u32 = 1;

    /// A queue laid out as libfmq does: counts, word and ring in one memory,
    /// each part at a multiple of 64 bytes.
    struct Queue {
        fd: OwnedFd,
        parts: [(usize, usize); 4],
    }

    impl Queue {
        fn new() -> Self {
            // SAFETY: a terminated name; the result is checked below.
            let raw = unsafe { libc::memfd_create(c"queue".as_ptr(), 0) };
            assert!(raw >= 0);
            // SAFETY: a new descriptor nothing else owns.
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };
            // The ring crosses into a second page, as a real one may.
            let parts = [(0, 8), (64, 8), (4096, RECORD * COUNT), (128, 4)];
            // SAFETY: an open descriptor.
            assert_eq!(unsafe { libc::ftruncate(raw, 8192) }, 0);
            Self { fd, parts }
        }

        fn parts(&self) -> [Part<'_>; 4] {
            self.parts.map(|(offset, length)| Part {
                fd: self.fd.as_fd(),
                offset,
                length,
            })
        }

        fn bytes(&self, offset: usize, length: usize) -> Vec<u8> {
            use std::os::unix::fs::FileExt;
            let file = std::fs::File::from(self.fd.try_clone().unwrap());
            let mut bytes = vec![0; length];
            file.read_exact_at(&mut bytes, offset as u64).unwrap();
            bytes
        }

        fn count(&self, part: usize) -> u64 {
            u64::from_ne_bytes(self.bytes(self.parts[part].0, 8).try_into().unwrap())
        }
    }

    fn read_all(writer: &Writer) {
        let written = writer.written_count().load(Ordering::Acquire);
        writer.read_count().store(written, Ordering::Release);
    }

    #[test]
    fn records_land_in_order_and_wrap() {
        let queue = Queue::new();
        let mut writer = Writer::new(&queue.parts(), RECORD).unwrap();
        for value in 1..=6u8 {
            assert!(writer.write(&[value; RECORD], WAKE));
            assert_eq!(queue.count(1), u64::from(value) * RECORD as u64);
            let slot = (usize::from(value) - 1) % COUNT;
            assert_eq!(queue.bytes(4096 + slot * RECORD, RECORD), [value; RECORD]);
            read_all(&writer);
        }
        // Two at once, over the ring's end.
        let mut two = vec![7; RECORD];
        two.extend([8; RECORD]);
        assert!(writer.write(&[9; RECORD], WAKE));
        assert!(writer.write(&two, WAKE));
        assert_eq!(queue.bytes(4096 + 3 * RECORD, RECORD), [7; RECORD]);
        assert_eq!(queue.bytes(4096, RECORD), [8; RECORD]);
    }

    #[test]
    fn a_full_queue_takes_all_or_nothing() {
        let queue = Queue::new();
        let mut writer = Writer::new(&queue.parts(), RECORD).unwrap();
        assert!(writer.write(&[1; RECORD * 3], WAKE));
        assert!(!writer.write(&[2; RECORD * 2], WAKE));
        assert_eq!(queue.count(1), 3 * RECORD as u64);
        assert!(writer.write(&[3; RECORD], WAKE));
        assert!(!writer.write(&[4; RECORD], WAKE));
        // A reader's count ahead of the writer's fits nothing either.
        writer.read_count().store(u64::MAX, Ordering::Release);
        assert!(!writer.write(&[5; RECORD], WAKE));
    }

    #[test]
    fn a_sleeping_reader_wakes() {
        let queue = Queue::new();
        let mut writer = Writer::new(&queue.parts(), RECORD).unwrap();
        let flag = Mapping::new(&queue.parts()[3], 4, 4).unwrap();
        let address = flag.start() as usize;
        let reader = std::thread::spawn(move || {
            // As EventFlag::wait: sleep while the word still reads 0.
            let limit = libc::timespec {
                tv_sec: 5,
                tv_nsec: 0,
            };
            // SAFETY: the mapping outlives the thread, which is joined below.
            unsafe {
                libc::syscall(
                    libc::SYS_futex,
                    address as *mut u32,
                    libc::FUTEX_WAIT,
                    0,
                    &raw const limit,
                )
            }
        });
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(writer.write(&[1; RECORD], WAKE));
        assert_eq!(reader.join().unwrap(), 0, "the wait timed out");
        assert_eq!(queue.bytes(128, 4), WAKE.to_ne_bytes());
    }

    #[test]
    fn other_queues_are_refused() {
        let queue = Queue::new();
        let parts = queue.parts();
        assert!(Writer::new(&parts[..3], RECORD).is_err());
        assert!(Writer::new(&parts, RECORD + 1).is_err());
        assert!(Writer::new(&parts, 0).is_err());
        let mut odd = parts;
        odd[1].offset = 66;
        assert!(Writer::new(&odd, RECORD).is_err());
    }
}
