//! The wall-clock contract: the clock page's layout, the propose protocol and the policy the
//! service applies. Reading is a read-only mapping of [`ClockPage`] plus the monotonic counter,
//! setting is a read/write mapping of the same page through [`ClockWriter`], and proposing is an
//! endpoint [`policy::decide`] answers with a word [`request`] builds.
//! Wall-clock time is [`wall_nanoseconds`]: the counter plus an offset, and only the offset is ever
//! written, so a clock step cannot perturb `Instant`. Every time is nanoseconds since the Unix
//! epoch in a `u64`, which runs out in 2554.
//!
//! The identity is frozen: [`MAGIC`] is `CLOCKv01`, [`VERSION`] is 1.0 and [`INTERFACE_ID`] is
//! 8, and the layout is the seven words [`WORDS`] counts, in the order its documentation gives.
//!
//! # Examples
//!
//! A writer stamps a frame and publishes to it, and a reader reads the same seven words. Here the
//! frame is an array of seven `AtomicU64`; in a system it is a page both processes map.
//!
//! ```
//! use core::sync::atomic::AtomicU64;
//! use clock_contract::{ClockPage, ClockWriter, NANOSECONDS_PER_SECOND, State, WORDS, offset_for};
//!
//! let frame = [const { AtomicU64::new(0) }; WORDS];
//! // SAFETY: `frame` is aligned and sized for the page by its type, an atomic may change through
//! // a shared reference, and the frame outlives the writer and the reader below.
//! let writer = unsafe { ClockWriter::new(core::ptr::from_ref(&frame).cast_mut()) };
//! let reader = unsafe { ClockPage::new(&frame) };
//!
//! // Before anyone publishes, the reader learns that the clock is unknown, and gets no time.
//! assert_eq!(reader.read().wall_nanoseconds(5), None);
//!
//! // The machine has been up for 5 seconds when the writer learns the wall time.
//! let monotonic = 5 * NANOSECONDS_PER_SECOND;
//! let now = 1_800_000_000 * NANOSECONDS_PER_SECOND;
//! writer.initialize();
//! let generation = writer.publish(State::SET, offset_for(now, monotonic));
//!
//! let reading = reader.read();
//! assert_eq!(reading.state, State::SET);
//! assert_eq!(reading.generation, generation);
//! assert_eq!(reading.wall_nanoseconds(monotonic), Some(now));
//! ```

#![cfg_attr(not(test), no_std)]

#[cfg(not(target_has_atomic = "64"))]
compile_error!("clock_contract needs 64-bit atomics: every word of the clock page is an AtomicU64");

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeExample;

// The atomics are loom's under `--cfg loom` and the real ones otherwise, which is what lets
// the `loom` model checker replay the clock page under every interleaving the C11 model permits
// (build with `RUSTFLAGS="--cfg loom"`). The algorithms below are written once and are the ones the
// clock service runs: only where the words live differs, and that is not what is being checked.
#[cfg(not(loom))]
use core::sync::atomic::{AtomicU64, Ordering, fence};

#[cfg(loom)]
use loom::sync::atomic::{AtomicU64, Ordering, fence};

/// Give the model checker a scheduling point inside a spin, and the CPU a hint outside one.
///
/// A writer spins while another writer holds the claim. On real hardware that is a few
/// instructions and `spin_loop` is the right hint. Under loom it is a **liveness hazard**: loom's
/// scheduler is cooperative, and a thread that spins without yielding can starve the writer whose
/// progress the spin is waiting for, so the model never terminates. `yield_now` tells loom this is
/// a point where the other thread must be allowed to run, which is exactly what the hardware does
/// for free. A reader never spins, so it never calls this.
#[inline]
fn spin_hint() {
    #[cfg(loom)]
    loom::thread::yield_now();
    #[cfg(not(loom))]
    core::hint::spin_loop();
}

/// Nanoseconds in a second, the conversion every reader does exactly once.
#[doc(alias = "nanoseconds per second")]
pub const NANOSECONDS_PER_SECOND: u64 = 1_000_000_000;

/// Wall-clock nanoseconds, from the offset the clock page carries and the monotonic nanoseconds
/// the reader measured for itself.
///
/// Saturating rather than wrapping: an implausible offset should read as an implausible time, not
/// as a plausible one on the other side of the wrap.
///
/// # Examples
///
/// Setting the wall clock is writing an offset; the monotonic counter is not in the expression:
///
/// ```
/// use clock_contract::{NANOSECONDS_PER_SECOND, offset_for, wall_nanoseconds};
///
/// // The machine has been up for 5 seconds and the service has just learned the wall time.
/// let monotonic = 5 * NANOSECONDS_PER_SECOND;
/// let now = 1_800_000_000 * NANOSECONDS_PER_SECOND;
/// let offset = offset_for(now, monotonic);
/// assert_eq!(wall_nanoseconds(offset, monotonic), now);
///
/// // Two seconds later, with nobody having touched anything.
/// let monotonic = 7 * NANOSECONDS_PER_SECOND;
/// assert_eq!(wall_nanoseconds(offset, monotonic), now + 2 * NANOSECONDS_PER_SECOND);
///
/// // An operator steps the clock a minute forward. Only the offset changes.
/// let stepped = offset_for(now + 60 * NANOSECONDS_PER_SECOND, monotonic);
/// assert_eq!(wall_nanoseconds(stepped, monotonic), now + 60 * NANOSECONDS_PER_SECOND);
/// assert_eq!(monotonic, 7 * NANOSECONDS_PER_SECOND); // untouched, and there is no way to touch it
/// ```
pub const fn wall_nanoseconds(offset_nanoseconds: u64, monotonic_nanoseconds: u64) -> u64 {
    offset_nanoseconds.saturating_add(monotonic_nanoseconds)
}

/// The offset that makes `monotonic_nanoseconds` read as `unix_nanoseconds`: what the clock service
/// writes when it learns the time. The inverse of [`wall_nanoseconds`].
///
/// A `monotonic_nanoseconds` past `unix_nanoseconds` saturates to an offset of zero, and
/// [`wall_nanoseconds`] then reads as uptime since the epoch, which is the reading this crate
/// exists to prevent. [`policy::is_plausible`] makes that unreachable for a proposal or a real-time
/// clock (RTC) reading, since a plausible wall time exceeds any uptime a machine has, but
/// [`ClockWriter::publish`] accepts any offset from a holder of the set authority, so such a caller
/// owns the check.
pub const fn offset_for(unix_nanoseconds: u64, monotonic_nanoseconds: u64) -> u64 {
    unix_nanoseconds.saturating_sub(monotonic_nanoseconds)
}

// ================================================================================================
// What the machine knows about the time, which includes "nothing".
// ================================================================================================

/// **The states the wall clock can be in, and one of them is "I do not know".**
///
/// A clock that does not know the time must say so instead of guessing. A machine with no real-time clock (RTC), or
/// with an RTC reporting something impossible, must say so; confidently reporting 1970 plus uptime
/// is the failure, because the caller cannot tell it from a real answer.
///
/// It is the page's state word as written: a value this crate does not name survives a read and
/// reads as known, since only [`State::UNKNOWN`] says the clock does not know.
///
/// The reply to [`Operation::STATE`] carries a state in the word that carries a refusal, so no
/// state ever takes a value a refusal code takes: -4095 to -1, read as a two's-complement word.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct State(u64);

impl State {
    /// **The wall clock is unknown.** No clock page, no clock service, an RTC that is absent, or an
    /// RTC whose reading failed [`policy::is_plausible`]. The offset is meaningless and must
    /// not be used. This is also what a zeroed page reads as, so a page nobody has published to is
    /// honest by default rather than by initialization.
    pub const UNKNOWN: Self = Self(0);
    /// Set once at startup from the hardware real-time clock (RTC). As good as the battery-backed clock on the board,
    /// which on QEMU is the host's clock and on a real board is whatever the coin cell managed.
    #[doc(alias = "RTC")]
    pub const REAL_TIME_CLOCK: Self = Self(1);
    /// Set outright by an authority holding the page read/write: an operator, or the service's own
    /// startup on a machine where that is the only source.
    pub const SET: Self = Self(2);
    /// Set from a **proposal the service accepted**, which is where a network time client's work
    /// lands. Distinguished from [`SET`](Self::SET) because "an external source I bounded" and "a human told
    /// me" are different provenance, and the difference is exactly what a caller deciding whether
    /// to trust a certificate expiry wants.
    pub const SYNCHRONIZED: Self = Self(3);

    /// Whether this state means the machine actually knows the time.
    pub const fn is_known(self) -> bool {
        self.0 != Self::UNKNOWN.0
    }
}

impl From<u64> for State {
    fn from(word: u64) -> Self {
        Self(word)
    }
}

impl From<State> for u64 {
    fn from(state: State) -> u64 {
        state.0
    }
}

// ================================================================================================
// The clock page: the read authority, and the set authority, are mappings of these fifty-six bytes.
// ================================================================================================

/// The page's first eight bytes, so a reader can tell a published clock page from a zeroed frame or
/// from somebody else's page. They read `CLOCKv01` in memory on every target, and the two digits
/// are [`VERSION`]'s breaking part.
pub const MAGIC: [u8; 8] = *b"CLOCKv01";

/// [`MAGIC`] as the word the page's first atomic holds: its bytes in this target's order, so the
/// bytes in memory are the magic's.
pub const MAGIC_WORD: u64 = u64::from_ne_bytes(MAGIC);

/// This interface's version, 1.0: the breaking part in bits 31 to 16, the additions part in bits 15
/// to 0, held at zero, so any change a peer can see raises the breaking part. It covers every
/// number a second party compiles in: the page's seven-word layout and [`MAGIC`], the [`State`]
/// values, the [`request`] word and its [`Operation`]s, the [`Status`] values and the [`policy`]
/// bounds. `VERSION` rides in no message and on no page, only
/// in the pair a program declares. A break raises the breaking part and re-mints the magic's
/// digits in one change, which the changelog records.
pub const VERSION: u32 = 1 << 16;

// The magic's two digits are the breaking part.
const _: () = assert!(((MAGIC[6] - b'0') as u32 * 10 + (MAGIC[7] - b'0') as u32) == VERSION >> 16);

/// This interface's identity: 8, naming the clock page and its propose call. The number is this
/// interface's for good: no other interface takes it, and a format change is a new version, never a
/// new number. A program declares the pair of this id and [`VERSION`]; the system that links the
/// programs keeps the table of ids and holds it to that rule.
pub const INTERFACE_ID: u64 = 8;

/// The words the clock page uses: seven, at the indices [`MAGIC_WORD_INDEX`],
/// [`PUBLISH_WORD_INDEX`], [`CLAIM_WORD_INDEX`], [`STATE_WORD_INDEX`] and [`OFFSET_WORD_INDEX`]
/// give. The rest of the frame is reserved and must read as zero: a future field is a new index,
/// and an old reader that never learned about it is unaffected.
pub const WORDS: usize = 7;

// The layout, one list rather than seven scattered offsets. Word 0 is the magic, word 1 the publish
// count, word 2 the writers' claim, then two copies of the state and the offset: copy 0 in words 3
// and 4, copy 1 in words 5 and 6. The publish count's low bit names the copy readers use. A word's
// byte offset in the page is its index times eight.

/// The index of the page's word that holds [`MAGIC`]: word 0.
pub const MAGIC_WORD_INDEX: usize = 0;
/// The index of the publish count: word 1. A reader loads it before and after it reads a copy, and
/// its low bit names the copy readers use.
pub const PUBLISH_WORD_INDEX: usize = 1;
/// The index of the writers' claim: word 2. No reader looks at it.
pub const CLAIM_WORD_INDEX: usize = 2;
/// The indices of the state of copy 0 and of copy 1: words 3 and 5.
pub const STATE_WORD_INDEX: [usize; 2] = [3, 5];
/// The indices of the offset of copy 0 and of copy 1: words 4 and 6.
pub const OFFSET_WORD_INDEX: [usize; 2] = [4, 6];

/// The claim word's two values. A writer moves it from free to held with a compare-exchange before
/// it touches anything else, and back to free once its publish is visible. No reader looks at it.
const CLAIM_FREE: u64 = 0;
const CLAIM_HELD: u64 = 1;

/// The copy that holds the publish numbered `generation`: its low bit.
const fn copy_for(generation: u64) -> usize {
    (generation & 1) as usize
}

/// What a reader gets out of the page in one consistent look.
///
/// `Reading::default()` is the unknown reading, the one a zeroed page gives: [`State::UNKNOWN`],
/// an offset of zero and a generation of zero.
///
/// A new field may join these, so code outside this crate builds a reading from
/// `Reading::default()` and sets the fields it needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub struct Reading {
    /// One of [`State`]'s values.
    pub state: State,
    /// Wall-clock nanoseconds at monotonic zero. Meaningless unless [`State::is_known`].
    #[doc(alias = "offset in nanoseconds")]
    pub offset_nanoseconds: u64,
    /// How many times the page has been published to: the publish count this reading came with. A
    /// reader that cares whether the clock stepped under it (a log, a cache with an expiry)
    /// compares this across two readings instead of comparing timestamps and guessing.
    pub generation: u64,
}

impl Reading {
    /// The wall-clock nanoseconds this reading gives at `monotonic_nanoseconds`, or `None` when the
    /// state says the clock is unknown, so an unknown clock never reads as uptime since 1970. The
    /// sum saturates, as the free [`wall_nanoseconds`] does.
    ///
    /// # Examples
    ///
    /// ```
    /// use clock_contract::{NANOSECONDS_PER_SECOND, Reading, State};
    ///
    /// let mut reading = Reading::default();
    /// reading.offset_nanoseconds = 1_800_000_000 * NANOSECONDS_PER_SECOND;
    /// assert_eq!(reading.wall_nanoseconds(5), None); // the offset of an unknown clock is no time
    /// reading.state = State::SET;
    /// assert_eq!(reading.wall_nanoseconds(5), Some(1_800_000_000 * NANOSECONDS_PER_SECOND + 5));
    /// ```
    #[doc(alias = "wall clock")]
    pub const fn wall_nanoseconds(&self, monotonic_nanoseconds: u64) -> Option<u64> {
        if self.state.is_known() {
            Some(wall_nanoseconds(
                self.offset_nanoseconds,
                monotonic_nanoseconds,
            ))
        } else {
            None
        }
    }

    /// The wall-clock time this reading gives at `monotonic_nanoseconds`, as a [`Duration`] since
    /// the Unix epoch, or `None` when the state says the clock is unknown. The sum saturates, as
    /// [`wall_nanoseconds`] does.
    ///
    /// [`Duration`]: core::time::Duration
    ///
    /// # Examples
    ///
    /// ```
    /// use clock_contract::{NANOSECONDS_PER_SECOND, Reading, State};
    ///
    /// let mut reading = Reading::default();
    /// reading.state = State::SYNCHRONIZED;
    /// reading.offset_nanoseconds = 1_800_000_000 * NANOSECONDS_PER_SECOND;
    /// let now = reading.since_unix_epoch(5 * NANOSECONDS_PER_SECOND);
    /// assert_eq!(now.map(|time| time.as_secs()), Some(1_800_000_005));
    /// assert_eq!(Reading::default().since_unix_epoch(5), None);
    /// ```
    pub const fn since_unix_epoch(
        &self,
        monotonic_nanoseconds: u64,
    ) -> Option<core::time::Duration> {
        if self.state.is_known() {
            Some(core::time::Duration::from_nanos(wall_nanoseconds(
                self.offset_nanoseconds,
                monotonic_nanoseconds,
            )))
        } else {
            None
        }
    }
}

/// **The clock page**, as seen through one process's mapping of it. Readers are many, writers are
/// several (any process holding the page read/write), and no lock can be held across an
/// address-space boundary, so the page keeps two copies of the time and a publish count, and **a
/// reader never waits on a writer**.
///
/// The writer fills the copy the current count does not name, then advances the count, which moves
/// every later reader to the new copy in one store. A reader loads the count, reads the copy it
/// names, and loads the count again: equal means the pair is whole. Unequal means a publish
/// finished during the read, and the reader goes again; a writer that has stopped finishes nothing,
/// so it never makes a reader retry. Writers exclude each other through a separate claim word,
/// which readers never touch, so a writer that stops holding the claim blocks only later writers.
///
/// This is the `timehands` ring of `sys/kern/kern_tc.c` in OpenBSD (revision 1.84) and FreeBSD
/// (`f5f924ebd309`): `tc_windup` writes the record after the current one, readers such as
/// `binuptime` check `th_generation` before and after. Here there are two records and one
/// generation word. The fences sit where FreeBSD's `atomic_thread_fence_rel` and
/// `atomic_thread_fence_acq` (OpenBSD's `membar_producer` and `membar_consumer`) sit. The
/// orderings, and what each pairs with, are at the stores and loads below.
///
/// # BUGS
///
/// - The orderings are checked against C11 by loom, not against Arm's or RISC-V's model.
/// - A writer stopped while it holds the claim blocks every later writer until a restarted writer's
///   [`ClockWriter::initialize`] gives the claim back. Readers keep reading the last
///   publish. Nothing in this crate can tell a writer that stopped for good from one that is only
///   paused, so `initialize` trusts its caller to know: a paused writer that resumes after the
///   claim was given back writes beside the restarted one, and the two can fill the same copy or
///   hand out the same generation. The caller's knowledge that the old writer is gone is also what
///   orders that writer's last stores before the restart; nothing on the page does.
/// - The publish count is a `u64` and wraps after 2^64 publishes, at which point a reader that slept
///   across exactly 2^64 of them would accept a torn pair. A publish a nanosecond would take five
///   centuries to get there.
#[derive(Debug, Clone, Copy)]
pub struct ClockPage {
    base: *const AtomicU64,
}

// SAFETY: the whole point of the page is that several address spaces share it; every access below
// goes through atomics, so there is no non-atomic aliasing to protect against.
unsafe impl Send for ClockPage {}
// SAFETY: as for `Send` above: the page is shared by construction and every access goes through atomics, so there is no non-atomic aliasing to protect against.
unsafe impl Sync for ClockPage {}

impl ClockPage {
    /// Name the clock page mapped at `page`. The clock page has no safe reader over its bytes:
    /// writers publish while readers read, so every access is one of the page's atomic loads and
    /// stores, through this pointer.
    ///
    /// # Safety
    ///
    /// `page` must point at a mapped, 8-byte-aligned frame of [`WORDS`] words, and it must stay
    /// mapped for as long as this value is used. A read-only mapping is enough: a `ClockPage`
    /// only loads. A writer names the page with [`ClockWriter::new`] instead.
    pub const unsafe fn new(page: *const [AtomicU64; WORDS]) -> Self {
        ClockPage { base: page.cast() }
    }

    fn word(&self, i: usize) -> &AtomicU64 {
        // SAFETY: `new`'s contract is a mapped frame; `i` is always one of the `*_WORD_INDEX`
        // constants, all of which are below WORDS and therefore inside the frame.
        unsafe { &*self.base.add(i) }
    }

    /// One consistent look at the page. Never blocks a writer, never waits on one, and never
    /// fails: a page without the magic reads as [`State::UNKNOWN`], which is the truth about a
    /// frame nobody has published to.
    ///
    /// It loops only while publishes finish during its own look, which a stopped writer cannot do.
    pub fn read(&self) -> Reading {
        const UNKNOWN: Reading = Reading {
            state: State::UNKNOWN,
            offset_nanoseconds: 0,
            generation: 0,
        };
        // Acquire: pairs with the release store of the magic in `initialize`.
        if self.word(MAGIC_WORD_INDEX).load(Ordering::Acquire) != MAGIC_WORD {
            return UNKNOWN;
        }
        loop {
            if let Some(reading) = self.read_once() {
                return reading;
            }
        }
    }

    /// One attempt at a reading: `None` when a publish finished while it read, so the copy it read
    /// may have been rewritten under it.
    fn read_once(&self) -> Option<Reading> {
        // Acquire: pairs with the release store of the publish count in `flip`, so the copy this
        // count names holds at least the pair that publish wrote.
        let generation = self.word(PUBLISH_WORD_INDEX).load(Ordering::Acquire);
        let copy = copy_for(generation);
        let state = State(self.word(STATE_WORD_INDEX[copy]).load(Ordering::Relaxed));
        let offset_nanoseconds = self.word(OFFSET_WORD_INDEX[copy]).load(Ordering::Relaxed);
        // Keep the two data loads above the second load of the count. Without it the compiler or
        // the machine may move them after it, and the check would validate nothing.
        //
        // PAIR: the writer's `fence(Ordering::Release)` before its data stores in `fill`. If
        // either data load above read a store made after that fence, the two fences synchronize,
        // and the count the writer read before its fence (one below its own publish, and above the
        // `generation` this reader holds) is visible to the load below. So a copy rewritten under
        // this reader always shows as a moved count. Both halves must be here, because a reader is
        // in a different address space and reaches this page with no syscall: no message
        // rendezvous underneath supplies the edge.
        fence(Ordering::Acquire);
        // Equal, not "within one": a count one above ours can belong to a writer that is already
        // filling our copy for the publish after it, and equality is what proves no publish
        // finished. The full 64-bit count, not the copy bit, is what lets a reader that slept
        // across two publishes see that it did.
        (self.word(PUBLISH_WORD_INDEX).load(Ordering::Relaxed) == generation).then_some(Reading {
            state,
            offset_nanoseconds,
            generation,
        })
    }
}

/// **A writer's handle on the clock page**: the set authority. It carries
/// [`initialize`](Self::initialize), [`publish`](Self::publish) and
/// [`try_publish`](Self::try_publish), and [`read`](Self::read) for a writer that also reads.
///
/// A [`ClockPage`] only loads, so a process that maps the page read-only can hold one safely. A
/// `ClockWriter` stores, so its constructor demands a read/write mapping: a value built over a
/// read-only mapping would turn a safe call into a write the mapping does not allow.
#[derive(Debug, Clone, Copy)]
pub struct ClockWriter {
    page: ClockPage,
}

impl ClockWriter {
    /// Name the clock page mapped read/write at `page`, to write it.
    ///
    /// # Safety
    ///
    /// `page` must point at a mapped, 8-byte-aligned frame of [`WORDS`] words that is the clock
    /// page, or a zeroed frame about to become one through [`initialize`](Self::initialize). The
    /// mapping must allow reads and writes over the whole page, and it must stay mapped for as long
    /// as this value is used.
    pub const unsafe fn new(page: *mut [AtomicU64; WORDS]) -> Self {
        ClockWriter {
            page: ClockPage {
                base: page.cast_const().cast(),
            },
        }
    }

    fn word(&self, i: usize) -> &AtomicU64 {
        self.page.word(i)
    }

    /// One consistent look at the page, as [`ClockPage::read`] gives it.
    pub fn read(&self) -> Reading {
        self.page.read()
    }

    /// [`ClockPage`]'s single attempt at a reading, for the tests that race one against a writer.
    #[cfg(test)]
    fn read_once(&self) -> Option<Reading> {
        self.page.read_once()
    }

    /// Stamp a fresh frame as a clock page in the unknown state. The writer does this at start,
    /// before anyone else has a mapping on a fresh frame, so it needs no claim.
    ///
    /// **Calling it again is safe, and changes nothing a reader has seen.** A frame that already
    /// carries the magic is a page a previous run of the writer stamped, and readers may already
    /// map it, so it is left as it is: the publish count and both copies carry on, and a reader
    /// comparing `generation` across a restart never sees it go backward. The one exception is a
    /// claim left held by a writer that stopped inside a publish, which every later `publish` would
    /// wait on forever. The caller is the only writer and the one before it has stopped, so this
    /// gives the claim back. A copy that writer half filled is the spare one, which no reader is
    /// using and the next publish fills whole.
    ///
    /// The caller hands it a zeroed frame: `initialize` writes the seven words and nothing else,
    /// so the rest of the frame, which [`WORDS`] says is reserved and must read as zero, is whatever
    /// the frame held.
    ///
    /// The magic goes down **last**, with a release, so a reader that races the first publish sees
    /// either a page it does not recognize (and reports unknown) or a fully initialized one. Never
    /// a recognized page with garbage in it.
    pub fn initialize(&self) {
        // A compare-exchange of the magic for itself rather than a load: it answers the same
        // question (is the magic already there?) and writes nothing new. A lone load here left the
        // loom model of the first initialize with a single interleaving to check.
        if self
            .word(MAGIC_WORD_INDEX)
            .compare_exchange(MAGIC_WORD, MAGIC_WORD, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            if self.word(CLAIM_WORD_INDEX).load(Ordering::Relaxed) == CLAIM_HELD {
                // Release, as in `release`: the next writer's acquire in `take_claim` must see the
                // publish count as this writer sees it, or it may fill the copy readers are using.
                // That this writer sees the stopped one's last stores at all rests on the stop
                // itself, which the restart is ordered after (BUGS).
                self.word(CLAIM_WORD_INDEX)
                    .store(CLAIM_FREE, Ordering::Release);
            }
            return;
        }
        self.word(PUBLISH_WORD_INDEX).store(0, Ordering::Relaxed);
        self.word(CLAIM_WORD_INDEX)
            .store(CLAIM_FREE, Ordering::Relaxed);
        for copy in 0..2 {
            self.word(STATE_WORD_INDEX[copy])
                .store(State::UNKNOWN.0, Ordering::Relaxed);
            self.word(OFFSET_WORD_INDEX[copy])
                .store(0, Ordering::Relaxed);
        }
        // Release: a reader whose acquire load in `read` sees the magic sees every store above.
        self.word(MAGIC_WORD_INDEX)
            .store(MAGIC_WORD, Ordering::Release);
    }

    /// Write a new state and offset. **This is the set authority**: it needs nothing but a
    /// read/write mapping, because being able to write the offset is what setting the clock means.
    ///
    /// Waits while another writer holds the claim, and never makes a reader wait. Returns the new
    /// generation.
    pub fn publish(&self, new_state: State, offset_nanoseconds: u64) -> u64 {
        self.claim();
        self.publish_claimed(new_state, offset_nanoseconds)
    }

    /// [`publish`](Self::publish), or `None` without waiting when another writer holds the claim.
    /// A writer that must not wait on a stopped one (see the BUGS of [`ClockPage`]) calls this and
    /// decides for itself what to do instead.
    ///
    /// # Examples
    ///
    /// ```
    /// use core::sync::atomic::AtomicU64;
    /// use clock_contract::{ClockWriter, State, WORDS};
    ///
    /// let frame = [const { AtomicU64::new(0) }; WORDS];
    /// // SAFETY: `frame` is aligned and sized for the page by its type, an atomic may change
    /// // through a shared reference, and the frame outlives the writer.
    /// let writer = unsafe { ClockWriter::new(core::ptr::from_ref(&frame).cast_mut()) };
    /// writer.initialize();
    /// let generation = writer.publish(State::SET, 7);
    /// // With no other writer holding the claim, it publishes at once.
    /// assert_eq!(writer.try_publish(State::SET, 8), Some(generation + 1));
    /// ```
    #[doc(alias = "try_lock_write")]
    pub fn try_publish(&self, new_state: State, offset_nanoseconds: u64) -> Option<u64> {
        // A strong compare-exchange, not `take_claim`'s weak one: a weak one may fail with the
        // claim free, and this would then give up on a claim nobody holds. Acquire on success for
        // the reason `take_claim` gives.
        self.word(CLAIM_WORD_INDEX)
            .compare_exchange(CLAIM_FREE, CLAIM_HELD, Ordering::Acquire, Ordering::Relaxed)
            .ok()?;
        Some(self.publish_claimed(new_state, offset_nanoseconds))
    }

    /// Fill, flip and give the claim back, for a writer that holds the claim. Returns the new
    /// generation.
    fn publish_claimed(&self, new_state: State, offset_nanoseconds: u64) -> u64 {
        let generation = self.fill(new_state, offset_nanoseconds);
        self.flip(generation);
        self.release();
        generation
    }

    /// Take the writers' claim, waiting while another writer holds it.
    fn claim(&self) {
        while !self.take_claim() {
            spin_hint();
        }
    }

    /// Take the writers' claim if it is free, and say whether this writer now holds it.
    fn take_claim(&self) -> bool {
        // Acquire on success: pairs with the release store in `release`, so this writer sees the
        // last writer's publish count and its copy's stores, and its own stores to that copy two
        // publishes later are ordered after them.
        self.word(CLAIM_WORD_INDEX)
            .compare_exchange_weak(CLAIM_FREE, CLAIM_HELD, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    }

    /// Write the pair into the copy readers are not using, and return the generation it is for.
    /// The caller holds the claim.
    fn fill(&self, new_state: State, offset_nanoseconds: u64) -> u64 {
        // Relaxed: only a claim holder stores the count, and the claim's acquire already made the
        // last holder's store visible here.
        let generation = self
            .word(PUBLISH_WORD_INDEX)
            .load(Ordering::Relaxed)
            .wrapping_add(1);
        let copy = copy_for(generation);
        // **The count read above must be visible before the data stores below**, to any reader
        // that sees one of them. Those stores rewrite the copy that readers holding the count two
        // below `generation` read, and such a reader detects it only by finding the count moved.
        // This is the fence `tc_windup` in FreeBSD's `kern_tc.c` places after zeroing the
        // record's `th_generation` and before copying into it (`atomic_thread_fence_rel`; OpenBSD
        // has `membar_producer`, which orders stores only). There the earlier access is a store;
        // here the count is not rewritten before the fill, so it is the load above, and a release
        // fence orders earlier loads as well as earlier stores ahead of the stores after it. The
        // claim's acquire does not do this: an acquire orders later accesses after itself, not
        // earlier accesses ahead of later ones.
        //
        // PAIR: the reader's `fence(Ordering::Acquire)` in `read_once`.
        fence(Ordering::Release);
        self.word(STATE_WORD_INDEX[copy])
            .store(new_state.0, Ordering::Relaxed);
        self.word(OFFSET_WORD_INDEX[copy])
            .store(offset_nanoseconds, Ordering::Relaxed);
        generation
    }

    /// Move readers to the copy `fill` wrote.
    fn flip(&self, generation: u64) {
        // Release: pairs with the reader's acquire load of the count in `read_once`, so a reader
        // that sees `generation` sees the pair `fill` stored for it.
        self.word(PUBLISH_WORD_INDEX)
            .store(generation, Ordering::Release);
    }

    /// Give the claim back.
    fn release(&self) {
        // Release: pairs with the next writer's acquire in `take_claim`, carrying this publish's
        // count and copy to it. Without it the next writer may read a count older than this
        // publish's and fill the copy readers are using. Made relaxed, it fails the loom model of
        // two writers: the second reads the count as it was before the first publish, and both
        // are handed the same generation.
        self.word(CLAIM_WORD_INDEX)
            .store(CLAIM_FREE, Ordering::Release);
    }
}

// ================================================================================================
// The propose protocol: two words out, two words back, over one endpoint.
// ================================================================================================

/// Where the opcode sits in a request's first word: bits 63 to 56. The low 56 bits are reserved,
/// sent as zero, and the service refuses a request that sets any of them.
pub const OPERATION_SHIFT: u32 = 56;

/// **An operation of the propose protocol** (a proposer to the clock service), spoken over an
/// endpoint `CALL`: the opcode in the top byte of the request's first word.
///
/// Deliberately tiny, and deliberately **not** a way to set the clock. Everything that arrives here
/// is a request the service is free to refuse, which is what makes the endpoint safe to hand to a
/// network time client: a compromised one can lie inside [`policy`]'s bounds and can do nothing
/// else at all. A value this crate does not name survives [`operation`] and
/// [`Operation::decode`], so the service can answer it as unknown.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Operation(u8);

impl Operation {
    /// `CALL(request(Operation::PROPOSE), proposed_unix_nanoseconds)`. Ask the service to move the
    /// wall clock to `proposed_unix_nanoseconds`. Reply `r0` is a [`Status`] and `r1` is the
    /// wall-clock nanoseconds in force afterwards (0 when the state is unknown), so a proposer
    /// learns what happened without needing a read mapping.
    pub const PROPOSE: Self = Self(1);

    /// `CALL(request(Operation::STATE), 0)`. Ask what the clock knows. Reply `r0` is a [`State`]
    /// and `r1` the wall-clock nanoseconds now (0 when unknown). The second word is reserved and
    /// sent as zero.
    ///
    /// Redundant for anyone holding the page, and that is fine: a proposer is exactly the process
    /// that may hold the endpoint and no mapping, and it has to know whether the clock is unknown
    /// (in which case its proposal bootstraps) or already running (in which case a step applies).
    pub const STATE: Self = Self(2);

    /// The operation of a request's first word, refusing a word that sets any reserved bit.
    ///
    /// # Errors
    ///
    /// [`ReservedBitsSet`] when any of the low 56 bits is set. It carries those bits.
    pub const fn decode(request_word: u64) -> Result<Self, ReservedBitsSet> {
        let reserved_bits = request_word & ((1 << OPERATION_SHIFT) - 1);
        if reserved_bits != 0 {
            return Err(ReservedBitsSet { reserved_bits });
        }
        Ok(operation(request_word))
    }
}

impl From<u8> for Operation {
    fn from(opcode: u8) -> Self {
        Self(opcode)
    }
}

impl From<Operation> for u8 {
    fn from(operation: Operation) -> u8 {
        operation.0
    }
}

impl From<Operation> for u64 {
    fn from(operation: Operation) -> u64 {
        operation.0 as u64
    }
}

/// Build a request's first word: the opcode in the top byte, and the reserved bits zero.
///
/// # Examples
///
/// A proposer, which holds the endpoint and no mapping, builds the word:
///
/// ```
/// use clock_contract::{NANOSECONDS_PER_SECOND, Operation, operation, request};
///
/// let word = request(Operation::PROPOSE);
/// let proposed_unix_nanoseconds = 1_800_000_000 * NANOSECONDS_PER_SECOND;
/// // The endpoint call carries `word` and `proposed_unix_nanoseconds`; the service reads the word.
/// assert_eq!(Operation::decode(word), Ok(Operation::PROPOSE));
/// assert_eq!(operation(word), Operation::PROPOSE);
/// # let _ = proposed_unix_nanoseconds;
/// ```
pub const fn request(operation: Operation) -> u64 {
    (operation.0 as u64) << OPERATION_SHIFT
}

/// The opcode of a request word, whatever its reserved bits hold. [`Operation::decode`] is the
/// reader that refuses a set reserved bit.
pub const fn operation(word: u64) -> Operation {
    Operation((word >> OPERATION_SHIFT) as u8)
}

/// A request word set a reserved bit, which a service refuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct ReservedBitsSet {
    /// The reserved bits the word set, in their places.
    pub reserved_bits: u64,
}

impl core::fmt::Display for ReservedBitsSet {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            formatter,
            "the request word sets reserved bits {:#x}",
            self.reserved_bits
        )
    }
}

impl core::error::Error for ReservedBitsSet {}

/// The reply's first word for an [`Operation::PROPOSE`]. Every refusal here is a policy answer
/// rather than a failure. A value this crate does not name survives a read.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Status(u64);

impl Status {
    /// The proposal was applied. The clock is now [`State::SYNCHRONIZED`].
    pub const ACCEPTED: Self = Self(0);
    /// Outside the sanity window entirely: [`policy::is_plausible`] says no machine running
    /// this code is at that instant. A proposal of 1970, or of 2038, lands here.
    pub const REFUSED_IMPLAUSIBLE: Self = Self(1);
    /// Plausible in the absolute, but more than [`policy::MAXIMUM_STEP_FORWARD_NANOSECONDS`] ahead
    /// of what the clock already believes.
    pub const REFUSED_TOO_FAR_FORWARD: Self = Self(2);
    /// Plausible in the absolute, but more than [`policy::MAXIMUM_STEP_BACKWARD_NANOSECONDS`]
    /// behind what the clock already believes. The asymmetry with forward is deliberate; see
    /// [`policy`].
    pub const REFUSED_TOO_FAR_BACKWARD: Self = Self(3);
    /// The request was not one this contract defines.
    pub const BAD_REQUEST: Self = Self(4);
}

impl From<u64> for Status {
    fn from(word: u64) -> Self {
        Self(word)
    }
}

impl From<Status> for u64 {
    fn from(status: Status) -> u64 {
        status.0
    }
}

// ================================================================================================
// The policy: what the service does with a proposal, as a pure function.
// ================================================================================================

/// **The policy a proposal is judged by.**
///
/// It lives in the contract crate rather than inside the service for two reasons. It is the part
/// worth testing on the host in milliseconds, and it is the part a proposer needs in order to be a
/// well-behaved one: a network time client that can predict the answer can decline to ask rather
/// than hammering the endpoint with proposals that will be refused. Stating the bounds publicly
/// costs nothing, because the authority was never secrecy about the bounds; it is that the
/// proposer cannot write the page.
pub mod policy {
    use super::{State, Status};

    /// **The build-era floor: 2026-01-01T00:00:00Z.** No machine running this code existed before
    /// it, so any claimed time below this is wrong no matter who said it.
    ///
    /// It is the escape from the network-time chicken-and-egg (Transport Layer Security (TLS) needs
    /// a roughly correct clock, and a correct clock needs TLS), chosen here on purpose. It is a
    /// **floor on plausibility, not a claim of accuracy**: passing it means "not obviously a lie",
    /// never "trustworthy".
    pub const NOT_BEFORE_NANOSECONDS: u64 = 1_767_225_600 * super::NANOSECONDS_PER_SECOND;

    /// The ceiling: 2100-01-01T00:00:00Z. Far enough out to be uncontroversial and near enough to
    /// catch the classic attacks, which push the clock past a certificate's expiry rather than
    /// nudging it.
    pub const NOT_AFTER_NANOSECONDS: u64 = 4_102_444_800 * super::NANOSECONDS_PER_SECOND;

    /// How far forward one accepted proposal may move a clock that already knows the time: an hour.
    /// Enough to absorb a machine that has been asleep, or an RTC an hour out because somebody set
    /// it to local time; not enough to walk the clock past an expiry in one step.
    pub const MAXIMUM_STEP_FORWARD_NANOSECONDS: u64 = 3600 * super::NANOSECONDS_PER_SECOND;

    /// How far **backward** one accepted proposal may move a clock that already knows the time: one
    /// second.
    ///
    /// The asymmetry is the whole point and it is not timidity. Moving forward skips over instants
    /// nobody has observed yet; moving backward makes instants happen twice, which is what breaks
    /// log ordering, cache expiries, build stamps and anything that recorded a timestamp and
    /// assumed it would not be reissued. Unix reaches for `adjtime` slewing largely because of
    /// this, and here the same conservatism is one constant instead of a mechanism, because
    /// `Instant` is never affected by any of it.
    pub const MAXIMUM_STEP_BACKWARD_NANOSECONDS: u64 = super::NANOSECONDS_PER_SECOND;

    // The asymmetry is a decision, not an accident, so it is a build-time fact rather than
    // something a reader has to notice: anyone "tidying" the two constants into one fails to
    // compile rather than quietly making backwards steps as free as forwards ones.
    const _: () = assert!(
        MAXIMUM_STEP_BACKWARD_NANOSECONDS < MAXIMUM_STEP_FORWARD_NANOSECONDS,
        "moving the clock backwards must stay far tighter than moving it forwards",
    );

    /// Whether an absolute instant is one a machine running this code could be at. The sanity
    /// window, applied to an RTC reading as well as to a proposal: an RTC that fails this is an RTC
    /// the service refuses to believe, and the clock stays [`State::UNKNOWN`] rather than becoming
    /// confidently wrong.
    pub const fn is_plausible(unix_nanoseconds: u64) -> bool {
        unix_nanoseconds >= NOT_BEFORE_NANOSECONDS && unix_nanoseconds < NOT_AFTER_NANOSECONDS
    }

    /// **The decision.** `current_state` and `current_unix_nanoseconds` are what the clock believes
    /// now; `proposed_unix_nanoseconds` is what the proposer asked for. The answer is one of [`Status`]'s values.
    ///
    /// The bootstrap case is the interesting one: when the clock is [`State::UNKNOWN`] there is
    /// nothing to step *from*, so a plausible proposal is accepted outright. That is not a hole,
    /// because a machine that does not know the time has no belief for a step limit to protect;
    /// the sanity window is the only guard that means anything, and it is applied.
    ///
    /// # Examples
    ///
    /// A compromised time client can lie inside these bounds and do nothing else:
    ///
    /// ```
    /// use clock_contract::{NANOSECONDS_PER_SECOND, State, Status, policy};
    ///
    /// let now = 1_800_000_000 * NANOSECONDS_PER_SECOND;
    ///
    /// // A small correction, in either direction, is what a time client is for.
    /// assert_eq!(policy::decide(State::SYNCHRONIZED, now, now + NANOSECONDS_PER_SECOND / 2), Status::ACCEPTED);
    ///
    /// // Walking the clock past a certificate expiry in one step is the classic attack.
    /// assert_eq!(
    ///     policy::decide(State::SYNCHRONIZED, now, now + 2 * policy::MAXIMUM_STEP_FORWARD_NANOSECONDS),
    ///     Status::REFUSED_TOO_FAR_FORWARD,
    /// );
    ///
    /// // And the tighter half: a second forward is fine, a second and a half backward is not.
    /// assert_eq!(policy::decide(State::SYNCHRONIZED, now, now + 3 * NANOSECONDS_PER_SECOND / 2), Status::ACCEPTED);
    /// assert_eq!(
    ///     policy::decide(State::SYNCHRONIZED, now, now - 3 * NANOSECONDS_PER_SECOND / 2),
    ///     Status::REFUSED_TOO_FAR_BACKWARD,
    /// );
    ///
    /// // The bootstrap case: a machine that does not know the time has no belief for a step limit to
    /// // protect, so a plausible proposal is accepted outright. The sanity window still applies.
    /// assert_eq!(policy::decide(State::UNKNOWN, 0, now), Status::ACCEPTED);
    /// assert_eq!(policy::decide(State::UNKNOWN, 0, 0), Status::REFUSED_IMPLAUSIBLE);
    /// assert!(!policy::is_plausible(0)); // 1970 plus uptime is not a time this code can be running at
    /// ```
    pub const fn decide(
        current_state: State,
        current_unix_nanoseconds: u64,
        proposed_unix_nanoseconds: u64,
    ) -> Status {
        if !is_plausible(proposed_unix_nanoseconds) {
            return Status::REFUSED_IMPLAUSIBLE;
        }
        if !current_state.is_known() {
            return Status::ACCEPTED;
        }
        // At most one of the two is non-zero, so each limit sees only its own direction.
        let forward = proposed_unix_nanoseconds.saturating_sub(current_unix_nanoseconds);
        let backward = current_unix_nanoseconds.saturating_sub(proposed_unix_nanoseconds);
        if forward > MAXIMUM_STEP_FORWARD_NANOSECONDS {
            return Status::REFUSED_TOO_FAR_FORWARD;
        }
        if backward > MAXIMUM_STEP_BACKWARD_NANOSECONDS {
            return Status::REFUSED_TOO_FAR_BACKWARD;
        }
        Status::ACCEPTED
    }
}

// The Kani proofs, compiled only by `cargo kani`.
#[cfg(kani)]
mod verification;

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    /// `buffer` written as a mapped [`ClockWriter`] for the length of `f`, and the one place these
    /// tests argue `ClockWriter::new`'s contract. The page is lent to `f` by reference; a test that copied it
    /// out would break the argument, and none does.
    fn with_page<R>(buffer: &[AtomicU64; WORDS], f: impl FnOnce(&ClockWriter) -> R) -> R {
        // SAFETY: `buffer` is live, sized and aligned for the page by its type, and borrowed for
        // the whole call, so it outlives every use of the page inside `f`. Its words are atomics,
        // which may change through a shared reference, so the pointer allows the writes.
        f(&unsafe { ClockWriter::new(core::ptr::from_ref(buffer).cast_mut()) })
    }

    /// A time inside the sanity window, used as "now" by the policy tests.
    const NOW: u64 = 1_800_000_000 * NANOSECONDS_PER_SECOND; // 2027-01-15-ish

    #[test]
    fn the_sanity_window_rejects_the_two_lies_that_matter() {
        // 1970 is what a machine with no clock reports, and it is exactly what this crate exists
        // to stop being mistaken for an answer.
        assert!(!policy::is_plausible(0));
        // The far future is where a clock attack aims: past every certificate's expiry.
        assert!(!policy::is_plausible(policy::NOT_AFTER_NANOSECONDS));
        assert!(policy::is_plausible(NOW));
        // 2038, where a 32-bit `time_t` wraps, is deliberately INSIDE the window. It is a real
        // instant this machine may run at, and refusing it would be treating a C bug as a fact
        // about time. Asserted so a future tightening of the ceiling has to mean it.
        assert!(policy::is_plausible(2_147_483_647 * NANOSECONDS_PER_SECOND));
    }

    #[test]
    fn an_unknown_clock_accepts_any_plausible_proposal() {
        // The bootstrap: nothing to step from, so only the window applies.
        assert_eq!(
            policy::decide(State::UNKNOWN, 0, NOW),
            Status::ACCEPTED,
            "a machine that does not know the time has no belief a step limit could protect"
        );
        assert_eq!(
            policy::decide(State::UNKNOWN, 0, 0),
            Status::REFUSED_IMPLAUSIBLE,
            "but the window still applies, so 1970 is still refused"
        );
    }

    #[test]
    fn a_known_clock_is_stepped_only_within_the_bounds() {
        let known = State::REAL_TIME_CLOCK;
        for (delta, want) in [
            (0i64, Status::ACCEPTED),
            (
                policy::MAXIMUM_STEP_FORWARD_NANOSECONDS as i64,
                Status::ACCEPTED, // exactly the limit is inside it
            ),
            (
                policy::MAXIMUM_STEP_FORWARD_NANOSECONDS as i64 + 1,
                Status::REFUSED_TOO_FAR_FORWARD,
            ),
            (
                -(policy::MAXIMUM_STEP_BACKWARD_NANOSECONDS as i64),
                Status::ACCEPTED,
            ),
            (
                -(policy::MAXIMUM_STEP_BACKWARD_NANOSECONDS as i64) - 1,
                Status::REFUSED_TOO_FAR_BACKWARD,
            ),
        ] {
            let proposed = (NOW as i64 + delta) as u64;
            assert_eq!(
                policy::decide(known, NOW, proposed),
                want,
                "a step of {delta} ns from a known clock"
            );
        }
    }

    #[test]
    fn backwards_is_held_far_tighter_than_forwards() {
        let known = State::SYNCHRONIZED;
        let ten_minutes = 600 * NANOSECONDS_PER_SECOND;
        assert_eq!(
            policy::decide(known, NOW, NOW + ten_minutes),
            Status::ACCEPTED
        );
        assert_eq!(
            policy::decide(known, NOW, NOW - ten_minutes),
            Status::REFUSED_TOO_FAR_BACKWARD,
            "the same magnitude backwards makes instants happen twice, and is refused"
        );
    }

    #[test]
    fn the_offset_round_trips_through_the_wall_clock() {
        let monotonic = 42 * NANOSECONDS_PER_SECOND;
        let offset = offset_for(NOW, monotonic);
        assert_eq!(wall_nanoseconds(offset, monotonic), NOW);
        // And the property the whole design is for: the offset changes, the monotonic input does
        // not, and the two are independent by construction.
        let stepped = offset_for(NOW + 5 * NANOSECONDS_PER_SECOND, monotonic);
        assert_eq!(
            wall_nanoseconds(stepped, monotonic) - NOW,
            5 * NANOSECONDS_PER_SECOND
        );
        assert_eq!(monotonic, 42 * NANOSECONDS_PER_SECOND);
    }

    /// A zeroed frame is a frame nobody published to, and it must read as "unknown" rather than as
    /// "1970". This is the default-honest property, and it is the one a reader gets for free when a
    /// clock service failed to start at all.
    #[test]
    fn a_zeroed_page_reads_as_unknown() {
        let frame = [const { AtomicU64::new(0) }; WORDS];
        with_page(&frame, |page| {
            assert_eq!(
                page.read(),
                Reading {
                    state: State::UNKNOWN,
                    offset_nanoseconds: 0,
                    generation: 0,
                }
            );
            assert!(!page.read().state.is_known());
        });
    }

    /// A restarted writer calls `initialize` on a frame readers already map. The page must keep what
    /// it holds: the state, the offset and above all the generation, which a reader compares across
    /// time and which must never go backward.
    #[test]
    fn initializing_a_page_again_keeps_what_was_published() {
        let frame = [const { AtomicU64::new(0) }; WORDS];
        with_page(&frame, |page| {
            page.initialize();
            page.publish(State::REAL_TIME_CLOCK, 7);
            let second = page.publish(State::SYNCHRONIZED, 9);
            let before = page.read();
            assert_eq!(before.generation, second);
            let words: [u64; WORDS] = core::array::from_fn(|i| frame[i].load(Ordering::Relaxed));

            page.initialize();
            // The raw words first: the count, the claim and both copies, every one where it was.
            let after: [u64; WORDS] = core::array::from_fn(|i| frame[i].load(Ordering::Relaxed));
            assert_eq!(
                after, words,
                "a restart leaves every word of the page where it was"
            );
            assert_eq!(page.read(), before, "a restart leaves the page as it was");
            assert_eq!(
                page.publish(State::REAL_TIME_CLOCK, 11),
                second + 1,
                "and the count carries on from where it was"
            );
        });
    }

    /// A writer that stopped between taking the claim and giving it back leaves it held, and no
    /// later writer can publish past it. The restarted writer is the only one, so `initialize`
    /// gives the claim back and touches nothing else: the count and the copy readers use stay as
    /// they were, and the next publish overwrites the spare copy the stopped writer half filled.
    #[test]
    fn initializing_a_page_with_an_abandoned_claim_gives_it_back() {
        let frame = [const { AtomicU64::new(0) }; WORDS];
        with_page(&frame, |page| {
            page.initialize();
            let first = page.publish(State::REAL_TIME_CLOCK, 7);
            let before = page.read();
            // The stopped writer: it took the claim and filled the spare copy, and never flipped.
            assert!(page.take_claim());
            page.fill(State::SYNCHRONIZED, 9);

            page.initialize();
            assert_eq!(frame[CLAIM_WORD_INDEX].load(Ordering::Relaxed), CLAIM_FREE);
            assert_eq!(frame[PUBLISH_WORD_INDEX].load(Ordering::Relaxed), first);
            assert_eq!(
                page.read(),
                before,
                "the restart showed a reader the half-filled copy"
            );
            assert_eq!(page.publish(State::SYNCHRONIZED, 11), first + 1);
            assert_eq!(
                page.read(),
                Reading {
                    state: State::SYNCHRONIZED,
                    offset_nanoseconds: 11,
                    generation: first + 1,
                }
            );
        });
    }

    #[test]
    fn a_published_page_reads_back_and_counts_generations() {
        let frame = [const { AtomicU64::new(0) }; WORDS];
        with_page(&frame, |page| {
            page.initialize();
            assert_eq!(
                page.read().state,
                State::UNKNOWN,
                "init is honest, not 1970"
            );

            assert_eq!(page.publish(State::REAL_TIME_CLOCK, 7), 1);
            assert_eq!(
                page.read(),
                Reading {
                    state: State::REAL_TIME_CLOCK,
                    offset_nanoseconds: 7,
                    generation: 1,
                }
            );

            assert_eq!(page.publish(State::SYNCHRONIZED, 9), 2);
            assert_eq!(
                page.read().generation,
                2,
                "a reader can see the clock moved"
            );
        });
    }

    /// The page's whole reason for two copies, stated where a refactor will trip over it: a writer
    /// that stops anywhere inside a publish leaves the last publish readable, at once and whole. A
    /// single-threaded test can call `read` here because a reader no longer waits on anything.
    #[test]
    fn a_writer_stopped_inside_a_publish_leaves_the_last_publish_readable() {
        let frame = [const { AtomicU64::new(0) }; WORDS];
        with_page(&frame, |page| {
            page.initialize();
            page.publish(State::REAL_TIME_CLOCK, 7);
            let before = page.read();

            // A writer takes the claim and fills the other copy, then stops for good.
            page.claim();
            assert_eq!(page.fill(State::SYNCHRONIZED, 11), 2);
            assert_eq!(
                page.read_once(),
                Some(before),
                "a stopped writer must not make a reader retry, let alone wait"
            );
            assert!(
                !page.take_claim(),
                "and it still holds the claim against writers"
            );

            // The writer that resumes finishes the publish the way `publish` would.
            page.flip(2);
            page.release();
            assert_eq!(
                page.read(),
                Reading {
                    state: State::SYNCHRONIZED,
                    offset_nanoseconds: 11,
                    generation: 2,
                }
            );
        });
    }

    /// How long [`finishes_promptly`] waits. A publish or a read takes microseconds; this leaves a
    /// loaded machine room and stays under the mutation tool's own timeout.
    const WATCHDOG: std::time::Duration = std::time::Duration::from_secs(5);

    /// A page on a frame that lives for the rest of the test process, so threads can share it.
    fn leaked_page() -> ClockWriter {
        let frame: &'static [AtomicU64; WORDS] =
            Box::leak(Box::new([const { AtomicU64::new(0) }; WORDS]));
        // SAFETY: the frame is leaked, so it is live, sized and aligned for the page for the rest of
        // the process, which outlives every copy of the page.
        unsafe { ClockWriter::new(core::ptr::from_ref(frame).cast_mut()) }
    }

    /// Run `f` on its own thread and end the whole test process if it has not returned within
    /// [`WATCHDOG`]. The failure these tests look for is a publish or a read that spins for ever,
    /// and a hung test would only hold the suite open until the mutation tool's timeout, which
    /// reports a hang rather than a failure. Exiting turns the spin into a failing run, and it
    /// ends the other tests that spin with it.
    fn finishes_promptly<T: Send + 'static>(
        what: &str,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(f());
        });
        match finished.recv_timeout(WATCHDOG) {
            Ok(value) => value,
            Err(_) => {
                std::eprintln!("{what} did not finish within {WATCHDOG:?}; ending the test run");
                std::process::exit(1)
            }
        }
    }

    /// With no other writer, a publish takes and gives back the claim, and a read returns the
    /// last publish on its first look.
    #[test]
    fn a_publish_and_a_read_finish_with_no_other_writer() {
        let page = leaked_page();
        let (first, second) = finishes_promptly("two publishes and a read", move || {
            page.initialize();
            page.publish(State::REAL_TIME_CLOCK, 7);
            page.publish(State::SYNCHRONIZED, 11);
            (page.read_once(), page.read())
        });
        let want = Reading {
            state: State::SYNCHRONIZED,
            offset_nanoseconds: 11,
            generation: 2,
        };
        assert_eq!(first, Some(want), "a look with no publish running is whole");
        assert_eq!(second, want);
    }

    /// A publish waits while another writer holds the claim, and finishes once it is given back.
    #[test]
    fn a_publish_waits_for_a_claim_another_writer_holds() {
        let page = leaked_page();
        finishes_promptly("the first publish", move || {
            page.initialize();
            page.publish(State::REAL_TIME_CLOCK, 7);
        });
        assert!(page.take_claim(), "the first publish gave the claim back");
        let waiting = std::thread::spawn(move || page.publish(State::SYNCHRONIZED, 11));
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(
            page.read().generation,
            1,
            "a publish must not run while another writer holds the claim"
        );
        page.release();
        assert_eq!(
            finishes_promptly("the waiting publish", move || waiting.join().unwrap()),
            2
        );
        assert_eq!(page.read().generation, 2);
    }

    /// The frozen layout, word by word, as literals: a publish writes the copy the new count
    /// names and leaves the other copy holding the publish before it.
    #[test]
    fn the_layout_keeps_its_frozen_words() {
        let frame = [const { AtomicU64::new(0) }; WORDS];
        let words = || frame.each_ref().map(|w| w.load(Ordering::Relaxed));
        with_page(&frame, |page| {
            page.initialize();
            assert_eq!(words(), [MAGIC_WORD, 0, 0, 0, 0, 0, 0]);
            page.publish(State::REAL_TIME_CLOCK, 7);
            assert_eq!(words(), [MAGIC_WORD, 1, 0, 0, 0, 1, 7]);
            page.publish(State::SYNCHRONIZED, 9);
            assert_eq!(
                words(),
                [
                    MAGIC_WORD,
                    2,
                    0,
                    u64::from(State::SYNCHRONIZED),
                    9,
                    u64::from(State::REAL_TIME_CLOCK),
                    7
                ]
            );
        });
        assert_eq!(WORDS, 7);
        assert_eq!(MAGIC_WORD_INDEX, 0);
        assert_eq!(PUBLISH_WORD_INDEX, 1);
        assert_eq!(CLAIM_WORD_INDEX, 2);
        assert_eq!(STATE_WORD_INDEX, [3, 5]);
        assert_eq!(OFFSET_WORD_INDEX, [4, 6]);
    }

    #[test]
    fn the_default_reading_is_the_one_a_zeroed_page_gives() {
        let frame = [const { AtomicU64::new(0) }; WORDS];
        with_page(&frame, |page| assert_eq!(page.read(), Reading::default()));
        assert_eq!(Reading::default().since_unix_epoch(NOW), None);
    }

    #[test]
    fn a_known_reading_converts_to_a_duration_since_the_epoch() {
        for known in [State::REAL_TIME_CLOCK, State::SET, State::SYNCHRONIZED] {
            let reading = Reading {
                state: known,
                offset_nanoseconds: NOW,
                generation: 3,
            };
            assert_eq!(
                reading.since_unix_epoch(1_500),
                Some(core::time::Duration::from_nanos(NOW + 1_500))
            );
            // The sum saturates rather than wraps.
            let far = Reading {
                offset_nanoseconds: u64::MAX,
                ..reading
            };
            assert_eq!(
                far.since_unix_epoch(1),
                Some(core::time::Duration::from_nanos(u64::MAX))
            );
        }
    }

    /// The request word is a wire format shared with the clock service at runtime; `request` and
    /// `operation` must be inverses AND put the opcode in bits 63:56 exactly, because the service
    /// on the other side of the endpoint decodes with its own copy of the constant. The numbers
    /// are written out, so a renumbered operation fails here.
    #[test]
    fn the_request_word_is_the_wire_format_it_claims() {
        assert_eq!(request(Operation::PROPOSE), 1u64 << 56);
        assert_eq!(request(Operation::STATE), 2u64 << 56);
        assert_eq!(operation(request(Operation::STATE)), Operation::STATE);
        assert_eq!(operation(0), Operation::from(0));
        assert_eq!(operation(u64::MAX), Operation::from(0xff));
        assert_eq!(u64::from(Operation::from(0xff)), 0xff);
        assert_eq!(u8::from(Operation::PROPOSE), 1);
        assert_eq!(u8::from(Operation::STATE), 2);
    }

    /// A request word that sets a reserved bit is refused, and the error carries the bits; an
    /// unknown opcode is not this reader's refusal, so it survives for the service to answer.
    #[test]
    fn a_reserved_bit_is_refused_and_an_unknown_opcode_survives() {
        assert_eq!(
            Operation::decode(request(Operation::PROPOSE)),
            Ok(Operation::PROPOSE)
        );
        assert_eq!(Operation::decode(0xab << 56), Ok(Operation::from(0xab)));
        for bit in 0..OPERATION_SHIFT {
            let word = request(Operation::STATE) | 1 << bit;
            assert_eq!(
                Operation::decode(word),
                Err(ReservedBitsSet {
                    reserved_bits: 1 << bit
                })
            );
        }
        let refused = Operation::decode(0x30).unwrap_err();
        assert_eq!(
            refused.to_string(),
            "the request word sets reserved bits 0x30"
        );
    }

    /// The numbers each typed word carries on the wire and on the page, written out: a reader
    /// built against another value misreads it.
    #[test]
    fn every_named_word_has_its_frozen_number() {
        let states = [
            State::UNKNOWN,
            State::REAL_TIME_CLOCK,
            State::SET,
            State::SYNCHRONIZED,
        ];
        assert_eq!(states.map(u64::from), [0, 1, 2, 3]);
        assert_eq!(State::from(9), State::from(9));
        assert!(State::from(9).is_known());
        assert_eq!(State::default(), State::UNKNOWN);
        let statuses = [
            Status::ACCEPTED,
            Status::REFUSED_IMPLAUSIBLE,
            Status::REFUSED_TOO_FAR_FORWARD,
            Status::REFUSED_TOO_FAR_BACKWARD,
            Status::BAD_REQUEST,
        ];
        assert_eq!(statuses.map(u64::from), [0, 1, 2, 3, 4]);
        assert_eq!(u64::from(Status::from(7)), 7);
    }

    /// `try_publish` gives up while another writer holds the claim, leaves the page as it was,
    /// and publishes as `publish` does once the claim is free.
    #[test]
    fn try_publish_gives_up_only_while_the_claim_is_held() {
        let buffer = [const { AtomicU64::new(0) }; WORDS];
        with_page(&buffer, |page| {
            page.initialize();
            assert_eq!(page.try_publish(State::SET, 7), Some(1));
            buffer[CLAIM_WORD_INDEX].store(CLAIM_HELD, Ordering::Relaxed);
            assert_eq!(page.try_publish(State::SYNCHRONIZED, 9), None);
            assert_eq!(buffer[CLAIM_WORD_INDEX].load(Ordering::Relaxed), CLAIM_HELD);
            let expected = Reading {
                state: State::SET,
                offset_nanoseconds: 7,
                generation: 1,
            };
            assert_eq!(page.read(), expected);
            buffer[CLAIM_WORD_INDEX].store(CLAIM_FREE, Ordering::Relaxed);
            assert_eq!(page.try_publish(State::SYNCHRONIZED, 9), Some(2));
            assert_eq!(buffer[CLAIM_WORD_INDEX].load(Ordering::Relaxed), CLAIM_FREE);
            assert_eq!(page.read().state, State::SYNCHRONIZED);
        });
    }

    /// A reading of an unknown clock gives no wall time, whatever its offset; a known one gives
    /// the saturating sum.
    #[test]
    fn a_reading_gives_a_wall_time_only_when_the_clock_is_known() {
        let mut reading = Reading {
            offset_nanoseconds: NOW,
            ..Reading::default()
        };
        assert_eq!(reading.wall_nanoseconds(5), None);
        for state in [State::REAL_TIME_CLOCK, State::SET, State::SYNCHRONIZED] {
            reading.state = state;
            assert_eq!(reading.wall_nanoseconds(5), Some(NOW + 5));
            assert_eq!(reading.wall_nanoseconds(u64::MAX), Some(u64::MAX));
        }
    }

    /// The reply to `STATE` carries a state where a refusal carries its code, so no state may take
    /// a value from -4095 to -1 as a two's-complement word, the refusal codes' range.
    #[test]
    fn no_state_takes_a_refusal_code() {
        const FIRST_REFUSAL_CODE: u64 = -4095_i64 as u64;
        for state in [
            State::UNKNOWN,
            State::REAL_TIME_CLOCK,
            State::SET,
            State::SYNCHRONIZED,
        ] {
            assert!(
                u64::from(state) < FIRST_REFUSAL_CODE,
                "{state:?} is a refusal code"
            );
        }
    }

    /// The frozen identity, written out as literals. A reader built against another value reads
    /// the page as no clock page at all, so a change here is a new version of the interface, never
    /// an edit: a layout break bumps [`VERSION`] and the magic's digits together, and this test
    /// with them, and the id never changes.
    #[test]
    fn the_identity_is_the_one_readers_were_built_against() {
        assert_eq!(MAGIC, *b"CLOCKv01");
        assert_eq!(MAGIC_WORD.to_ne_bytes(), *b"CLOCKv01");
        assert_eq!(VERSION, 1 << 16);
        assert_eq!(INTERFACE_ID, 8);
    }

    /// The plausibility window's endpoints are seconds times a billion, and the multiplication is
    /// exactly the kind of arithmetic a mutant can quietly break (a `/` there made the floor
    /// microscopic, and every implausible proposal became plausible). Pin the products.
    #[test]
    // Asserting on constants is this test's entire purpose: the constant is the thing a mutant
    // rewrites, and the assertion is what notices.
    #[allow(clippy::assertions_on_constants)]
    fn the_sanity_window_is_where_it_says() {
        assert_eq!(policy::NOT_BEFORE_NANOSECONDS, 1_767_225_600_000_000_000);
        assert_eq!(policy::NOT_AFTER_NANOSECONDS, 4_102_444_800_000_000_000);
        assert!(policy::NOT_BEFORE_NANOSECONDS < policy::NOT_AFTER_NANOSECONDS);
    }
}

// ================================================================================================
// The clock page under loom: every interleaving, and every reordering C11 permits.
// ================================================================================================
#[cfg(all(test, loom))]
mod interleavings {
    //! **The clock page is a sharp weak-memory target.** It is a hand-rolled lock-free protocol
    //! whose reader and writers run in *different address spaces*, with no lock available between
    //! them, and its own documentation says the memory ordering is the point rather than
    //! decoration. On x86 a sloppy version passes forever; on the aarch64 and riscv64 this project
    //! targets it does not.
    //!
    //! The models hold three claims: a reader never returns a torn pair (two harnesses, one of
    //! them across two publishes), a stopped writer never makes a reader wait, and two writers
    //! never interleave.
    //!
    //! Each ordering on the page was weakened in turn and the run repeated: every one fails some
    //! harness except the relaxed release of the claim, which loom passes. That one rests on the
    //! argument at `release`.
    //!
    //! Run with `RUSTFLAGS="--cfg loom" cargo test --release`.

    use loom::thread;

    use super::*;

    /// What a frame holds before `initialize`: whatever its last owner left there, which is
    /// neither the magic nor any state a reader accepts.
    const LEFTOVER: u64 = 0xA5A5_A5A5_A5A5_A5A5;

    /// A clock page backed by loom atomics rather than by a mapped frame.
    ///
    /// The crate's own `ClockPage` is a raw pointer into a shared page, which is exactly right for
    /// something two address spaces map and exactly wrong for a model checker, whose atomics carry
    /// per-execution state and cannot be conjured from an address. Leaking a real array of loom
    /// atomics and pointing the ordinary `ClockWriter` at it means **the algorithm under test is the
    /// algorithm that ships**: `read`, `publish` and `initialize` are not reimplemented here, only
    /// the addressing is. The leak is per model execution and is seven words wide.
    ///
    /// Every word starts as [`LEFTOVER`], not zero. A zeroed copy reads as `UNKNOWN` with offset
    /// zero, which is also what `initialize` writes, so on a zeroed frame a reader that got past
    /// the magic too early would read a plausible page and no harness could tell.
    fn page() -> ClockWriter {
        let words: &'static [AtomicU64; WORDS] =
            Box::leak(Box::new(core::array::from_fn(|_| AtomicU64::new(LEFTOVER))));
        // SAFETY: `ClockWriter::new` wants a mapped, 8-byte-aligned frame of at least `WORDS` words
        // that stays mapped for the value's life. A leaked array of exactly `WORDS` atomics is all
        // three: it is aligned by the type, it is never freed, and `word()` indexes it with the
        // same pointer arithmetic it would use on a frame.
        unsafe { ClockWriter::new(core::ptr::from_ref(words).cast_mut()) }
    }

    /// Runs `read` on a thread of its own, and hands back its handle.
    ///
    /// The reader never stores and never spins, so on the model's main thread it finishes before
    /// a spawned writer has a pending operation, and loom's partial-order reduction then sees no
    /// race to explore: a harness written that way ran once. A reader on its own thread is
    /// pending beside the writer, so every interleaving of the two is explored. Making the flip a
    /// relaxed store is caught this way and was missed the other way.
    fn spawn_reader<T: 'static>(
        page: ClockWriter,
        read: impl FnOnce(ClockWriter) -> T + 'static,
    ) -> thread::JoinHandle<T> {
        thread::spawn(move || read(page))
    }

    /// Non-vacuity, across executions rather than within one. A model checker explores every
    /// interleaving, and a harness whose interesting branch no execution reaches passes while
    /// checking nothing; each harness marks the branches it expects and asserts, after the model
    /// ends, that some execution reached each one.
    struct Reached(core::sync::atomic::AtomicBool);
    impl Reached {
        const fn new() -> Self {
            Self(core::sync::atomic::AtomicBool::new(false))
        }
        fn mark(&self) {
            self.0.store(true, core::sync::atomic::Ordering::Relaxed);
        }
        fn assert(&self, what: &str) {
            assert!(
                self.0.load(core::sync::atomic::Ordering::Relaxed),
                "vacuous harness: no execution ever reached {what}, so nothing was checked"
            );
        }
    }

    /// **A restarted writer's `initialize` is invisible to a reader.** The page already holds a
    /// publish and readers already map it; the writer starts again and initializes the same frame
    /// while a reader reads. Every reading is the publish, whole, and never the unknown state a
    /// fresh stamp would show.
    #[test]
    fn a_restarted_initialize_never_shows_a_reader_a_reset_page() {
        loom::model(|| {
            let page = page();
            page.initialize();
            page.publish(State::REAL_TIME_CLOCK, 1_000);

            let restarted = {
                let p = page;
                thread::spawn(move || p.initialize())
            };

            let r = page.read();
            assert_eq!(
                (r.state, r.offset_nanoseconds, r.generation),
                (State::REAL_TIME_CLOCK, 1_000, 1),
                "a reader saw the page reset by a restart"
            );

            restarted.join().unwrap();
        });
    }

    /// **A claim a restart gives back carries the stopped writer's publish to the next writer.**
    ///
    /// One thread is the writer and its restart, in program order, which stands for what the
    /// caller of `initialize` is trusted to know: the old writer stopped before the restart. It
    /// publishes and stops before giving the claim back, then initializes the page again. Another
    /// writer publishes meanwhile. Whichever order the two take, they are handed generations 2 and
    /// 3, and the page ends at 3. Making `initialize`'s store of the free claim relaxed fails this:
    /// the second writer reads the count from before the stopped publish and is handed 2 as well.
    #[test]
    fn a_claim_a_restart_gives_back_carries_the_last_publish() {
        static RESTART_FIRST: Reached = Reached::new();

        loom::model(|| {
            let page = page();
            page.initialize();
            page.publish(State::REAL_TIME_CLOCK, 1_000);

            let restarted = {
                let p = page;
                thread::spawn(move || {
                    p.claim();
                    let generation = p.fill(State::SYNCHRONIZED, 2_000);
                    p.flip(generation);
                    // Stopped here, holding the claim; the restart gives it back.
                    p.initialize();
                    generation
                })
            };
            let other = {
                let p = page;
                thread::spawn(move || p.publish(State::REAL_TIME_CLOCK, 3_000))
            };

            let stopped = restarted.join().unwrap();
            let later = other.join().unwrap();
            assert_ne!(
                stopped, later,
                "two publishes were handed the same generation"
            );
            if later > stopped {
                RESTART_FIRST.mark();
            }
            assert_eq!(page.read().generation, 3, "the page did not advance twice");
        });

        RESTART_FIRST.assert("the other writer publishing after the restart");
    }

    /// **A reader never sees half a publish.**
    ///
    /// The state and the offset are a matched pair (a state of `SYNCHRONIZED` with the offset from
    /// before the sync is a wrong wall clock, not a crash, which is the worst kind of bug to leave
    /// possible). A reader that races a publish gets the publish before it or the publish itself,
    /// never a blend.
    #[test]
    fn a_reader_never_sees_half_a_publish() {
        static SAW_THE_OLD: Reached = Reached::new();
        static SAW_THE_NEW: Reached = Reached::new();

        loom::model(|| {
            let page = page();
            page.initialize();
            page.publish(State::REAL_TIME_CLOCK, 1_000);

            let writer = {
                let p = page;
                thread::spawn(move || p.publish(State::SYNCHRONIZED, 2_000))
            };

            let r = spawn_reader(page, |p| p.read()).join().unwrap();
            match (r.state, r.offset_nanoseconds) {
                (State::REAL_TIME_CLOCK, 1_000) => SAW_THE_OLD.mark(),
                (State::SYNCHRONIZED, 2_000) => SAW_THE_NEW.mark(),
                other => panic!("a torn reading: {other:?} is neither publish"),
            }

            writer.join().unwrap();
        });

        SAW_THE_OLD.assert("an execution where the reader gets in before the publish");
        SAW_THE_NEW.assert("an execution where the reader gets in after the publish");
    }

    /// **A reader that sleeps across two publishes never returns a torn pair.**
    ///
    /// The second of two publishes rewrites the copy a slow reader is reading, so this is the case
    /// the two copies alone cannot protect: only the full publish count can. The reader here is
    /// `read`'s own loop over `read_once`, unrolled so the harness can mark that a retry happened.
    /// Removing the writer's release fence in `fill`, or the reader's acquire fence in
    /// `read_once`, fails this harness.
    #[test]
    fn a_reader_across_two_publishes_never_returns_a_torn_pair() {
        static RETRIED: Reached = Reached::new();
        static SAW_THE_LAST: Reached = Reached::new();

        loom::model(|| {
            let page = page();
            page.initialize();
            page.publish(State::REAL_TIME_CLOCK, 1_000);

            let writer = {
                let p = page;
                thread::spawn(move || {
                    p.publish(State::SYNCHRONIZED, 2_000);
                    p.publish(State::SET, 3_000);
                })
            };

            let r = spawn_reader(page, |p| {
                loop {
                    match p.read_once() {
                        Some(r) => break r,
                        None => RETRIED.mark(),
                    }
                }
            })
            .join()
            .unwrap();
            match (r.state, r.offset_nanoseconds, r.generation) {
                (State::REAL_TIME_CLOCK, 1_000, 1) | (State::SYNCHRONIZED, 2_000, 2) => {}
                (State::SET, 3_000, 3) => SAW_THE_LAST.mark(),
                other => panic!("a torn reading across two publishes: {other:?}"),
            }

            writer.join().unwrap();
        });

        RETRIED.assert("an execution where a publish finished during a read");
        SAW_THE_LAST.assert("an execution where the reader gets in after both publishes");
    }

    /// **The generation is what a reader compares, so it must count publishes and not retries.**
    ///
    /// `Reading::generation` exists so a log or an expiring cache can ask "did the clock step under
    /// me" without comparing timestamps and guessing. That makes it a value the reader depends on,
    /// not a diagnostic, and it is the same publish count that names the copy and checks the read.
    #[test]
    fn the_generation_a_reader_sees_matches_the_pair_it_read() {
        loom::model(|| {
            let page = page();
            page.initialize();

            let writer = {
                let p = page;
                thread::spawn(move || p.publish(State::REAL_TIME_CLOCK, 1_000))
            };

            let r = spawn_reader(page, |p| p.read()).join().unwrap();
            // Generation 0 is the initialized page nobody has published to; 1 is the one publish.
            let expected = if r.state == State::UNKNOWN { 0 } else { 1 };
            assert_eq!(
                r.generation, expected,
                "the generation disagrees with the reading it came with: {r:?}"
            );

            writer.join().unwrap();
        });
    }

    /// **Two writers serialize rather than corrupt.**
    ///
    /// Several processes may hold a read/write mapping, so writers take a claim word with a
    /// compare-exchange before they touch the count or a copy. Two writers that both read the same
    /// count would fill the same copy and publish the same generation; "would corrupt silently" is
    /// a claim about interleavings, which only a model checker can check.
    #[test]
    fn two_writers_serialize_rather_than_corrupt_the_page() {
        static BOTH_LANDED: Reached = Reached::new();

        loom::model(|| {
            let page = page();
            page.initialize();

            let first = {
                let p = page;
                thread::spawn(move || p.publish(State::REAL_TIME_CLOCK, 1_000))
            };
            let second = {
                let p = page;
                thread::spawn(move || p.publish(State::SYNCHRONIZED, 2_000))
            };

            let g1 = first.join().unwrap();
            let g2 = second.join().unwrap();
            assert_ne!(g1, g2, "two publishes were handed the same generation");

            let r = page.read();
            assert_eq!(
                r.generation, 2,
                "two publishes did not advance the page twice"
            );
            let last = if g1 == 2 {
                (State::REAL_TIME_CLOCK, 1_000)
            } else {
                (State::SYNCHRONIZED, 2_000)
            };
            assert_eq!(
                (r.state, r.offset_nanoseconds),
                last,
                "the page does not hold the pair of the writer that published last: {r:?}"
            );
            assert!(
                page.take_claim(),
                "the claim was left held after both writers finished"
            );
            BOTH_LANDED.mark();
        });

        BOTH_LANDED.assert("any execution at all");
    }

    /// **A stopped writer never makes a reader wait.**
    ///
    /// The writer stops for good at each point inside a publish: holding the claim, after filling
    /// the spare copy, and after the flip but before it gives the claim back. While it holds the
    /// claim and has not flipped, a reader's very first attempt succeeds and returns the last
    /// publish. Once it has flipped, the reader may retry once, because a publish finished, and
    /// then reads one publish or the other whole. In every case the claim stays held, so the
    /// stopped writer blocks later writers and nobody else.
    #[test]
    fn a_stopped_writer_never_makes_a_reader_wait() {
        #[derive(Clone, Copy, PartialEq)]
        enum StopsAfter {
            Claiming,
            Filling,
            Flipping,
        }
        static SAW_THE_NEW: Reached = Reached::new();

        for stops_after in [
            StopsAfter::Claiming,
            StopsAfter::Filling,
            StopsAfter::Flipping,
        ] {
            loom::model(move || {
                let page = page();
                page.initialize();
                page.publish(State::REAL_TIME_CLOCK, 1_000);
                let before = page.read();

                let writer = {
                    let p = page;
                    thread::spawn(move || {
                        p.claim();
                        if stops_after == StopsAfter::Claiming {
                            return;
                        }
                        let generation = p.fill(State::SYNCHRONIZED, 2_000);
                        if stops_after == StopsAfter::Filling {
                            return;
                        }
                        p.flip(generation);
                        // And the writer stops here, the claim never given back.
                    })
                };

                if stops_after == StopsAfter::Flipping {
                    let r = spawn_reader(page, |p| p.read()).join().unwrap();
                    match (r.state, r.offset_nanoseconds, r.generation) {
                        (State::REAL_TIME_CLOCK, 1_000, 1) => {}
                        (State::SYNCHRONIZED, 2_000, 2) => SAW_THE_NEW.mark(),
                        other => panic!("a torn reading beside a stopped writer: {other:?}"),
                    }
                } else {
                    assert_eq!(
                        spawn_reader(page, |p| p.read_once()).join().unwrap(),
                        Some(before),
                        "a writer that never flipped made a reader retry"
                    );
                }

                writer.join().unwrap();
                assert!(
                    !page.take_claim(),
                    "a later writer took the claim a stopped writer still holds"
                );
            });
        }

        SAW_THE_NEW.assert("an execution where the reader gets in after the stopped writer's flip");
    }

    /// **A page is recognizable only once it is whole.**
    ///
    /// `initialize` writes the magic last, with a release, precisely so a reader racing the first
    /// publish sees either a page it does not recognize (and reports `UNKNOWN`, which is the truth
    /// about a frame nobody has published to) or a fully initialized one. Never a recognized page
    /// with garbage in it. The release is the whole mechanism, and this harness checks it.
    #[test]
    fn a_racing_reader_sees_an_unrecognized_page_or_a_whole_one() {
        static SAW_UNRECOGNIZED: Reached = Reached::new();
        static SAW_INITIALIZED: Reached = Reached::new();

        loom::model(|| {
            let page = page();

            let writer = {
                let p = page;
                thread::spawn(move || {
                    p.initialize();
                    p.publish(State::REAL_TIME_CLOCK, 1_000);
                })
            };

            let r = spawn_reader(page, |p| p.read()).join().unwrap();
            match (r.state, r.offset_nanoseconds) {
                (State::UNKNOWN, 0) => SAW_UNRECOGNIZED.mark(),
                (State::REAL_TIME_CLOCK, 1_000) => SAW_INITIALIZED.mark(),
                other => panic!("a reader saw a recognized page with garbage in it: {other:?}"),
            }

            writer.join().unwrap();
        });

        SAW_UNRECOGNIZED.assert("an execution where the reader arrives before the magic lands");
        SAW_INITIALIZED.assert("an execution where the reader arrives after the publish");
    }
}
