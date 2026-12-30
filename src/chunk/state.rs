//! Chunk stream state/registry
//!
//! Mirrors `src/chunk/chunk_state.h` and `src/chunk/chunk_state.c`.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::buffer::Buffer;
use crate::message::control::MAX_PEER_CHUNK_SIZE;
use crate::types::ErrorCode;
use crate::types::Result;

/// Default chunk size per RTMP spec
pub const DEFAULT_CHUNK_SIZE: u32 = 128;
/// Upper bound on distinct chunk streams
pub const MAX_CHUNK_STREAMS: usize = 4096;
/// Max reassembly bytes per connection
pub const MAX_REASSEMBLY_BYTES_PER_CONN: usize = 32 * 1024 * 1024;
/// Default cap on a single RTMP message body (24-bit length field allows 16 MiB).
pub const DEFAULT_MAX_MSG_LENGTH: u32 = 4 * 1024 * 1024;

/// Hard ceiling of the RTMP chunk message-length field (`hton24` / `msg_length`).
pub const RTMP_WIRE_MAX_MSG_LENGTH: u32 = 0x00FF_FFFF;
/// Default cap on concurrently active chunk-stream ids per connection.
pub const DEFAULT_MAX_ACTIVE_CSIDS: usize = 256;

/// Per-chunk-stream state.
///
/// One of these exists per active chunk stream id (CSID) on a connection. It
/// records the last message header seen on the CSID, the peer's current chunk
/// size, and the partial body being reassembled.
///
/// # Examples
///
/// ```
/// use librtmp2::chunk::state::{ChunkStream, DEFAULT_CHUNK_SIZE};
///
/// let cs = ChunkStream::default();
/// // A fresh stream has no message header yet and the default chunk size.
/// assert!(!cs.has_message_header);
/// assert_eq!(cs.chunk_size, DEFAULT_CHUNK_SIZE);
/// assert_eq!(cs.reassembly_bytes_read, 0);
/// ```
#[derive(Debug)]
pub struct ChunkStream {
    /// Chunk stream id this state belongs to.
    pub csid: u32,
    /// peer's chunk size (SetChunkSize)
    pub chunk_size: u32,
    /// At least one fmt=0/1 header has been received on this CSID. Needed to
    /// tell "no prior header" apart from "the previous message legitimately
    /// had length 0", which both leave `type0_msg_length == 0`.
    pub has_message_header: bool,
    /// running timestamp for this chunk stream
    pub type0_timestamp: u32,
    /// Declared body length of the message currently being reassembled.
    pub type0_msg_length: u32,
    /// RTMP message type id from the last fmt-0 header.
    pub type0_msg_type_id: u8,
    /// Message stream id from the last fmt-0 header.
    pub type0_msg_stream_id: u32,
    /// current message uses extended timestamps
    pub type0_ext_ts: bool,
    /// The most recent timestamp delta applied on this CSID, or the absolute
    /// timestamp of the last fmt=0 message (which a following fmt=3 chunk
    /// repeats as its delta per RTMP spec 5.3.1.2.4). A new message that
    /// starts with fmt=3 (reusing the prior header entirely) implicitly
    /// repeats this same value per RTMP spec 5.3.1.2.4.
    pub last_delta: u32,
    /// bytes read so far for current message
    pub reassembly_bytes_read: u32,
    /// buffer for reassembling partial messages
    pub reassembly_buf: Buffer,
    /// Scratch space reused for each continuation chunk read on this CSID.
    pub(crate) chunk_read_scratch: Vec<u8>,
    /// Last completed payload on this CSID. Raw [`crate::chunk::reader::chunk_read`]
    /// callers receive a pointer into this slot, so it stays valid until the next
    /// completed message on this CSID, a stream/registry reset, or
    /// [`crate::chunk::reader::chunk_read_owned`] takes ownership. Its length is
    /// charged to the registry's reassembly budget while retained; callers should
    /// release it via [`ChunkRegistry::reset_stream`] or `chunk_read_owned`
    /// rather than clearing this field directly.
    pub last_payload: Vec<u8>,
    /// Shared registry budget counter used by [`Self::reset`] to release a
    /// retained payload's charge. `None` for standalone streams.
    reassembly_accounting: Option<Arc<AtomicUsize>>,
    /// A message is currently being reassembled on this CSID.
    ///
    /// Transitions MUST go through `ChunkRegistry::set_stream_reassembling`
    /// (all in-crate paths do): the registry caches an O(1) count of streams
    /// with this flag set to enforce the active-CSID cap, so writing the
    /// field directly desyncs that count.
    pub reassembling: bool,
    /// Whether this slot is currently allocated in the registry.
    pub in_use: bool,
}

impl Default for ChunkStream {
    fn default() -> Self {
        Self {
            csid: 0,
            chunk_size: DEFAULT_CHUNK_SIZE,
            has_message_header: false,
            type0_timestamp: 0,
            type0_msg_length: 0,
            type0_msg_type_id: 0,
            type0_msg_stream_id: 0,
            type0_ext_ts: false,
            last_delta: 0,
            reassembly_bytes_read: 0,
            // Allocated lazily: a peer can open thousands of chunk-stream ids
            // on one connection, and an eager per-CSID buffer would pin
            // BUFFER_INITIAL_SIZE bytes each -- memory that neither
            // `max_active_csids` (which only counts streams with a message in
            // flight) nor `max_reassembly_bytes` (which only counts the bytes
            // actually written) accounts for. A dormant CSID now holds no
            // reassembly buffer at all.
            reassembly_buf: Buffer::with_capacity(0),
            chunk_read_scratch: Vec::new(),
            last_payload: Vec::new(),
            reassembly_accounting: None,
            reassembling: false,
            in_use: false,
        }
    }
}

impl ChunkStream {
    /// Reset stream state and release retained payload/reassembly allocations.

    /// # Examples
    ///
    /// ```
    /// use librtmp2::chunk::state::{ChunkRegistry, DEFAULT_CHUNK_SIZE};
    ///
    /// let mut reg = ChunkRegistry::new();
    /// reg.init();
    /// let cs = reg.get_or_create(4).unwrap();
    /// cs.chunk_size = 4096;
    /// cs.has_message_header = true;
    ///
    /// // `reset` clears per-stream state and restores the default chunk size.
    /// cs.reset(DEFAULT_CHUNK_SIZE);
    /// assert!(!cs.has_message_header);
    /// assert_eq!(cs.chunk_size, DEFAULT_CHUNK_SIZE);
    /// assert_eq!(cs.reassembly_bytes_read, 0);
    /// ```
    pub fn reset(&mut self, default_chunk_size: u32) {
        self.has_message_header = false;
        self.type0_timestamp = 0;
        self.type0_msg_length = 0;
        self.type0_msg_type_id = 0;
        self.type0_msg_stream_id = 0;
        self.type0_ext_ts = false;
        self.last_delta = 0;
        self.reassembly_bytes_read = 0;
        // Release the stream's active reassembly and retained payload charges
        // before dropping them, including when a caller invokes this stream
        // reset directly on a registry slot.
        if let Some(accounting) = &self.reassembly_accounting {
            let reassembly = self.reassembly_buf.available();
            let retained = self.last_payload.len();
            let released = reassembly.saturating_add(retained);
            if released > 0 {
                let used = accounting.load(Ordering::Relaxed);
                accounting.store(used.saturating_sub(released), Ordering::Relaxed);
            }
        }
        // Discard the partial reassembly *and* free its allocation: a stream
        // that goes dormant must not keep a preallocated buffer alive.
        drop(self.reassembly_buf.take());
        self.chunk_read_scratch.clear();
        self.chunk_read_scratch.shrink_to_fit();
        self.last_payload.clear();
        self.last_payload.shrink_to_fit();
        self.reassembling = false;
        self.chunk_size = default_chunk_size;
    }
}

/// Per-connection chunk-stream registry.

/// # Examples
///
/// ```
/// use librtmp2::chunk::state::ChunkRegistry;
///
/// let mut reg = ChunkRegistry::new();
/// reg.init();
///
/// // One entry per active CSID, created on demand.
/// reg.get_or_create(4).unwrap();
/// reg.get_or_create(6).unwrap();
/// assert!(reg.get(4).is_some());
/// assert!(reg.get(5).is_none());
/// ```
#[derive(Debug)]
pub struct ChunkRegistry {
    /// Per-connection chunk streams.
    ///
    /// Each entry's `reassembling` flag participates in the registry's O(1)
    /// active-reassembling accounting and MUST only be toggled through
    /// `ChunkRegistry::set_stream_reassembling`; writing it directly (e.g.
    /// through this vec) desyncs the active-CSID cap count.
    pub streams: Vec<ChunkStream>,
    /// O(1) lookup from CSID to `streams` index.
    csid_index: HashMap<u32, usize>,
    /// Running total of active `reassembly_buf` bytes plus retained
    /// `last_payload` bytes across all CSIDs. Shared with each stream so a
    /// direct [`ChunkStream::reset`] can release its retained payload charge.
    reassembly_bytes_in_use: Arc<AtomicUsize>,
    /// Number of streams currently reassembling an incomplete message.
    reassembling_count: usize,
    /// Chunk size applied to new streams
    pub default_chunk_size: u32,
    /// Reject message bodies larger than this (bytes).
    pub max_msg_length: u32,
    /// Reject opening more than this many CSIDs at once on one connection.
    pub max_active_csids: usize,
    /// Max reassembly bytes for this connection's chunk streams.
    pub max_reassembly_bytes: usize,
    /// Set once [`ChunkRegistry::init`] has applied the limits above.
    pub initialized: bool,
}

impl Default for ChunkRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ChunkRegistry {
    /// Create a new chunk registry.

    /// # Examples
    ///
    /// ```
    /// use librtmp2::chunk::state::{ChunkRegistry, DEFAULT_CHUNK_SIZE};
    ///
    /// let reg = ChunkRegistry::new();
    /// assert_eq!(reg.default_chunk_size, DEFAULT_CHUNK_SIZE);
    /// assert!(reg.get(4).is_none());
    /// ```
    pub fn new() -> Self {
        Self {
            streams: Vec::new(),
            csid_index: HashMap::new(),
            reassembly_bytes_in_use: Arc::new(AtomicUsize::new(0)),
            reassembling_count: 0,
            default_chunk_size: DEFAULT_CHUNK_SIZE,
            max_msg_length: DEFAULT_MAX_MSG_LENGTH,
            max_active_csids: DEFAULT_MAX_ACTIVE_CSIDS,
            max_reassembly_bytes: MAX_REASSEMBLY_BYTES_PER_CONN,
            initialized: true,
        }
    }

    /// Initialize the registry, discarding any state from a previous session.

    /// # Examples
    ///
    /// ```
    /// use librtmp2::chunk::state::{ChunkRegistry, DEFAULT_CHUNK_SIZE};
    ///
    /// let mut reg = ChunkRegistry::new();
    /// reg.get_or_create(4).unwrap();
    /// reg.get_or_create(4).unwrap().chunk_size = 4096;
    ///
    /// // A new session must not inherit the previous peer's chunk size.
    /// reg.init();
    /// assert!(reg.get(4).is_none());
    /// assert_eq!(reg.default_chunk_size, DEFAULT_CHUNK_SIZE);
    /// assert!(reg.initialized);
    /// ```
    pub fn init(&mut self) {
        // The C API's `lrtmp2_chunk_registry_init()` frees every chunk stream
        // and its reassembly buffer. Keeping them here would let a new peer's
        // fmt=2/3 header inherit the previous session's type/length/stream id
        // and would keep the old per-CSID chunk size.
        self.destroy();
        self.initialized = true;
        self.default_chunk_size = DEFAULT_CHUNK_SIZE;
    }

    /// Get or create a chunk stream for the given csid.

    /// # Examples
    ///
    /// ```
    /// use librtmp2::chunk::state::ChunkRegistry;
    ///
    /// let mut reg = ChunkRegistry::new();
    /// reg.init();
    ///
    /// let cs = reg.get_or_create(4).unwrap();
    /// assert_eq!(cs.csid, 4);
    /// assert!(!cs.has_message_header);
    /// ```
    pub fn get_or_create(&mut self, csid: u32) -> Result<&mut ChunkStream> {
        let idx = self.get_or_create_index(csid)?;
        Ok(&mut self.streams[idx])
    }

    /// Like [`Self::get_or_create`], but returns the slot index to avoid
    /// overlapping borrows when updating registry-wide reassembly accounting.
    pub(crate) fn get_or_create_index(&mut self, csid: u32) -> Result<usize> {
        if let Some(&idx) = self.csid_index.get(&csid) {
            let stream = &self.streams[idx];
            if stream.in_use && stream.csid == csid {
                // Reactivating a dormant CSID with a new message counts
                // against the concurrent cap exactly like opening a new one;
                // otherwise a peer could register many CSIDs with completed
                // messages and then start an incomplete message on each.
                if !stream.reassembling && self.active_reassembling() >= self.max_active_csids {
                    return Err(ErrorCode::Chunk);
                }
                return Ok(idx);
            }
        }

        // Dormant CSIDs (registered, but with no message in flight) must not
        // count against the cap: `in_use` is never cleared, so counting it
        // would turn `max_active_csids` into a lifetime cap.
        let active = self.active_reassembling();
        if active >= self.max_active_csids {
            return Err(ErrorCode::Chunk);
        }

        // Stream slots are never recycled (`in_use` is never cleared), so the
        // table only grows; it is bounded by MAX_CHUNK_STREAMS.
        if self.streams.len() >= MAX_CHUNK_STREAMS {
            return Err(ErrorCode::Chunk);
        }

        let mut stream = ChunkStream::default();
        stream.csid = csid;
        stream.in_use = true;
        stream.chunk_size = self.default_chunk_size;
        stream.reassembly_accounting = Some(Arc::clone(&self.reassembly_bytes_in_use));
        let idx = self.streams.len();
        self.streams.push(stream);
        self.csid_index.insert(csid, idx);
        Ok(idx)
    }

    /// Get a chunk stream by csid (returns None if not found).

    /// # Examples
    ///
    /// ```
    /// use librtmp2::chunk::state::ChunkRegistry;
    ///
    /// let mut reg = ChunkRegistry::new();
    /// reg.init();
    /// assert!(reg.get(4).is_none());
    ///
    /// reg.get_or_create(4).unwrap();
    /// assert_eq!(reg.get(4).map(|cs| cs.csid), Some(4));
    /// ```
    pub fn get(&self, csid: u32) -> Option<&ChunkStream> {
        let idx = *self.csid_index.get(&csid)?;
        let stream = &self.streams[idx];
        if stream.in_use && stream.csid == csid {
            Some(stream)
        } else {
            None
        }
    }

    /// Get a mutable chunk stream by csid.

    /// # Examples
    ///
    /// ```
    /// use librtmp2::chunk::state::ChunkRegistry;
    ///
    /// let mut reg = ChunkRegistry::new();
    /// reg.init();
    /// reg.get_or_create(4).unwrap();
    ///
    /// // The peer's announced chunk size is recorded per CSID.
    /// reg.get_mut(4).unwrap().chunk_size = 4096;
    /// assert_eq!(reg.get(4).unwrap().chunk_size, 4096);
    /// assert!(reg.get_mut(9).is_none());
    /// ```
    pub fn get_mut(&mut self, csid: u32) -> Option<&mut ChunkStream> {
        let idx = *self.csid_index.get(&csid)?;
        let stream = &self.streams[idx];
        if stream.in_use && stream.csid == csid {
            Some(&mut self.streams[idx])
        } else {
            None
        }
    }

    /// Total reassembly bytes currently buffered across all active CSIDs.
    pub(crate) fn reassembly_bytes_in_use(&self) -> usize {
        self.reassembly_bytes_in_use.load(Ordering::Relaxed)
    }

    /// Number of CSIDs currently reassembling an incomplete message.
    fn active_reassembling(&self) -> usize {
        self.reassembling_count
    }

    /// True when [`Self::get_or_create_index`] would succeed without mutating.
    pub(crate) fn can_get_or_create(&self, csid: u32) -> bool {
        if let Some(&idx) = self.csid_index.get(&csid) {
            let stream = &self.streams[idx];
            if stream.in_use && stream.csid == csid {
                return stream.reassembling || self.active_reassembling() < self.max_active_csids;
            }
        }
        if self.active_reassembling() >= self.max_active_csids {
            return false;
        }
        self.streams.len() < MAX_CHUNK_STREAMS
    }

    /// Release a stream's reassembly buffer from the running total.
    pub(crate) fn release_stream_reassembly_by_csid(&mut self, csid: u32) -> usize {
        let Some(idx) = self.csid_index.get(&csid).copied() else {
            return 0;
        };
        self.release_stream_reassembly(idx)
    }

    pub(crate) fn release_stream_reassembly(&mut self, idx: usize) -> usize {
        let released = self.streams[idx].reassembly_buf.available();
        self.release_reassembly_bytes(released);
        released
    }

    /// Subtract an already-known byte count from the running reassembly
    /// total. For use when the buffer itself has already been drained (e.g.
    /// via `Buffer::take`), so `available()` can no longer report it.
    pub(crate) fn release_reassembly_bytes(&mut self, released: usize) {
        if released > 0 {
            let used = self.reassembly_bytes_in_use.load(Ordering::Relaxed);
            self.reassembly_bytes_in_use
                .store(used.saturating_sub(released), Ordering::Relaxed);
        }
    }

    /// Account for newly written reassembly bytes on a stream.
    pub(crate) fn note_reassembly_growth(&mut self, nbytes: usize) {
        if nbytes > 0 {
            let used = self.reassembly_bytes_in_use.load(Ordering::Relaxed);
            self.reassembly_bytes_in_use
                .store(used.saturating_add(nbytes), Ordering::Relaxed);
        }
    }

    /// Update a stream's `reassembling` flag, keeping the O(1) count in sync.
    ///
    /// This is the only supported way to toggle `ChunkStream::reassembling`:
    /// the count backs the active-CSID cap, so direct field writes (including
    /// through the public `ChunkRegistry::streams` vec) desync it.
    pub(crate) fn set_stream_reassembling(&mut self, idx: usize, reassembling: bool) {
        if self.streams[idx].reassembling == reassembling {
            return;
        }
        self.streams[idx].reassembling = reassembling;
        if reassembling {
            self.reassembling_count += 1;
        } else {
            self.reassembling_count = self.reassembling_count.saturating_sub(1);
        }
    }

    /// Set chunk size for all streams. Values outside the RTMP-valid inbound
    /// range are ignored (peers must negotiate via `read_set_chunk_size`).

    /// # Examples
    ///
    /// ```
    /// use librtmp2::chunk::state::ChunkRegistry;
    ///
    /// let mut reg = ChunkRegistry::new();
    /// reg.init();
    /// reg.get_or_create(4).unwrap();
    /// reg.get_or_create(6).unwrap();
    ///
    /// reg.set_all_chunk_size(4096);
    /// assert_eq!(reg.get(4).unwrap().chunk_size, 4096);
    /// assert_eq!(reg.get(6).unwrap().chunk_size, 4096);
    ///
    /// // Out-of-range values are ignored, not applied.
    /// reg.set_all_chunk_size(1);
    /// assert_eq!(reg.get(4).unwrap().chunk_size, 4096);
    /// ```
    pub fn set_all_chunk_size(&mut self, chunk_size: u32) {
        if chunk_size < DEFAULT_CHUNK_SIZE || chunk_size > MAX_PEER_CHUNK_SIZE {
            return;
        }
        self.default_chunk_size = chunk_size;
        for stream in &mut self.streams {
            if stream.in_use {
                stream.chunk_size = chunk_size;
            }
        }
    }

    /// Check if a stream can grow its reassembly buffer.

    /// # Examples
    ///
    /// ```
    /// use librtmp2::chunk::state::{ChunkRegistry, DEFAULT_MAX_MSG_LENGTH};
    ///
    /// let mut reg = ChunkRegistry::new();
    /// reg.init();
    /// reg.get_or_create(4).unwrap();
    ///
    /// // Take an immutable borrow of the registry for the duration of the check.
    /// {
    ///     let cs = reg.get(4).unwrap();
    ///     // A small growth fits the per-connection reassembly budget.
    ///     assert!(reg.can_grow_reassembly(cs, 1024).is_ok());
    ///     // Asking beyond the whole budget is refused before allocating.
    ///     assert!(reg.can_grow_reassembly(cs, u32::MAX).is_err());
    /// }
    /// // The message-length cap is enforced separately from the byte budget.
    /// assert!(DEFAULT_MAX_MSG_LENGTH > 0);
    /// ```
    pub fn can_grow_reassembly(&self, cs: &ChunkStream, additional: u32) -> Result<()> {
        if self
            .reassembly_bytes_in_use()
            .saturating_add(additional as usize)
            > self.max_reassembly_bytes
        {
            return Err(ErrorCode::Chunk);
        }
        let _ = cs;
        Ok(())
    }

    /// Reset a specific stream.

    /// # Examples
    ///
    /// ```
    /// use librtmp2::chunk::state::ChunkRegistry;
    ///
    /// let mut reg = ChunkRegistry::new();
    /// reg.init();
    /// reg.get_or_create(4).unwrap().has_message_header = true;
    ///
    /// // `reset_stream` clears the per-stream state in place; the slot stays
    /// // allocated so the CSID can be reused without a new lookup.
    /// reg.reset_stream(4);
    /// let cs = reg.get(4).unwrap();
    /// assert!(!cs.has_message_header);
    /// assert_eq!(cs.csid, 4);
    /// ```
    pub fn reset_stream(&mut self, csid: u32) {
        if let Some(idx) = self.csid_index.get(&csid).copied() {
            if self.streams[idx].in_use && self.streams[idx].csid == csid {
                let reassembly = self.streams[idx].reassembly_buf.available();
                let retained = self.streams[idx].last_payload.len();
                self.set_stream_reassembling(idx, false);
                let stream = &mut self.streams[idx];
                // Detach the stream so reset() cannot charge a different
                // registry if a caller swapped equal-sized streams through
                // get_mut; this registry releases the bytes below.
                stream.reassembly_accounting = None;
                stream.reset(self.default_chunk_size);
                self.release_reassembly_bytes(reassembly.saturating_add(retained));
            }
        }
    }

    /// Discard a partially reassembled message on `csid` (RTMP Abort Message,
    /// spec 5.4.2) while retaining the chunk-stream header-compression context
    /// (`type0_*` fields and `last_delta`): the next message on this CSID may
    /// still start with a compressed fmt=1/2/3 header that references the most
    /// recent header on the stream.

    /// # Examples
    ///
    /// ```
    /// use librtmp2::chunk::state::ChunkRegistry;
    ///
    /// let mut reg = ChunkRegistry::new();
    /// reg.init();
    /// {
    ///     let cs = reg.get_or_create(4).unwrap();
    ///     cs.has_message_header = true;
    ///     cs.type0_msg_length = 4096;
    ///     cs.reassembly_bytes_read = 128;
    /// }
    ///
    /// // Abort clears the in-flight message but keeps the header context, so a
    /// // following fmt=1/2/3 header still resolves correctly.
    /// reg.abort_stream(4);
    /// let cs = reg.get(4).unwrap();
    /// assert_eq!(cs.reassembly_bytes_read, 0);
    /// assert!(cs.has_message_header);
    /// ```
    pub fn abort_stream(&mut self, csid: u32) {
        if let Some(idx) = self.csid_index.get(&csid).copied() {
            if self.streams[idx].in_use && self.streams[idx].csid == csid {
                self.release_stream_reassembly(idx);
                self.set_stream_reassembling(idx, false);
                let stream = &mut self.streams[idx];
                // Discard the partial reassembly and free its allocation: the
                // stream goes dormant here, and a dormant CSID must not keep
                // a preallocated buffer alive.
                drop(stream.reassembly_buf.take());
                stream.reassembly_bytes_read = 0;
                stream.chunk_read_scratch.clear();
            }
        }
    }

    /// Destroy the registry.

    /// # Examples
    ///
    /// ```
    /// use librtmp2::chunk::state::ChunkRegistry;
    ///
    /// let mut reg = ChunkRegistry::new();
    /// reg.init();
    /// reg.get_or_create(4).unwrap();
    /// reg.get_or_create(6).unwrap();
    ///
    /// reg.destroy();
    /// assert!(reg.get(4).is_none());
    /// assert!(reg.get(6).is_none());
    /// ```
    pub fn destroy(&mut self) {
        self.streams.clear();
        self.csid_index.clear();
        self.reassembly_bytes_in_use.store(0, Ordering::Relaxed);
        self.reassembling_count = 0;
        self.initialized = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_all_chunk_size_ignores_out_of_range_values() {
        let mut reg = ChunkRegistry::new();
        reg.set_all_chunk_size(1);
        assert_eq!(reg.default_chunk_size, DEFAULT_CHUNK_SIZE);
        reg.set_all_chunk_size(MAX_PEER_CHUNK_SIZE + 1);
        assert_eq!(reg.default_chunk_size, DEFAULT_CHUNK_SIZE);
        reg.set_all_chunk_size(256);
        assert_eq!(reg.default_chunk_size, 256);
    }

    #[test]
    fn init_discards_previous_session_state() {
        let mut reg = ChunkRegistry::new();
        {
            let stream = reg.get_or_create(3).unwrap();
            stream.has_message_header = true;
            stream.type0_msg_length = 1234;
        }
        reg.set_all_chunk_size(256);
        assert!(reg.get(3).is_some());

        reg.init();

        assert!(reg.get(3).is_none());
        assert_eq!(reg.default_chunk_size, DEFAULT_CHUNK_SIZE);
    }

    #[test]
    fn rejects_opening_too_many_active_csids() {
        use crate::chunk::reader::{ChunkMessage, chunk_read};
        use crate::chunk::writer::chunk_write;

        let payload = vec![0xAB_u8; 4096];
        let mut reg = ChunkRegistry::new();
        reg.max_active_csids = 2;

        // CSIDs 0 and 1 are reserved by the RTMP basic-header encoding (the
        // reader treats low-bits 1 as the 3-byte form), so wire messages must
        // use user CSIDs (>= 3).
        for csid in 3..=4u32 {
            let msg = ChunkMessage {
                csid,
                fmt: 0,
                timestamp: 0,
                msg_length: payload.len() as u32,
                msg_type_id: 0x09,
                msg_stream_id: 1,
                is_complete: false,
            };
            let mut wire = Buffer::new();
            chunk_write(&mut wire, &msg, &payload, payload.len(), 128).unwrap();

            let mut out_msg = ChunkMessage::default();
            let mut ptr = std::ptr::null();
            let mut len = 0;
            let rc =
                chunk_read(&mut wire, &mut reg, None, &mut out_msg, &mut ptr, &mut len).unwrap();
            assert_eq!(rc, 0, "first chunk must leave csid {csid} incomplete");
        }

        assert!(matches!(reg.get_or_create(5), Err(ErrorCode::Chunk)));

        reg.reset_stream(3);
        assert!(reg.get_or_create(5).is_ok());
    }

    #[test]
    fn reactivating_dormant_csids_respects_the_active_cap() {
        use crate::chunk::reader::{ChunkMessage, chunk_read};
        use crate::chunk::writer::chunk_write;

        let mut reg = ChunkRegistry::new();
        reg.max_active_csids = 2;

        // Complete a message on each CSID so all three stay registered but
        // dormant (no message in flight).
        for csid in 3..=5u32 {
            let msg = ChunkMessage {
                csid,
                fmt: 0,
                timestamp: 0,
                msg_length: 2,
                msg_type_id: 0x09,
                msg_stream_id: 1,
                is_complete: false,
            };
            let mut wire = Buffer::new();
            chunk_write(&mut wire, &msg, b"ok", 2, 128).unwrap();

            let mut out_msg = ChunkMessage::default();
            let mut ptr = std::ptr::null();
            let mut len = 0;
            let rc =
                chunk_read(&mut wire, &mut reg, None, &mut out_msg, &mut ptr, &mut len).unwrap();
            assert_eq!(rc, 1, "csid {csid} must complete and stay dormant");
        }

        // Restarting an incomplete message on two dormant CSIDs fills the cap.
        let payload = vec![0xAB_u8; 4096];
        for csid in 3..=4u32 {
            let msg = ChunkMessage {
                csid,
                fmt: 0,
                timestamp: 0,
                msg_length: payload.len() as u32,
                msg_type_id: 0x09,
                msg_stream_id: 1,
                is_complete: false,
            };
            let mut wire = Buffer::new();
            chunk_write(&mut wire, &msg, &payload, payload.len(), 128).unwrap();

            let mut out_msg = ChunkMessage::default();
            let mut ptr = std::ptr::null();
            let mut len = 0;
            let rc =
                chunk_read(&mut wire, &mut reg, None, &mut out_msg, &mut ptr, &mut len).unwrap();
            assert_eq!(rc, 0, "csid {csid} must be left incomplete");
        }

        // A third already-registered CSID must not slip past the cap.
        let msg = ChunkMessage {
            csid: 5,
            fmt: 0,
            timestamp: 0,
            msg_length: payload.len() as u32,
            msg_type_id: 0x09,
            msg_stream_id: 1,
            is_complete: false,
        };
        let mut wire = Buffer::new();
        chunk_write(&mut wire, &msg, &payload, payload.len(), 128).unwrap();

        let mut out_msg = ChunkMessage::default();
        let mut ptr = std::ptr::null();
        let mut len = 0;
        assert!(matches!(
            chunk_read(&mut wire, &mut reg, None, &mut out_msg, &mut ptr, &mut len),
            Err(ErrorCode::Chunk)
        ));
    }

    #[test]
    fn sequential_completed_csids_do_not_exhaust_active_csid_cap() {
        use crate::chunk::reader::{ChunkMessage, chunk_read};
        use crate::chunk::writer::chunk_write;

        let payload = b"ok";
        let mut reg = ChunkRegistry::new();
        assert_eq!(reg.max_active_csids, DEFAULT_MAX_ACTIVE_CSIDS);

        for csid in 3..(3 + DEFAULT_MAX_ACTIVE_CSIDS as u32 + 1) {
            let msg = ChunkMessage {
                csid,
                fmt: 0,
                timestamp: 0,
                msg_length: payload.len() as u32,
                msg_type_id: 0x09,
                msg_stream_id: 1,
                is_complete: false,
            };
            let mut wire = Buffer::new();
            chunk_write(&mut wire, &msg, payload, payload.len(), 128).unwrap();

            let mut out_msg = ChunkMessage::default();
            let mut ptr = std::ptr::null();
            let mut len = 0;
            let rc =
                chunk_read(&mut wire, &mut reg, None, &mut out_msg, &mut ptr, &mut len).unwrap();
            assert_eq!(rc, 1, "csid {csid} must complete");
            assert!(out_msg.is_complete);
        }
    }

    #[test]
    fn abort_stream_keeps_header_context_and_dormant_slot() {
        let mut reg = ChunkRegistry::new();
        reg.max_active_csids = 2;

        assert!(reg.get_or_create(1).is_ok());
        {
            let cs = reg.get_or_create(2).unwrap();
            cs.type0_msg_length = 4096;
            cs.type0_timestamp = 1234;
            cs.type0_msg_stream_id = 7;
            cs.last_delta = 33;
            cs.reassembly_bytes_read = 512;
            cs.reassembling = true;
            cs.reassembly_buf.write(&[0xAA; 512]).unwrap();
        }
        reg.reassembly_bytes_in_use.store(512, Ordering::Relaxed);

        reg.abort_stream(2);

        let cs = reg.get(2).expect("CSID stays registered after abort");
        // The header-compression context survives an Abort Message: the next
        // message may still use a compressed fmt=1/2/3 header.
        assert_eq!(cs.type0_msg_length, 4096);
        assert_eq!(cs.type0_timestamp, 1234);
        assert_eq!(cs.type0_msg_stream_id, 7);
        assert_eq!(cs.last_delta, 33);
        // The in-flight reassembly is discarded and its accounting released.
        assert_eq!(cs.reassembly_bytes_read, 0);
        assert!(!cs.reassembling);
        assert_eq!(cs.reassembly_buf.available(), 0);
        assert_eq!(reg.reassembly_bytes_in_use(), 0);

        // The aborted CSID is dormant, so it no longer counts against the cap.
        assert!(reg.get_or_create(3).is_ok());
        assert!(reg.get_or_create(1).is_ok());
    }

    #[test]
    fn completed_messages_do_not_pin_multi_megabyte_reassembly_capacity() {
        use crate::chunk::reader::{ChunkMessage, chunk_read};
        use crate::chunk::writer::chunk_write;

        let payload = vec![0xAB_u8; 256 * 1024];
        let mut reg = ChunkRegistry::new();
        reg.max_active_csids = 4;

        for csid in 3..7u32 {
            let msg = ChunkMessage {
                csid,
                fmt: 0,
                timestamp: 0,
                msg_length: payload.len() as u32,
                msg_type_id: 0x09,
                msg_stream_id: 1,
                is_complete: false,
            };
            let mut wire = Buffer::new();
            chunk_write(&mut wire, &msg, &payload, payload.len(), 128).unwrap();

            let mut out_msg = ChunkMessage::default();
            let mut ptr = std::ptr::null();
            let mut len = 0;
            loop {
                let rc = chunk_read(&mut wire, &mut reg, None, &mut out_msg, &mut ptr, &mut len)
                    .unwrap();
                if rc == 1 {
                    break;
                }
                assert_eq!(rc, 0);
            }
        }

        let retained: usize = reg
            .streams
            .iter()
            .filter(|s| s.in_use)
            .map(|s| s.reassembly_buf.capacity())
            .sum();
        assert!(
            retained <= 4 * crate::buffer::BUFFER_RESET_CAPACITY,
            "retained {retained} bytes of reassembly capacity"
        );
    }

    #[test]
    fn reset_releases_last_payload_capacity() {
        let mut stream = ChunkStream::default();
        stream.last_payload = vec![0u8; 256 * 1024];
        assert!(stream.last_payload.capacity() >= 256 * 1024);

        stream.reset(DEFAULT_CHUNK_SIZE);

        assert!(stream.last_payload.is_empty());
        assert_eq!(stream.last_payload.capacity(), 0);
    }
}
