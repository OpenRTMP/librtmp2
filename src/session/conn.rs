use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::buffer::Buffer;
use crate::chunk::media_out::{
    MediaHeaderTracker, MediaMessageInfo, write_media_message, write_media_message_with_body,
};
use crate::chunk::reader::{ChunkMessage, chunk_read_owned};
use crate::chunk::state::{
    ChunkRegistry, DEFAULT_CHUNK_SIZE, DEFAULT_MAX_MSG_LENGTH, RTMP_WIRE_MAX_MSG_LENGTH,
};
use crate::chunk::writer::chunk_write;
use crate::ertmp::connect_amf::{negotiate_caps, write_negotiated_caps};
use crate::ertmp::multitrack_media::{first_track_fourcc, foreach_track, is_multitrack_container};
use crate::handshake::{self, Handshake, HandshakeState};
use crate::media::{
    ERTMP_PACKET_TYPE_MODEX, is_on_metadata_payload, normalize_modex_payload_with_frame_type,
    parse_video_metadata_hdr, populate_av_frame, populate_multitrack_frame,
};
use crate::message::command;
use crate::message::control::{
    self, UCTRL_PING_REQUEST, UCTRL_PING_RESPONSE, UCTRL_SET_BUFFER_LENGTH, UCTRL_STREAM_BEGIN,
    UCTRL_STREAM_EOF,
};
use crate::message::message as msg_dispatch;
use crate::message::shared_object::{self, SharedObjectMessage};
use crate::session::publish_route::PublishRouteRegistry;
use crate::session::state_machine;
use crate::session::stream::Stream;
use crate::transport::Transport;
use crate::types::*;

/// Maximum number of concurrently active message streams per connection.
///
/// A peer that opens more is rejected rather than allowed to grow the stream
/// table without bound.
pub const MAX_STREAMS_PER_CONN: u32 = 16;
/// Maximum number of relay frames queued for one player before the connection
/// is considered fatally congested.
pub const MAX_PENDING_RELAY_FRAMES: usize = 1024;
/// Default cap on queued relay payload bytes per player.
///
/// Used when a connection does not carry an explicit
/// [`Conn::max_pending_relay_bytes`] from the server's
/// [`crate::types::ResourceLimits`].
pub const MAX_PENDING_RELAY_BYTES: usize = 8 * 1024 * 1024;

/// Invoke one C-ABI authorization callback with NUL-terminated names.
/// A name containing NUL cannot be represented in C; fail closed instead of
/// silently allowing it.
fn c_auth_allows(
    cb: CAuthCallback,
    conn_id: u64,
    app: &str,
    stream_name: &str,
    userdata: usize,
) -> bool {
    let (Ok(app), Ok(stream_name)) = (
        std::ffi::CString::new(app),
        std::ffi::CString::new(stream_name),
    ) else {
        return false;
    };
    // SAFETY: the callback is installed by the C ABI setter; the caller owns
    // the userdata lifetime for as long as the callback remains installed.
    unsafe {
        cb(
            conn_id,
            app.as_ptr(),
            stream_name.as_ptr(),
            userdata as *mut std::ffi::c_void,
        ) == 0
    }
}
/// Cap complete messages handled per `read_messages` call so one TCP recv batch
/// cannot drain thousands of tiny control messages in a single state-machine step.
const MAX_MESSAGES_PER_READ: usize = 256;
/// Hard cap on complete messages handled across all `read_messages` passes in a
/// single `recv` call. Without this, the outer `recv` loop (256 iterations)
/// multiplies the per-pass cap into 65,536 message parses per recv batch.
const MAX_MESSAGES_PER_RECV: usize = 256;
/// Hard cap on sub-track work (authorization + callback dispatch) across one
/// `recv` batch. An aggregate can carry up to 256 containers of up to 4096
/// tracks each, so without a separate bound a single read could run over a
/// million track iterations on the poll thread. When the budget is exhausted
/// the message already being processed is finished and the remaining
/// aggregate sub-tags are dropped like any other budget stop.
const MAX_TRACKS_PER_RECV: usize = 65536;
/// Maximum bytes retained in the per-connection inbound staging buffer. When
/// the per-call message budget stops draining faster than the peer sends,
/// complete wire data can otherwise accumulate here up to `BUFFER_MAX_SIZE`
/// (64 MiB) per connection. Sized to comfortably hold one in-flight
/// `DEFAULT_MAX_MSG_LENGTH` message even when reassembled from many small
/// chunks (e.g. a peer that never raises chunk size above the 128-byte
/// default) plus normal per-poll staging, while staying well below the
/// original unbounded-growth risk this cap replaces.
const MAX_RECV_BUFFER_BYTES: usize = 2 * DEFAULT_MAX_MSG_LENGTH as usize;
/// Cap deferred init-cache eviction markers per connection. Without a bound,
/// a peer that repeatedly renames its publish route on a `Conn` driven
/// outside `Server::poll` can grow this vector without bound.
const MAX_PENDING_CACHE_EVICTIONS: usize = 64;

const SERVER_WINDOW_ACK_SIZE: u32 = 2_500_000;
/// `fmsVer` advertised in the connect `_result` server properties.
const CONNECT_FMS_VERSION: &str = "FMS/3,0,1,123";
/// `capabilities` advertised in the connect `_result` server properties.
const CONNECT_CAPABILITIES: f64 = 31.0;
const SERVER_PEER_BANDWIDTH: u32 = 2_500_000;
const PEER_BANDWIDTH_DYNAMIC: u8 = 2;
const PING_INTERVAL: Duration = Duration::from_secs(5);
const PING_TIMEOUT: Duration = Duration::from_secs(10);
/// How long queued output may wait without a single byte reaching the
/// socket before the peer counts as dead, whatever else it still sends.
const WRITE_STALL_TIMEOUT: Duration = PING_TIMEOUT;
const MAX_PENDING_PINGS: usize = 4;
/// Outbound bytes the peer must accept before that counts as proof it is
/// alive and reading (see [`Conn::peer_is_draining`]). Well above what
/// pings, acks and other control traffic add up to, so an idle dead peer
/// whose kernel still accepts those few bytes isn't mistaken for a live one.
const SEND_PROGRESS_BYTES: usize = 4096;

#[derive(Debug, Clone)]
struct QueuedPing {
    token: u32,
    queued_at: Instant,
    /// Bytes that must drain from the front of `send_buffer` before this ping
    /// is considered fully on the wire (bytes queued ahead of the ping at
    /// queue time plus the ping itself, but not data appended afterward).
    bytes_until_flushed: usize,
}
/// Aggregate sub-tags that still need dispatch after a budget or relay
/// backpressure stop. `remaining` starts at the first unprocessed sub-tag.
struct PendingAggregate {
    msg_stream_id: u32,
    base_timestamp: u32,
    remaining: Vec<u8>,
    have_base: bool,
    sub_base_ts: u32,
    subtags: usize,
}
/// Result of one `read_messages` loop iteration.
enum ReadStep {
    Continue,
    Stop,
    Fatal(i32),
}

/// Map a dispatch error to the negative code returned by `read_messages`.
/// A local resource limit (`Internal`) stays distinct from a peer protocol
/// violation so the host sees a server-side overload.
fn error_code_number(e: ErrorCode) -> i32 {
    match e {
        ErrorCode::Auth => -8,
        ErrorCode::Internal => -9,
        _ => -3,
    }
}
/// Cap inbound Ping-Request reflections per connection to prevent trivial
/// outbound bandwidth/CPU amplification from unauthenticated peers.
const MAX_INBOUND_PING_RESPONSES: usize = 8;
/// Default deadline for a `Pending` publish/play authorization. Bounds how
/// long a connection can sit waiting for `complete_publish_authorization`/
/// `complete_play_authorization` before it's auto-denied, so a stuck or
/// forgotten integrator worker cannot hold a connection slot forever.
/// Overridable via [`crate::server::Server::pending_auth_timeout`].
pub const DEFAULT_PENDING_AUTH_TIMEOUT: Duration = Duration::from_secs(15);
/// Minimum wall-clock gap between init-frame replay requests caused by
/// switching play routes. This prevents a client from alternating stream
/// names to force cached headers and keyframes to be resent every poll batch.
const INIT_REPLAY_COOLDOWN: Duration = Duration::from_secs(1);
/// Close publishers that claimed a route but never sent media. Shorter than
/// [`RTMP_SESSION_SETUP_TIMEOUT`] so squatters cannot block legitimate
/// publishers for the full post-connect grace window.
const PUBLISH_MEDIA_REQUIRED_TIMEOUT: Duration = Duration::from_secs(2);
const INBOUND_PING_WINDOW: Duration = Duration::from_secs(1);
/// Close inbound sessions that never complete the AMF `connect` exchange or
/// never start publishing/playing. Matches the RTMPS accept deadline so a
/// peer cannot hold a connection slot indefinitely with a partial legacy
/// handshake, an idle post-handshake TCP session, or ping responses alone
/// after `connect`.
pub(crate) const RTMP_SESSION_SETUP_TIMEOUT: Duration = Duration::from_secs(10);
/// Cap sub-tags unpacked from a single Aggregate message (mirrors
/// `message::message::MAX_AGGREGATE_SUBTAGS`).
const MAX_AGGREGATE_SUBTAGS: usize = 4096;

/// One media/script frame queued for local relay, stream-cache update, and
/// optional export to integrators.
///
/// Constructed by publishers (via the session media path), by
/// [`Conn::inject_relay_frame`], or by [`crate::server::Server::inject_relay_frame`].
/// Integrators that drain export buffers receive clones of these frames.
///
/// # Examples
///
/// ```
/// use librtmp2::session::conn::RelayFrame;
/// use librtmp2::types::FrameType;
///
/// let frame = RelayFrame {
///     frame_type: FrameType::Audio,
///     timestamp: 0,
///     payload: vec![0xAF, 0x01],
///     cache_payload: None,
///     app: "live".to_string(),
///     stream_name: "cam1".to_string(),
///     publisher_conn_id: 1,
/// };
///
/// assert_eq!(frame.frame_type, FrameType::Audio);
/// assert_eq!(frame.timestamp, 0);
/// ```
#[derive(Clone)]
pub struct RelayFrame {
    /// Audio, video, script (`onMetaData`), or metadata classification.
    pub frame_type: FrameType,
    /// RTMP message timestamp (milliseconds).
    pub timestamp: u32,
    /// Wire payload as received or injected (relayed to players unchanged).
    pub payload: Vec<u8>,
    /// ModEx-normalized bytes used only for codec parsing and cache classification.
    /// `None` means the normalized bytes are identical to `payload`.
    pub cache_payload: Option<Vec<u8>>,
    /// Application name used as the first half of the relay route key.
    pub app: String,
    /// Stream / relay-route key used to match publishers to players.
    pub stream_name: String,
    /// Owning publisher connection id. Socket-less injects use a high-bit
    /// external id ([`crate::server::is_external_publisher_id`]); the sentinel
    /// [`crate::server::EXTERNAL_RELAY_PUBLISHER_ID`] remains `u64::MAX`.
    pub publisher_conn_id: u64,
}

/// Progress tracking for a player that is skipping frames to catch up.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RelayCongestion {
    /// Smallest outbound backlog seen since congestion began.
    pub(crate) min_backlog: usize,
    /// Last time `min_backlog` went down (or congestion began).
    pub(crate) last_progress: Instant,
}

/// A publish or play request whose authorization callback returned
/// `AuthorizationResult::Pending`. Captures what's needed to resume the
/// normal publish/play flow from `complete_publish_authorization`/
/// `complete_play_authorization` without re-parsing the original command.
#[derive(Debug, Clone)]
struct PendingAuth {
    stream_name: String,
    requested_at: Instant,
    /// The integrator's identifier for this request, echoed back in the
    /// completion that resolves it. A completion carrying a different id is
    /// ignored, which is what lets the connection drop a request whose stream
    /// was torn down or whose role was superseded without leaving a tombstone
    /// that blocks the next request of that role.
    request_id: u64,
}

/// Outcome of a publish-route claim attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PublishRouteClaimOutcome {
    /// The route is claimed by this connection.
    Claimed,
    /// Another connection already owns the route.
    Contended,
    /// The route was free, but the local cache-eviction queue was full, so the
    /// claim was rolled back and the previously claimed route was re-claimed.
    EvictionQueueFull,
}

impl RelayFrame {
    /// Bytes used for codec parsing and cache classification.
    ///
    /// # Examples
    ///
    /// ```
    /// use librtmp2::session::conn::RelayFrame;
    /// use librtmp2::types::FrameType;
    ///
    /// let mut frame = RelayFrame {
    ///     frame_type: FrameType::Video,
    ///     timestamp: 0,
    ///     payload: vec![0x17, 0x01, 0xAA],
    ///     cache_payload: None,
    ///     app: "live".into(),
    ///     stream_name: "cam1".into(),
    ///     publisher_conn_id: 1,
    /// };
    ///
    /// // Without ModEx normalization the cache view is the wire payload.
    /// assert_eq!(frame.cache_payload(), &[0x17, 0x01, 0xAA]);
    ///
    /// // ModEx-normalized bytes, when present, are used for parsing instead.
    /// frame.cache_payload = Some(vec![0x17, 0x01]);
    /// assert_eq!(frame.cache_payload(), &[0x17, 0x01]);
    /// ```
    pub fn cache_payload(&self) -> &[u8] {
        self.cache_payload.as_deref().unwrap_or(&self.payload)
    }

    /// Codec-neutral congestion hint for this frame (see
    /// [`crate::DeliveryHint`]). `route_has_video` is whether the frame's
    /// stream carries video.
    ///
    /// # Examples
    ///
    /// ```
    /// use librtmp2::session::conn::RelayFrame;
    /// use librtmp2::types::FrameType;
    ///
    /// let frame = RelayFrame {
    ///     frame_type: FrameType::Video,
    ///     timestamp: 0,
    ///     // A legacy AVC keyframe (0x17) is a resync point.
    ///     payload: vec![0x17, 0x01, 0x00, 0x00, 0x00],
    ///     cache_payload: None,
    ///     app: "live".to_string(),
    ///     stream_name: "cam1".to_string(),
    ///     publisher_conn_id: 1,
    /// };
    ///
    /// assert_eq!(
    ///     frame.delivery_hint(true),
    ///     librtmp2::media::DeliveryHint::ResyncPoint
    /// );
    /// ```
    pub fn delivery_hint(&self, route_has_video: bool) -> crate::DeliveryHint {
        crate::DeliveryHint::classify(self.frame_type, self.cache_payload(), route_has_video)
    }

    pub(crate) fn retained_bytes(&self) -> usize {
        self.payload
            .len()
            .saturating_add(
                self.cache_payload
                    .as_ref()
                    .map(|payload| payload.len())
                    .unwrap_or(0),
            )
            .saturating_add(self.app.len())
            .saturating_add(self.stream_name.len())
    }
}
/// One RTMP server-side connection.
///
/// Owns the socket-facing buffers, the chunk registry, the session state
/// machine, and every callback the host application installs. A `Conn` is
/// **not** internally locked for most fields: drive one connection from one
/// thread at a time. [`Conn::send_mutex`] only guards the outbound buffer for
/// hosts that fan relay writes in from another thread.
///
/// See [`crate::server::Server`] for the owner that accepts, polls, and reaps
/// connections.

/// # Examples
///
/// ```
/// use librtmp2::session::conn::Conn;
/// use librtmp2::types::ConnState;
///
/// let mut conn = Conn::new();
/// assert_eq!(conn.state, ConnState::TcpAccepted);
/// assert!(!conn.relay_enabled);
///
/// // Drive it by feeding bytes read from the socket.
/// conn.recv(&[]).unwrap();
/// ```
pub struct Conn {
    /// Current point in the connection state machine.
    pub state: ConnState,
    /// Handshake state machine for this connection.
    pub handshake: Handshake,
    /// Bytes read from the socket but not yet parsed into chunks.
    pub recv_buffer: Buffer,
    /// Chunked output staged for the next [`Conn::flush`].
    pub send_buffer: Buffer,
    /// Per-connection chunk-stream registry and reassembly buffers.
    pub chunk_reg: ChunkRegistry,
    /// Target chunk size announced to the peer (from server config).
    pub chunk_size: u32,
    /// Active outbound chunk size; stays at the RTMP default until SetChunkSize
    /// is negotiated on the wire.
    active_chunk_size: u32,
    /// Peer's WindowAckSize (`0` = acknowledgements disabled).
    pub window_ack_size: u32,
    /// Total socket bytes received on this connection.
    pub bytes_received: u64,
    /// Value of [`Conn::bytes_received`] at the last Acknowledgement sent.
    pub bytes_at_last_ack: u64,
    /// Audio/video payload bytes received (excludes handshake/control overhead).
    pub media_bytes_received: u64,
    /// Accepted media frames, including zero-length audio silence. Byte
    /// telemetry stays in `media_bytes_received`, so a publisher that sends
    /// only silence still refreshes the publish-media deadline.
    pub media_frames_received: u64,
    /// Bytes accepted via [`Conn::inject_relay_frame`] (AV + script/metadata;
    /// socket telemetry stays in `media_bytes_received`). Counts trusted
    /// injects toward publisher liveness and deferred-relay drain so route
    /// squatters still time out and metadata is not stuck while relay is deferred.
    pub injected_media_bytes: u64,
    /// Lifetime count of bytes accepted via `inject_relay_frame`. Unlike
    /// `injected_media_bytes` it is never reset by a publish/idle teardown, so
    /// the media-deadline arming logic can tell an inject-only publisher's
    /// same-route republish apart from an empty publish/unpublish squat cycle.
    injected_media_bytes_total: u64,
    /// Snapshot of `media_bytes_received` taken when the current publish/idle
    /// epoch armed its media deadline. That counter is lifetime socket
    /// telemetry, so the deadline compares against this baseline (mirroring
    /// `pause_grace_media_bytes_sent`) instead of expecting it to be cleared.
    media_bytes_at_epoch_start: u64,
    /// Snapshot of `media_frames_received` for the current publish/idle epoch.
    media_frames_at_epoch_start: u64,
    /// Snapshot of `injected_media_bytes_total` taken when the current
    /// publish/idle epoch armed its media deadline (see `media_bytes_at_epoch_start`).
    injected_bytes_at_epoch_start: u64,
    /// Snapshots of the lifetime media counters consumed by the last
    /// teardown-grace grant ([`Self::teardown_refreshes_setup_timer`]). Kept
    /// separate from the publish-media epoch snapshots above: a teardown that
    /// rebased those would hide the media that flowed during the publish
    /// session it just ended, so a same-route republish could not tell "new
    /// media followed by a fresh publish" apart and would inherit the expired
    /// squat deadline instead of starting a fresh window.
    teardown_grace_media_bytes_received: u64,
    teardown_grace_media_frames_received: u64,
    teardown_grace_injected_bytes: u64,
    /// Route key for which the publish-media deadline was most recently armed.
    /// Used to avoid re-arming the deadline when a peer cycles
    /// `publish`/`FCUnpublish` for the same route without sending media: only a
    /// route change or media flow since the last arming starts a fresh window.
    publish_media_deadline_route: Option<String>,
    /// Audio/video payload bytes sent to this peer.
    pub media_bytes_sent: u64,
    /// Snapshot of `media_bytes_sent` consumed by the last pause-grace reset.
    /// A later pause may refresh setup grace only after additional relay bytes
    /// have been sent, so historical activity cannot keep a slot alive forever.
    pause_grace_media_bytes_sent: u64,
    /// Copy of the transport's socket handle (`i32` file descriptor on Unix,
    /// `u64` Winsock `SOCKET` on Windows), or [`crate::net::INVALID_SOCKET`]
    /// once disconnected. The transport owns the socket.
    pub client_fd: crate::net::RawSocket,
    /// Stable per-connection id (monotonic, never reused while the server runs).
    pub conn_id: u64,
    /// Peer socket address for logging (not persisted).
    pub remote_addr: String,
    /// Socket transport once the handshake has run; `None` before accept
    /// completion and after teardown.
    pub transport: Option<Transport>,
    /// Application name from the peer's `connect` command.
    pub app: String,
    /// Canonical relay route key. When set, publisher/player media is matched
    /// on this value instead of the RTMP stream name (e.g. separate publish/play keys).
    pub relay_key: String,
    /// Monotonic id generator for `createStream` responses. Never used as a cap.
    pub next_stream_id: u32,
    /// Number of stream slots currently allocated on this connection. A fresh
    /// `createStream` replaces the previous stream (net zero), and teardown
    /// commands free their slot, so this stays bounded by actual concurrent
    /// streams rather than the lifetime id counter.
    active_stream_count: u32,
    /// The stream selected by `createStream`, i.e. the target of the peer's
    /// `publish`/`play`/`pause`/`deleteStream` commands.
    pub current_stream: Option<Box<Stream>>,
    /// Whether the `on_connect_cb` callback already fired for this connection.
    pub connect_cb_fired: bool,
    /// Guards [`Conn::send_buffer`] for hosts that enqueue relay output from
    /// another thread. The built-in single-threaded server does not need it.
    pub send_mutex: Mutex<()>,
    /// Frames queued for relay but not yet chunked onto this peer's socket.
    pub pending_relay: Vec<RelayFrame>,
    /// Set when this player needs the cached codec headers and keyframe before
    /// live media resumes (e.g. after a pause or a route change).
    pub needs_init_frames: bool,
    /// Emit fmt=1/2 first-chunk headers for media messages whose chunk
    /// stream already carried a message on the same stream id, instead of
    /// the full 12-byte fmt=0 header every time. Defaults to on; the
    /// server copies [`crate::server::Server::compact_media_headers`] here.
    pub compact_media_headers: bool,
    /// Last media header sent on the audio (csid 4), data (csid 5) and
    /// video (csid 6) chunk streams, for fmt=1/2 delta encoding.
    media_out_headers: MediaHeaderTracker,
    /// Relay frames skipped for this player because its outbound backlog
    /// exceeded the server's soft limit (see
    /// [`crate::server::Server::player_send_buffer_soft_limit`]).
    pub relay_frames_dropped: u64,
    /// Set while this player is skipping live frames because its outbound
    /// backlog crossed the server's soft limit; cleared when it resyncs.
    pub(crate) relay_congestion: Option<RelayCongestion>,
    /// Last play-route change that requested cached init frames.
    last_init_replay_request: Option<Instant>,
    /// Set when a play-route change's replay request arrived inside
    /// [`INIT_REPLAY_COOLDOWN`]. The server's replay gate re-arms it once the
    /// cooldown elapses instead of dropping the request.
    init_replay_deferred: bool,
    /// Best-effort detected video codec FourCC/name from the publisher's media.
    pub detected_video_codec: Option<String>,
    /// Best-effort detected audio codec FourCC/name from the publisher's media.
    pub detected_audio_codec: Option<String>,
    /// Detected video width in pixels, when the publisher reports it.
    pub detected_video_width: Option<u32>,
    /// Detected video height in pixels, when the publisher reports it.
    pub detected_video_height: Option<u32>,
    /// Detected video frame rate in frames per second.
    pub detected_video_framerate: Option<f64>,
    /// Detected audio sample rate in Hz.
    pub detected_audio_sample_rate: Option<u32>,
    /// Detected audio channel count.
    pub detected_audio_channels: Option<u32>,
    /// HDR `colorInfo` parsed from the publisher's most recent enhanced video
    /// Metadata packet (`ERTMP_PACKET_TYPE_METADATA`), if any. Rust-only --
    /// not part of `Frame`'s ABI-stable `#[repr(C)]` layout (see
    /// `docs/abi-policy.md`).
    pub detected_hdr_info: Option<HdrInfo>,
    /// When true, this connection's audio/video is relayed to matching players.
    pub relay_enabled: bool,
    /// When true, media relay stays off until the integrator sets `relay_enabled`
    /// after its own post-auth bookkeeping (used by librtmp2-server).
    pub defer_media_relay: bool,
    /// Cap on queued relay payload bytes for this connection.
    pub max_pending_relay_bytes: usize,
    /// Called for every audio/video/script frame, before relay decisions.
    pub on_frame_cb: Option<fn(&Frame)>,
    /// When set, must return true before audio/video is queued for relay.
    /// For a multitrack (`ManyTracks`/`ManyTracksManyCodecs`) container, this
    /// is called once per track with that track's codec, not once per frame —
    /// any single denial rejects the whole frame.
    pub on_media_cb: Option<fn(u64, FrameType, Option<&str>) -> bool>,
    /// Called once per connection when `NetConnection.Connect.Success` has been
    /// sent.
    pub on_connect_cb: Option<fn()>,
    /// Synchronous publish authorization. Return `true` to allow. When `false`,
    /// the library sends the normal rejection status and closes the stream.
    pub on_publish_cb: Option<fn(conn_id: u64, app: &str, stream_name: &str) -> bool>,
    /// Synchronous play authorization. Return `true` to allow.
    pub on_play_cb: Option<fn(conn_id: u64, app: &str, stream_name: &str) -> bool>,
    /// Three-state publish authorization: `Allow`/`Deny` behave like
    /// `on_publish_cb` returning `true`/`false`; `Pending` holds the
    /// connection (no media in or out) until `complete_publish_authorization`
    /// is called. Takes priority over `on_publish_cb` when both are set.
    pub on_publish_auth_cb:
        Option<fn(conn_id: u64, app: &str, stream_name: &str) -> AuthorizationResult>,
    /// Three-state play authorization; see [`Self::on_publish_auth_cb`].
    pub on_play_auth_cb:
        Option<fn(conn_id: u64, app: &str, stream_name: &str) -> AuthorizationResult>,
    /// C-ABI publish authorization callback plus its opaque context.
    pub(crate) c_publish_auth: CAuthState,
    /// C-ABI play authorization callback plus its opaque context.
    pub(crate) c_play_auth: CAuthState,
    /// Set while a `publish` request is waiting on `on_publish_auth_cb`
    /// (`Pending`) for a decision via `complete_publish_authorization`.
    pending_publish_auth: Option<PendingAuth>,
    /// Set while a `play` request is waiting on `on_play_auth_cb` (`Pending`)
    /// for a decision via `complete_play_authorization`.
    pending_play_auth: Option<PendingAuth>,
    /// Request ids this connection already answered or discarded, oldest first
    /// and bounded by [`Self::RESOLVED_AUTH_ID_MEMORY`]. A `publish` reusing one
    /// is refused: its completion could not be told apart from the one still
    /// owed for the earlier request with that id.
    resolved_publish_auth_ids: Vec<u64>,
    /// Same as [`Self::resolved_publish_auth_ids`], for `play` requests.
    resolved_play_auth_ids: Vec<u64>,
    /// Set when [`Self::reap_timed_out_pending_auth`] denied a `publish`
    /// request on the library's side. The reap is that request's terminal
    /// answer, so once set a new `publish` can never claim the freed slot --
    /// it would otherwise be authorized by the completion the reaped request
    /// is still waiting on, which is keyed only by `conn_id`. The seal is
    /// terminal for the connection as well: the reap tears the connection
    /// down, and [`Self::complete_publish_authorization`] leaves the seal set
    /// rather than lifting it.
    publish_auth_sealed: bool,
    /// Same as [`Self::publish_auth_sealed`], for `play` requests.
    play_auth_sealed: bool,
    /// Must return true before a parsed AMF3 Shared Object message is delivered
    /// to [`Self::on_shared_object_cb`]. When unset while `on_publish_cb` or
    /// `on_play_cb` is configured, inbound shared objects are dropped so a
    /// peer authorized only for publish/play cannot inject shared-object events.
    pub on_shared_object_auth_cb: Option<fn(conn_id: u64, so: &SharedObjectMessage) -> bool>,
    /// Fired for every parsed AMF3 Shared Object message (RTMP message type
    /// `0x10`) received on this connection. The library only delivers the
    /// parsed envelope -- multi-client attribute sync/persistence is left to
    /// the host application, consistent with this crate's "deliver the
    /// event, not the policy" design.
    pub on_shared_object_cb: Option<fn(conn_id: u64, so: &SharedObjectMessage)>,
    /// Must return true to allow `releaseStream` to force-evict *another*
    /// connection's publish-route claim for `stream_name` (e.g. reclaiming a
    /// route after a reconnecting encoder's old TCP session went stale but
    /// hasn't timed out yet). Unset (the default) makes `releaseStream` a
    /// no-op: unlike `on_media_cb`/`on_publish_cb`, this has no permissive
    /// default, since evicting a still-live publisher would otherwise let
    /// any authenticated peer hijack another connection's stream by name.
    pub on_release_stream_cb: Option<fn(conn_id: u64, app: &str, stream_name: &str) -> bool>,
    /// When set by the built-in server, enforces single-publisher-per-route.
    pub(crate) publish_routes: Option<PublishRouteRegistry>,
    /// Exact stream-name key currently held in `publish_routes` for this conn.
    /// Must be released on teardown even when `relay_key` later diverges from
    /// the RTMP publish name (librtmp2-server pins `relay_key` to the DB id).
    pub(crate) claimed_publish_route: Option<String>,
    /// Cache keys to evict after the publisher renames its stream.
    pub pending_cache_evictions: Vec<(String, String)>,
    /// Routes this connection abandoned via rename/teardown for which relay
    /// frames may still be queued (e.g. deferred by the server send budget).
    /// The built-in server consults this across poll ticks so an old-route
    /// frame cannot recreate the stream-cache entry its eviction removed.
    /// Entries are cleared when the connection queues fresh media for the
    /// route again. Bounded FIFO: once the cap is reached the oldest marker
    /// is dropped so the most recent abandonment is always recorded.
    pub(crate) abandoned_relay_routes: std::collections::VecDeque<(String, String)>,
    /// Last measured clientâ†”server RTT in milliseconds (RTMP UserControl ping).
    pub rtt_ms: f64,
    pending_pings: HashMap<u32, Instant>,
    /// Bytes flushed since `last_send_progress` was last advanced.
    send_progress_bytes: usize,
    /// Relayed media staged for [`Conn::send_staged_media`] this poll.
    staged_media_bytes: usize,
    /// Last time at least [`SEND_PROGRESS_BYTES`] reached the peer.
    last_send_progress: Option<Instant>,
    /// Last time the peer sent us any bytes.
    last_recv_progress: Option<Instant>,
    /// Since when queued output has waited with no byte reaching the socket.
    send_stalled_since: Option<Instant>,
    /// Ping queued in `send_buffer` but not yet fully flushed.
    queued_ping: Option<QueuedPing>,
    last_ping_sent: Option<Instant>,
    next_ping_token: u32,
    inbound_ping_responses: usize,
    inbound_ping_window_start: Option<Instant>,
    /// Retains the last frame payload delivered through `on_frame_cb` so
    /// `Frame.data` stays valid until the next callback on this connection.
    frame_cb_scratch: Vec<u8>,
    /// Set when `read_messages` stops because `MAX_MESSAGES_PER_READ` or
    /// `MAX_MESSAGES_PER_RECV` was hit while `recv_buffer` still holds
    /// complete, unprocessed messages -- as opposed to stopping because the
    /// buffer ran out of data. Callers must keep draining (e.g. via another
    /// `recv(&[])`) until this clears, or a batch that exceeds the budget can
    /// sit unprocessed until the peer happens to send more bytes.
    budget_exhausted: bool,
    /// Remaining sub-track work for the current `recv` batch (see
    /// [`MAX_TRACKS_PER_RECV`]).
    recv_track_budget: usize,
    /// Aggregate sub-tags still to dispatch after a track-budget or relay
    /// backpressure stop. The aggregate is one wire message and has already
    /// been consumed from the receive buffer, so its tail must survive until
    /// the host drains `pending_relay`.
    pending_aggregate: Option<PendingAggregate>,
    /// Start of the current "must become active" grace window: set when
    /// this inbound TCP session was accepted, and reset every time the
    /// session goes idle after publishing/playing (`FCUnpublish`,
    /// `deleteStream`, `closeStream`) so a legitimate client that stops and
    /// later republishes on the same connection gets a fresh window instead
    /// of being reaped for the unpublished gap. Used by
    /// [`Conn::session_setup_timed_out`].
    session_setup_started: Instant,
    /// E-RTMP caps agreed during connect (empty when legacy connect).
    pub negotiated_caps: NegotiatedCaps,
    /// Player-side buffer length from SetBufferLength user control (ms).
    pub buffer_length_ms: u32,
    /// `objectEncoding` from the client's connect, echoed in the `_result`.
    connect_object_encoding: f64,
    /// When this connection object was created (for close logging).
    created_at: Instant,
    /// Why the connection is being torn down; the first reason recorded wins
    /// and is logged once when the server reaps the connection.
    pub(crate) close_reason: Option<(crate::log::LogLevel, String)>,
}

impl Conn {
    /// Create a new connection in [`ConnState::TcpAccepted`].
    ///
    /// Buffers and the chunk registry start empty, the handshake is at
    /// `ServerWaitC0`, and no callbacks are installed. The built-in server uses
    /// this for every accepted socket; embedders driving the state machine
    /// themselves create one the same way.
    ///
    /// ```
    /// use librtmp2::session::conn::Conn;
    /// use librtmp2::types::ConnState;
    ///
    /// let conn = Conn::new();
    /// assert_eq!(conn.state, ConnState::TcpAccepted);
    /// assert!(conn.current_stream.is_none());
    /// ```
    pub fn new() -> Self {
        let mut chunk_reg = ChunkRegistry::new();
        chunk_reg.init();
        Self {
            state: ConnState::TcpAccepted,
            handshake: Handshake::default(),
            recv_buffer: Buffer::new(),
            send_buffer: Buffer::new(),
            chunk_reg,
            chunk_size: DEFAULT_CHUNK_SIZE,
            active_chunk_size: DEFAULT_CHUNK_SIZE,
            window_ack_size: 0,
            bytes_received: 0,
            bytes_at_last_ack: 0,
            media_bytes_received: 0,
            media_frames_received: 0,
            injected_media_bytes: 0,
            injected_media_bytes_total: 0,
            media_bytes_at_epoch_start: 0,
            media_frames_at_epoch_start: 0,
            injected_bytes_at_epoch_start: 0,
            teardown_grace_media_bytes_received: 0,
            teardown_grace_media_frames_received: 0,
            teardown_grace_injected_bytes: 0,
            publish_media_deadline_route: None,
            media_bytes_sent: 0,
            pause_grace_media_bytes_sent: 0,
            client_fd: crate::net::INVALID_SOCKET,
            conn_id: 0,
            remote_addr: String::new(),
            transport: None,
            app: String::new(),
            relay_key: String::new(),
            next_stream_id: 0,
            active_stream_count: 0,
            current_stream: None,
            connect_cb_fired: false,
            send_mutex: Mutex::new(()),
            pending_relay: Vec::new(),
            needs_init_frames: false,
            compact_media_headers: true,
            media_out_headers: MediaHeaderTracker::default(),
            relay_frames_dropped: 0,
            relay_congestion: None,
            last_init_replay_request: None,
            init_replay_deferred: false,
            detected_video_codec: None,
            detected_audio_codec: None,
            detected_video_width: None,
            detected_video_height: None,
            detected_video_framerate: None,
            detected_audio_sample_rate: None,
            detected_audio_channels: None,
            detected_hdr_info: None,
            relay_enabled: false,
            defer_media_relay: false,
            max_pending_relay_bytes: MAX_PENDING_RELAY_BYTES,
            on_frame_cb: None,
            on_media_cb: None,
            on_connect_cb: None,
            on_publish_cb: None,
            on_play_cb: None,
            on_publish_auth_cb: None,
            on_play_auth_cb: None,
            c_publish_auth: CAuthState::default(),
            c_play_auth: CAuthState::default(),
            pending_publish_auth: None,
            pending_play_auth: None,
            resolved_publish_auth_ids: Vec::new(),
            resolved_play_auth_ids: Vec::new(),
            publish_auth_sealed: false,
            play_auth_sealed: false,
            on_shared_object_auth_cb: None,
            on_shared_object_cb: None,
            on_release_stream_cb: None,
            publish_routes: None,
            claimed_publish_route: None,
            pending_cache_evictions: Vec::new(),
            abandoned_relay_routes: std::collections::VecDeque::new(),
            rtt_ms: 0.0,
            pending_pings: HashMap::new(),
            send_progress_bytes: 0,
            staged_media_bytes: 0,
            last_send_progress: None,
            last_recv_progress: None,
            send_stalled_since: None,
            queued_ping: None,
            last_ping_sent: None,
            next_ping_token: 1,
            inbound_ping_responses: 0,
            inbound_ping_window_start: None,
            frame_cb_scratch: Vec::new(),
            budget_exhausted: false,
            recv_track_budget: MAX_TRACKS_PER_RECV,
            pending_aggregate: None,
            session_setup_started: Instant::now(),
            negotiated_caps: NegotiatedCaps::default(),
            connect_object_encoding: 0.0,
            created_at: Instant::now(),
            close_reason: None,
            buffer_length_ms: 3000,
        }
    }

    /// True when socket media arrived since the current publish/idle epoch
    /// started. `media_bytes_received` is lifetime telemetry (embedders derive
    /// per-session totals from it), so the media deadline asks "since the epoch
    /// armed" rather than testing the counter against zero.
    fn received_media_in_current_epoch(&self) -> bool {
        self.media_bytes_received > self.media_bytes_at_epoch_start
            || self.media_frames_received > self.media_frames_at_epoch_start
    }

    /// True when media (socket or trusted inject) has arrived since the current
    /// publish-media deadline was armed. Uses lifetime counters so an
    /// `FCUnpublish`/`deleteStream` that clears the per-epoch counters does not
    /// hide activity that already happened during this publish session (an
    /// inject-only publisher's same-route republish must still re-arm).
    fn media_flowed_since_arm(&self) -> bool {
        self.media_bytes_received > self.media_bytes_at_epoch_start
            || self.media_frames_received > self.media_frames_at_epoch_start
            || self.injected_media_bytes_total > self.injected_bytes_at_epoch_start
    }

    /// True when no socket media and no trusted inject has arrived since the
    /// current publish/idle epoch armed, and [`PUBLISH_MEDIA_REQUIRED_TIMEOUT`]
    /// has since elapsed: the publish-media squat timer applies, rather than
    /// the longer setup timeout.
    fn publish_media_squat_expired(&self) -> bool {
        !self.received_media_in_current_epoch()
            && self.injected_media_bytes == 0
            && self.session_setup_started.elapsed() >= PUBLISH_MEDIA_REQUIRED_TIMEOUT
    }

    /// True when an inbound peer has held a connection slot without being an
    /// active publisher or player for longer than
    /// the 10 s session-setup timeout. Covers incomplete handshakes, post-
    /// `connect` idle sessions that only answer server pings, and sessions
    /// that stopped publishing/playing and haven't resumed within a fresh
    /// grace window (`session_setup_started` is reset on every such
    /// transition -- see `FCUnpublish`/`deleteStream`/`closeStream` in
    /// `handle_command`).
    ///
    /// # Examples
    ///
    /// ```
    /// use librtmp2::session::conn::Conn;
    ///
    /// let conn = Conn::new();
    /// // A freshly accepted connection is still inside its setup grace window.
    /// assert!(!conn.session_setup_timed_out());
    /// ```
    pub fn session_setup_timed_out(&self) -> bool {
        // A connection waiting on `on_publish_auth_cb`/`on_play_auth_cb` is
        // governed exclusively by `reap_timed_out_pending_auth`'s longer
        // `pending_auth_timeout` (15s by default) -- without this exemption
        // the generic 10s `RTMP_SESSION_SETUP_TIMEOUT` below would always
        // reap it first, since `reap_timed_out_pending_auth` runs before this
        // check on every poll tick and neither `is_publishing` nor
        // `is_playing` is set yet while the decision is in flight.
        if self.has_pending_authorization() {
            return false;
        }
        // `ConnState` only moves forward, so a peer that briefly published
        // (or played) and then unpublished before the deadline would stay
        // "exempt" forever if this checked `self.state`. Check the current
        // stream's active flags instead -- they're cleared on unpublish.
        let Some(stream) = self.current_stream.as_ref() else {
            // Inject-held claims can exist without `current_stream` (socket-less
            // inject path). Sustain while media has flowed; otherwise apply the
            // publish-media squat timer instead of the longer setup timeout.
            if self.claimed_publish_route.is_some() {
                return self.publish_media_squat_expired();
            }
            return self.session_setup_started.elapsed() >= RTMP_SESSION_SETUP_TIMEOUT;
        };
        // Publish role *or* an inject-held route claim must obey the media
        // squat timer. Otherwise an idle/inject Conn (or a player that somehow
        // held a claim) blocks socket publishers until TCP disconnect.
        let holding_inject_claim = self.claimed_publish_route.is_some();
        if stream.is_publishing || holding_inject_claim {
            // A peer that claims a publish route but never sends media can
            // otherwise squat the route indefinitely by keeping TCP alive.
            // Trusted injects count toward liveness without polluting socket
            // receive telemetry (`media_bytes_received`).
            return self.publish_media_squat_expired();
        }
        // Inject-only squatters (no publish role) must not hold a route
        // longer than a real publisher would without sending media.
        if self.claimed_publish_route.is_some() && self.publish_media_squat_expired() {
            return true;
        }
        if self.session_setup_started.elapsed() < RTMP_SESSION_SETUP_TIMEOUT {
            return false;
        }
        if stream.is_playing {
            // Paused players opt out of relay delivery, so they never hit the
            // slow-reader disconnect path. Unpaused viewers who have received
            // outbound relay are protected; squatters who issued play against a
            // dead route with zero relay must not hold slots forever.
            if !stream.paused && self.media_bytes_sent > 0 {
                return false;
            }
            return true;
        }
        true
    }

    #[cfg(test)]
    pub(crate) fn set_session_setup_started_for_test(&mut self, started: Instant) {
        self.session_setup_started = started;
    }

    #[cfg(test)]
    fn handle_message_for_test(&mut self, msg: &ChunkMessage, payload: &[u8]) -> Result<()> {
        let mut messages_budget = usize::MAX;
        self.handle_message(msg, payload, &mut messages_budget)
    }

    #[cfg(test)]
    fn handle_aggregate_for_test(
        &mut self,
        msg_stream_id: u32,
        base_timestamp: u32,
        payload: &[u8],
    ) -> Result<()> {
        self.handle_aggregate(msg_stream_id, base_timestamp, payload)
    }

    /// True if a `recv(&[])` pass would still make progress: complete
    /// messages are buffered past the per-call budget, or an aggregate tail is
    /// waiting to be dispatched. Callers (e.g. the server poll loop) should
    /// keep calling `recv(&[])` until this returns false so a batch larger
    /// than the budget doesn't stall waiting on the peer to send more bytes.
    ///
    /// A pending aggregate is checked against the same byte-cap rule the
    /// dispatch loop uses, so a queue that cannot take its next sub-tag
    /// reports `false` and the documented retry loop does not spin. The host
    /// drains relay frames, and the next call reports `true` again.
    ///
    /// # Examples
    ///
    /// ```
    /// use librtmp2::session::conn::Conn;
    ///
    /// let mut conn = Conn::new();
    /// // Nothing read yet, so no budget stop has been recorded.
    /// assert!(!conn.has_buffered_messages());
    ///
    /// // Draining with an empty slice starts a fresh batch.
    /// conn.recv(&[]).unwrap();
    /// assert!(!conn.has_buffered_messages());
    /// ```
    pub fn has_buffered_messages(&self) -> bool {
        let Some(pending) = self.pending_aggregate.as_ref() else {
            return self.budget_exhausted;
        };
        // Same byte-cap check the dispatch loop uses, for the next sub-tag.
        // A tail too short to carry a header is left to the resume, which
        // reports the protocol error.
        let next = pending
            .remaining
            .get(1..4)
            .map(|size| ((size[0] as usize) << 16) | ((size[1] as usize) << 8) | size[2] as usize);
        !self.relay_full() && next.is_none_or(|len| !self.relay_backpressured_for(len))
    }

    fn pending_relay_bytes(&self) -> usize {
        self.pending_relay
            .iter()
            .map(RelayFrame::retained_bytes)
            .sum()
    }

    /// Key used to route relayed media between publishers and players.
    ///
    /// # Examples
    ///
    /// ```
    /// use librtmp2::session::conn::Conn;
    ///
    /// let mut conn = Conn::new();
    /// conn.app = "live".to_string();
    /// conn.relay_key = "cam1".to_string();
    ///
    /// // A pinned relay key wins over the app/stream fallback.
    /// assert_eq!(conn.relay_route_key(), "cam1");
    /// ```
    pub fn relay_route_key(&self) -> String {
        self.relay_route_key_str().to_string()
    }

    /// Borrowing form of [`relay_route_key`](Self::relay_route_key) for
    /// comparisons on the relay fanout path, which runs once per player
    /// connection for every relayed frame â€” avoid the allocation there.
    ///
    /// # Examples
    ///
    /// ```
    /// use librtmp2::session::conn::Conn;
    ///
    /// let mut conn = Conn::new();
    /// conn.relay_key = "cam1".to_string();
    ///
    /// // The borrowed form avoids an allocation on the relay fan-out path.
    /// assert_eq!(conn.relay_route_key_str(), "cam1");
    /// ```
    pub fn relay_route_key_str(&self) -> &str {
        if !self.relay_key.is_empty() {
            return &self.relay_key;
        }
        self.current_stream
            .as_ref()
            .map(|s| s.name.as_str())
            .unwrap_or_default()
    }

    /// Whether this connection may exchange E-RTMP v2 multitrack containers.
    ///
    /// True when the peer did not request Enhanced RTMP at all (legacy RTMP has
    /// no multitrack concept to violate), or when both sides negotiated
    /// [`crate::types::CAPS_EX_MASK_MULTITRACK`]. Used to reject a multitrack
    /// container from a peer that did not agree to one.
    ///
    /// ```
    /// use librtmp2::session::conn::Conn;
    ///
    /// // A fresh connection has not negotiated Enhanced RTMP caps.
    /// let conn = Conn::new();
    /// assert!(conn.accepts_multitrack());
    /// ```
    pub fn accepts_multitrack(&self) -> bool {
        !self.negotiated_caps.has_caps_ex || self.negotiated_caps.multitrack_enabled
    }

    /// Queue eviction of the current publish route's cache key when
    /// `current_stream` is about to be repurposed or replaced while still
    /// marked as actively publishing (a fresh `createStream`, or switching
    /// to `play`, both abandon whatever was being published). Unlike a
    /// `publish` rename there is no new route to keep serving, so this
    /// always evicts when the connection was publishing. No-op otherwise.
    fn evict_active_publish_route(&mut self) {
        let was_publishing = self
            .current_stream
            .as_ref()
            .map(|s| s.is_publishing)
            .unwrap_or(false);
        if !was_publishing {
            // Idle/prior-epoch inject must not survive createStream / play /
            // FCUnpublish into a later empty publish's media deadline. A
            // connection-level inject can claim a route without ever
            // transitioning to Publishing, so release that claim here too or
            // the route stays unavailable to socket publishers until close.
            // Also evict any cache this idle inject wrote â€” a later publisher
            // on the same route must not inherit stale codec headers.
            let claimed_route = self.claimed_publish_route.clone();
            self.release_claimed_publish_route();
            if let Some(route_key) = claimed_route
                && !route_key.is_empty()
            {
                self.try_push_pending_cache_eviction(self.app.clone(), route_key);
            }
            self.injected_media_bytes = 0;
            return;
        }
        let claimed_route = self.claimed_publish_route.clone();
        self.release_claimed_publish_route();
        // Cached frames are keyed by whatever relay_route_key() was live at
        // the moment each frame was queued (see RelayFrame::stream_name), so
        // if an integrator pins relay_key after the route was claimed, cache
        // entries can exist under both the originally claimed key and the
        // current one. Evict both to avoid leaving either behind.
        let live_route_key = self.relay_route_key();
        let mut evicted = std::collections::HashSet::new();
        for route_key in [claimed_route, Some(live_route_key)].into_iter().flatten() {
            if !route_key.is_empty() && evicted.insert(route_key.clone()) {
                self.try_push_pending_cache_eviction(self.app.clone(), route_key);
            }
        }
        self.clear_detected_stream_metadata();
        self.injected_media_bytes = 0;
    }

    fn release_claimed_publish_route(&mut self) {
        if let Some(claimed) = self.claimed_publish_route.take() {
            if let Some(routes) = self.publish_routes.as_ref() {
                routes.release(self.conn_id, &self.app, &claimed);
            }
        }
    }

    fn try_push_pending_cache_eviction(&mut self, app: String, route_key: String) {
        if self.pending_cache_evictions.len() >= MAX_PENDING_CACHE_EVICTIONS {
            // The queue is bounded, so one entry has to go. Drop the oldest
            // queued key rather than this newest one: a peer that renames many
            // times inside a single poll must never be able to suppress the
            // eviction of the route it abandons last, which would leave its
            // cached init frames behind for the next publisher of that route.
            // The displaced key is recorded as abandoned so frames still
            // queued for it cannot recreate the cache entry in a later poll.
            if let Some((old_app, old_route)) = self.pending_cache_evictions.first().cloned() {
                self.pending_cache_evictions.remove(0);
                self.note_abandoned_relay_route(old_app, old_route);
            }
        }
        self.pending_cache_evictions.push((app, route_key));
    }

    fn push_pending_cache_eviction(&mut self, app: String, route_key: String) -> Result<()> {
        if self.pending_cache_evictions.len() >= MAX_PENDING_CACHE_EVICTIONS {
            return Err(ErrorCode::Protocol);
        }
        self.pending_cache_evictions.push((app, route_key));
        Ok(())
    }

    /// Record that `route` was abandoned so a still-queued (budget-deferred)
    /// frame for it is not cached on a later poll. Capped so a peer that
    /// renames many times cannot grow this set without bound: once the cap is
    /// reached the oldest marker is dropped so the newest is always recorded.
    /// The dropped marker takes any budget-deferred frames still queued for
    /// its route with it â€” without the marker, processing one of those later
    /// would treat the abandoned route as live and recreate the cache entry
    /// its abandonment evicted.
    pub(crate) fn note_abandoned_relay_route(&mut self, app: String, route: String) {
        self.abandoned_relay_routes
            .retain(|(a, r)| !(a == &app && r == &route));
        if self.abandoned_relay_routes.len() >= MAX_PENDING_CACHE_EVICTIONS
            && let Some((old_app, old_route)) = self.abandoned_relay_routes.pop_front()
        {
            // The evicted route's cache is already gone, so discarding its
            // frames preserves the abandonment invariant instead of letting
            // one of them resurrect the entry on a later poll.
            self.pending_relay
                .retain(|f| !(f.app == old_app && f.stream_name == old_route));
        }
        self.abandoned_relay_routes.push_back((app, route));
    }

    /// Stop relaying a publish route this connection no longer owns in the
    /// shared registry (e.g. after another peer's authorized `releaseStream`).
    /// Does not call `routes.release` â€” the map entry is already absent or
    /// held by someone else.
    ///
    /// The publish role is cleared and the setup timer restarted: keeping
    /// `is_publishing` set made every liveness timer treat the connection as
    /// a live publisher (media kept flowing into the ignored branch), so a
    /// displaced publisher that kept sending was never reaped and could pin
    /// its per-address connection slots indefinitely.
    pub(crate) fn detach_lost_publish_route(&mut self) {
        let Some(claimed) = self.claimed_publish_route.take() else {
            return;
        };
        self.relay_enabled = false;
        if let Some(stream) = self.current_stream.as_mut() {
            stream.is_publishing = false;
        }
        self.session_setup_started = Instant::now();
        // Do not rebase the publish-media epoch counters here: they belong to
        // `complete_publish_authorized`, which re-arms them when a same-route
        // republish follows media. Rebasing made `media_flowed_since_arm()`
        // false and inherited this detach instant as the new squat deadline.
        let app = self.app.clone();
        // Frames are keyed by `relay_route_key()` at queue time â€” after an
        // integrator pins `relay_key`, that can differ from the claimed name.
        let live = self.relay_route_key();
        self.pending_relay
            .retain(|f| !(f.app == app && (f.stream_name == claimed || f.stream_name == live)));
        let mut evicted = std::collections::HashSet::new();
        for route_key in [claimed, live] {
            if !route_key.is_empty() && evicted.insert(route_key.clone()) {
                self.try_push_pending_cache_eviction(app.clone(), route_key);
            }
        }
    }

    pub(crate) fn relay_route_abandoned(&self, app: &str, route: &str) -> bool {
        self.abandoned_relay_routes
            .iter()
            .any(|(a, r)| a == app && r == route)
    }

    fn claim_publish_route(&mut self, stream: &str) -> PublishRouteClaimOutcome {
        let claimed = match self.publish_routes.as_ref() {
            Some(routes) => routes.claim(self.conn_id, &self.app, stream),
            None => {
                self.claimed_publish_route = Some(stream.to_string());
                return PublishRouteClaimOutcome::Claimed;
            }
        };
        if !claimed {
            return PublishRouteClaimOutcome::Contended;
        }
        match self.claimed_publish_route.take() {
            Some(prev) if prev == stream => self.claimed_publish_route = Some(prev),
            Some(prev) => {
                if let Some(routes) = self.publish_routes.as_ref() {
                    routes.release(self.conn_id, &self.app, &prev);
                }
                // Mirror the publish-rename path: free the old route's init
                // cache so a later publisher on `prev` cannot inherit stale
                // codec headers from this connection.
                if !prev.is_empty()
                    && self
                        .push_pending_cache_eviction(self.app.clone(), prev.clone())
                        .is_err()
                {
                    if let Some(routes) = self.publish_routes.as_ref() {
                        routes.release(self.conn_id, &self.app, stream);
                        let _ = routes.claim(self.conn_id, &self.app, &prev);
                    }
                    self.claimed_publish_route = Some(prev);
                    return PublishRouteClaimOutcome::EvictionQueueFull;
                }
                self.claimed_publish_route = Some(stream.to_string());
            }
            None => self.claimed_publish_route = Some(stream.to_string()),
        }
        PublishRouteClaimOutcome::Claimed
    }

    fn clear_detected_stream_metadata(&mut self) {
        self.detected_video_codec = None;
        self.detected_audio_codec = None;
        self.detected_video_width = None;
        self.detected_video_height = None;
        self.detected_video_framerate = None;
        self.detected_audio_sample_rate = None;
        self.detected_audio_channels = None;
        self.detected_hdr_info = None;
    }

    fn publishing_metadata_allowed(&self, msg_stream_id: u32) -> bool {
        let expected_stream_id = self
            .current_stream
            .as_ref()
            .filter(|s| s.is_publishing)
            .map(|s| s.stream_id)
            .unwrap_or(0);
        msg_stream_id == expected_stream_id && expected_stream_id != 0
    }

    fn handle_publisher_data_message(
        &mut self,
        msg_stream_id: u32,
        timestamp: u32,
        payload: &[u8],
    ) -> Result<()> {
        if !self.publishing_metadata_allowed(msg_stream_id) {
            return Ok(());
        }
        let relay_metadata = is_on_metadata_payload(payload)
            && self.relay_enabled
            // Same invariant as `is_active_publisher_stream`: while a rename /
            // republish decision is Pending the connection still holds the old
            // route, and every audio/video frame on it is dropped. Relaying
            // `onMetaData` to the old route's players during that window would
            // keep re-announcing a stream whose media has already stopped.
            && !self.has_pending_publish_authorization()
            && self
                .current_stream
                .as_ref()
                .map(|s| s.is_publishing)
                .unwrap_or(false);
        if relay_metadata && !self.media_allowed(FrameType::Script, None) {
            return Err(ErrorCode::Auth);
        }
        self.handle_data_message(payload)?;
        if relay_metadata {
            if let Some(cb) = self.on_frame_cb {
                self.frame_cb_scratch.clear();
                self.frame_cb_scratch.extend_from_slice(payload);
                let frame = Frame {
                    frame_type: FrameType::Script,
                    timestamp,
                    size: self.frame_cb_scratch.len() as u32,
                    data: self.frame_cb_scratch.as_ptr(),
                    is_metadata: 1,
                    ..Default::default()
                };
                cb(&frame);
            }
            self.queue_relay_frame(FrameType::Script, timestamp, payload, payload)?;
        }
        Ok(())
    }

    /// Inject media into this connection's pending relay queue as if it were
    /// published locally.
    ///
    /// Uses the same ModEx-normalize + `queue_relay_frame` path as inbound
    /// publisher media, but skips `on_media_cb` / `on_frame_cb` (integrator-
    /// trusted). Does not require `relay_enabled`. Rejects playing-only
    /// connections so inject cannot squat publish routes from a player session.
    ///
    /// # Examples
    ///
    /// ```
    /// use librtmp2::session::conn::Conn;
    /// use librtmp2::types::FrameType;
    ///
    /// let mut conn = Conn::new();
    /// // Routed by app name plus relay key. With no pinned
    /// // relay_key the key comes from the current stream.
    /// conn.app = "live".to_string();
    /// conn.relay_key = "cam1".to_string();
    ///
    /// conn.inject_relay_frame(FrameType::Video, 0, &[0x17, 0x01]).unwrap();
    /// assert_eq!(conn.pending_relay.len(), 1);
    /// assert_eq!(conn.pending_relay[0].frame_type, FrameType::Video);
    /// ```
    pub fn inject_relay_frame(
        &mut self,
        frame_type: FrameType,
        timestamp: u32,
        payload: &[u8],
    ) -> Result<()> {
        let max_len = self.chunk_reg.max_msg_length.min(RTMP_WIRE_MAX_MSG_LENGTH) as usize;
        if payload.len() > max_len {
            return Err(ErrorCode::Internal);
        }
        if let Some(stream) = self.current_stream.as_ref() {
            if stream.is_playing && !stream.is_publishing {
                return Err(ErrorCode::Internal);
            }
        }
        let stream_name = self.relay_route_key();
        if self.app.is_empty() || stream_name.is_empty() {
            return Err(ErrorCode::Internal);
        }
        if self.app.len() > 1024 || stream_name.len() > 1024 {
            return Err(ErrorCode::Internal);
        }
        let previous_claim = self.claimed_publish_route.clone();
        let eviction_len_before = self.pending_cache_evictions.len();
        let already_owned_route =
            self.claimed_publish_route.as_deref() == Some(stream_name.as_str());
        if self.claim_publish_route(&stream_name) != PublishRouteClaimOutcome::Claimed {
            // `relay_route_key()` prefers `relay_key`. If an integrator pointed
            // it at a contended route, restore it to the still-held claim so
            // later socket media cannot snapshot an unclaimed key.
            if let Some(ref claimed) = self.claimed_publish_route {
                self.relay_key = claimed.clone();
            }
            return Err(ErrorCode::Internal);
        }
        // Always peel ModEx wrappers before cache classification, as
        // `handle_media_frame` does: gating on the negotiated `caps_ex_mask`
        // would let an injector smuggle wrapper extension bytes past the
        // init-cache / DeliveryHint codec detection.
        let normalized =
            normalize_modex_payload_with_frame_type(payload, CAPS_EX_MASK_MODEX, frame_type);
        if let Err(e) = self.queue_relay_frame(frame_type, timestamp, payload, normalized.as_ref())
        {
            // Don't let a rejected frame (e.g. over the pending-byte budget)
            // leave a route claimed that this connection never actually
            // delivered anything on â€” that would block a real publisher.
            // Only roll back a claim/switch we just took; a claim already held
            // from an earlier successful inject on the same route stays intact.
            // On a failed route switch, restore the previous claim and undo the
            // cache-eviction marker so the active feed is not abandoned.
            if !already_owned_route {
                self.release_claimed_publish_route();
                self.pending_cache_evictions.truncate(eviction_len_before);
                if let Some(prev) = previous_claim {
                    if let Some(routes) = self.publish_routes.as_ref() {
                        let _ = routes.claim(self.conn_id, &self.app, &prev);
                    }
                    self.claimed_publish_route = Some(prev.clone());
                    // Keep relay_route_key() aligned with the restored claim so
                    // socket media cannot queue under the rejected key B.
                    self.relay_key = prev;
                }
            }
            return Err(e);
        }
        // Count all successful injects (AV + script/metadata) as publisher
        // activity for squat timeout and deferred-relay drain/export. Script
        // and metadata never touch socket receive telemetry, but they must
        // still wake `Server::process_connections` when `defer_media_relay`
        // holds `relay_enabled` off.
        self.injected_media_bytes = self
            .injected_media_bytes
            .saturating_add((payload.len() as u64).max(1));
        self.injected_media_bytes_total = self
            .injected_media_bytes_total
            .saturating_add((payload.len() as u64).max(1));
        Ok(())
    }

    fn queue_relay_frame(
        &mut self,
        frame_type: FrameType,
        timestamp: u32,
        payload: &[u8],
        cache_payload: &[u8],
    ) -> Result<()> {
        let max_len = self.chunk_reg.max_msg_length.min(RTMP_WIRE_MAX_MSG_LENGTH) as usize;
        if payload.len() > max_len {
            return Err(ErrorCode::Internal);
        }
        let cache_payload = if cache_payload.len() == payload.len()
            && std::ptr::eq(cache_payload.as_ptr(), payload.as_ptr())
        {
            None
        } else {
            Some(cache_payload.to_vec())
        };
        let app = self.app.clone();
        let stream_name = self.relay_route_key();
        let retained_bytes = payload
            .len()
            .saturating_add(
                cache_payload
                    .as_ref()
                    .map(|payload| payload.len())
                    .unwrap_or(0),
            )
            .saturating_add(app.len())
            .saturating_add(stream_name.len());
        if self.pending_relay.len() >= MAX_PENDING_RELAY_FRAMES
            || self.pending_relay_bytes().saturating_add(retained_bytes)
                > self.max_pending_relay_bytes
        {
            return Err(ErrorCode::Internal);
        }
        // Fresh media on this route re-establishes ownership; it is only
        // "abandoned" while no new frames for it are being produced.
        if !self.abandoned_relay_routes.is_empty() {
            self.abandoned_relay_routes
                .retain(|(a, r)| !(a == &app && r == &stream_name));
        }
        self.pending_relay.push(RelayFrame {
            frame_type,
            timestamp,
            payload: payload.to_vec(),
            cache_payload,
            app,
            stream_name,
            publisher_conn_id: self.conn_id,
        });
        Ok(())
    }

    fn media_allowed(&self, frame_type: FrameType, codec: Option<&str>) -> bool {
        let Some(cb) = self.on_media_cb else {
            return true;
        };
        // Unknown codec identity must not bypass deny-list policies by appearing
        // as `None` when the frame is otherwise valid publisher media.
        if matches!(frame_type, FrameType::Video | FrameType::Audio) && codec.is_none() {
            return false;
        }
        cb(self.conn_id, frame_type, codec)
    }

    /// Request a one-shot init-frame replay for a playing client,
    /// rate-limited so rapid play-route changes cannot amplify cached data.
    fn request_init_replay(&mut self) {
        let now = Instant::now();
        if self
            .last_init_replay_request
            .is_some_and(|last| now.duration_since(last) < INIT_REPLAY_COOLDOWN)
        {
            // Defer instead of dropping: the server's replay gate re-arms this
            // once the cooldown elapses, so the new route still receives its
            // cached init frames.
            self.init_replay_deferred = true;
            return;
        }
        self.last_init_replay_request = Some(now);
        self.init_replay_deferred = false;
        self.needs_init_frames = true;
    }

    /// Re-arm a replay request that [`INIT_REPLAY_COOLDOWN`] suppressed, once
    /// the cooldown has elapsed. A replay already pending targets the current
    /// route, so it serves the deferred request as well.
    pub(crate) fn rearm_deferred_init_replay(&mut self) {
        if !self.init_replay_deferred {
            return;
        }
        if self.needs_init_frames {
            self.init_replay_deferred = false;
            return;
        }
        let now = Instant::now();
        if self
            .last_init_replay_request
            .is_some_and(|last| now.duration_since(last) < INIT_REPLAY_COOLDOWN)
        {
            return;
        }
        self.last_init_replay_request = Some(now);
        self.needs_init_frames = true;
        self.init_replay_deferred = false;
    }

    /// Whether `msg_stream_id` is this connection's own active publish stream,
    /// ignoring whether relay delivery is currently enabled. A pending
    /// *publish* authorization is excluded: a republish on an already-publishing
    /// connection (e.g. a stream rename) leaves `stream.is_publishing` set
    /// while the new decision is `Pending` -- without this check inbound media
    /// would keep being relayed under the still-active old authorization
    /// instead of stopping until the new one resolves. A pending *play*
    /// decision does not gate publisher media: it cannot revoke the publish
    /// authorization this connection already holds, and `complete_play_authorized`
    /// withdraws an in-flight publish request before taking the session over.
    fn is_publisher_stream(&self, msg_stream_id: u32) -> bool {
        !self.has_pending_publish_authorization()
            && self
                .current_stream
                .as_ref()
                .is_some_and(|stream| stream.is_publishing && stream.stream_id == msg_stream_id)
    }

    fn is_active_publisher_stream(&self, msg_stream_id: u32) -> bool {
        self.relay_enabled && self.is_publisher_stream(msg_stream_id)
    }

    /// Grant teardown grace only for media not consumed by an earlier reset.
    ///
    /// Rebases only the teardown-grace snapshots: `media_bytes_at_epoch_start`
    /// and `injected_bytes_at_epoch_start` are owned by
    /// [`Self::complete_publish_authorized`] and must keep describing the media
    /// that flowed during the publish session this teardown ends. Rebasing them
    /// here made `media_flowed_since_arm()` false, so a same-route republish
    /// after media could not start a fresh publish-media window and inherited
    /// the teardown-instant squat deadline.
    fn teardown_refreshes_setup_timer(&mut self) -> bool {
        let media_since_last_grant = self.media_bytes_received
            > self.teardown_grace_media_bytes_received
            || self.media_frames_received > self.teardown_grace_media_frames_received
            || self.injected_media_bytes_total > self.teardown_grace_injected_bytes;
        if !media_since_last_grant && self.media_bytes_sent <= self.pause_grace_media_bytes_sent {
            return false;
        }
        self.teardown_grace_media_bytes_received = self.media_bytes_received;
        self.teardown_grace_media_frames_received = self.media_frames_received;
        self.teardown_grace_injected_bytes = self.injected_media_bytes_total;
        self.pause_grace_media_bytes_sent = self.media_bytes_sent;
        true
    }

    fn authorize_media_frame(
        &self,
        frame_type: FrameType,
        parse_payload: &[u8],
        current_codec: Option<&str>,
        is_multitrack: bool,
    ) -> Result<usize> {
        // Without an authorization callback there is no per-track auth work,
        // but the frame still counts against the per-recv track budget.
        if self.on_media_cb.is_none() {
            return Ok(1);
        }

        if !is_multitrack {
            return if self.media_allowed(frame_type, current_codec) {
                Ok(1)
            } else {
                Err(ErrorCode::Auth)
            };
        }

        // A `ManyTracksManyCodecs` container can carry a different codec per
        // track; checking only the first codec would allow a later disallowed
        // codec to bypass authorization. Every track of a message that already
        // arrived is authorized; the per-recv *message* budget is charged once
        // per message by `handle_message`, while the *track* work is bounded by
        // `MAX_TRACKS_PER_RECV` after this frame completes.
        let mut auth_denied = false;
        let mut tracks = 0usize;
        let tracks_valid = foreach_track(frame_type, parse_payload, |track| {
            if auth_denied {
                return;
            }
            tracks += 1;
            let track_codec = media_fourcc_auth_label(&track.fourcc);
            if !self.media_allowed(frame_type, track_codec.as_deref()) {
                auth_denied = true;
            }
        });
        if !tracks_valid {
            return Err(ErrorCode::Protocol);
        }
        if auth_denied {
            return Err(ErrorCode::Auth);
        }
        Ok(tracks.max(1))
    }

    fn update_detected_media_metadata(
        &mut self,
        frame_type: FrameType,
        current_codec: Option<&str>,
        is_multitrack: bool,
        parse_payload: &[u8],
    ) {
        // Only pin the detected codec once the frame has cleared
        // authorization, so a rejected frame's codec never lingers for
        // telemetry readers.
        match frame_type {
            FrameType::Video if self.detected_video_codec.is_none() => {
                // A VideoCommand frame has no codec FourCC: `detect_video_codec`
                // reports the non-`None` command label so a media hook cannot
                // auto-deny it, but it must not pin the detected codec -- a
                // later real sequence header still has to fill this in.
                if current_codec != Some(VIDEO_COMMAND_CODEC_LABEL) {
                    self.detected_video_codec = current_codec.map(str::to_owned);
                }
            }
            FrameType::Audio if self.detected_audio_codec.is_none() => {
                // A silence message has no codec; do not pin the stats codec
                // to the synthetic label. A later real audio frame fills it.
                if current_codec != Some(AUDIO_SILENCE_CODEC_LABEL) {
                    self.detected_audio_codec = current_codec.map(str::to_owned);
                }
            }
            _ => {}
        }

        if frame_type == FrameType::Video && !is_multitrack {
            if let Some(color_info) = parse_video_metadata_hdr(parse_payload) {
                self.detected_hdr_info = Some(color_info);
            }
        }
    }

    fn dispatch_media_frame_callbacks(
        &mut self,
        frame_type: FrameType,
        timestamp: u32,
        parse_payload: &[u8],
        is_multitrack: bool,
    ) -> Result<usize> {
        let cb = self.on_frame_cb;
        // Count the tracks actually visited: with `on_media_cb` unset the
        // authorization pass charges one unit per *message*, while this pass
        // still walks (and dispatches) every track of a multi-track container.
        // The caller charges the difference so the per-recv track budget bounds
        // the real work instead of only the auth path.
        let mut tracks = 0usize;
        let parsed_multitrack = foreach_track(frame_type, parse_payload, |track| {
            tracks += 1;
            if let Some(cb) = cb {
                self.invoke_multitrack_on_frame_cb(
                    cb,
                    frame_type,
                    timestamp,
                    track.track_id,
                    track.fourcc,
                    track.packet_type,
                    track.video_frame_type,
                    track.payload,
                );
            }
        });

        if is_multitrack {
            if !parsed_multitrack {
                return Err(ErrorCode::Protocol);
            }
            return Ok(tracks.max(1));
        }

        if let Some(cb) = cb {
            self.invoke_on_frame_cb(cb, frame_type, timestamp, u8::MAX, parse_payload);
        }
        Ok(1)
    }

    fn handle_media_frame(
        &mut self,
        msg_stream_id: u32,
        frame_type: FrameType,
        timestamp: u32,
        payload: &[u8],
        // Kept for the call-site contract; per-sub-track work is no longer
        // charged against the per-recv message budget, so a wide container can
        // neither fail the connection nor truncate a following aggregate
        // sub-tag.
        _messages_budget: Option<&mut usize>,
    ) -> Result<()> {
        if !self.is_active_publisher_stream(msg_stream_id) {
            // A publisher whose relay is still deferred (`relay_enabled` is
            // false until the integrator's post-auth bookkeeping completes)
            // must not look like a silent route squatter: count socket media
            // from this connection's own publishing stream even while relay
            // delivery stays gated, so `publish_media_squat_expired` sees the
            // publisher is alive. Pending authorizations are excluded above.
            if self.is_publisher_stream(msg_stream_id) {
                self.media_bytes_received = self
                    .media_bytes_received
                    .saturating_add(payload.len() as u64);
                self.media_frames_received = self.media_frames_received.saturating_add(1);
            }
            return Ok(());
        }

        // Always peel ModEx wrappers for codec authorization and callbacks.
        // Gating on negotiated `caps_ex_mask` let publishers craft ModEx
        // frames whose extension bytes spell an allowed FourCC while relaying
        // a different inner codec to players.
        let normalized_payload =
            normalize_modex_payload_with_frame_type(payload, CAPS_EX_MASK_MODEX, frame_type);
        let parse_payload = normalized_payload.as_ref();
        let current_codec = match frame_type {
            FrameType::Video => detect_video_codec(parse_payload),
            FrameType::Audio => detect_audio_codec(parse_payload),
            _ => None,
        };
        let is_multitrack = is_multitrack_container(frame_type, parse_payload);

        let track_work = self.authorize_media_frame(
            frame_type,
            parse_payload,
            current_codec.as_deref(),
            is_multitrack,
        )?;
        self.recv_track_budget = self.recv_track_budget.saturating_sub(track_work);
        self.update_detected_media_metadata(
            frame_type,
            current_codec.as_deref(),
            is_multitrack,
            parse_payload,
        );

        self.media_bytes_received = self
            .media_bytes_received
            .saturating_add(payload.len() as u64);
        self.media_frames_received = self.media_frames_received.saturating_add(1);
        let dispatched = self.dispatch_media_frame_callbacks(
            frame_type,
            timestamp,
            parse_payload,
            is_multitrack,
        )?;
        // The authorization pass already charged `track_work` (one unit when
        // no auth callback is installed). Charge whatever the dispatch pass
        // visited on top of that, so a wide container without an auth callback
        // cannot perform a million track callbacks per recv batch.
        let extra_work = dispatched.saturating_sub(track_work);
        self.recv_track_budget = self.recv_track_budget.saturating_sub(extra_work);

        if self
            .queue_relay_frame(frame_type, timestamp, payload, parse_payload)
            .is_err()
        {
            return Err(ErrorCode::Internal);
        }
        Ok(())
    }

    /// Unpack an RTMP Aggregate message (type 0x16) into its constituent FLV
    /// sub-tags and route each audio/video sub-tag through the same relay path
    /// as a standalone `RTMP_MSG_AUDIO`/`RTMP_MSG_VIDEO` message.
    ///
    /// Each sub-tag is `tag_type(1) + data_size(3) + timestamp(3) + timestamp_ext(1)
    /// + stream_id(3) + data(data_size) + prev_tag_size(4)`. Sub-tag timestamps are
    /// relative to the first sub-tag's timestamp; that delta is added to the
    /// aggregate message's own chunk timestamp per the FLV/RTMP aggregate spec.
    fn handle_aggregate(
        &mut self,
        msg_stream_id: u32,
        base_timestamp: u32,
        payload: &[u8],
    ) -> Result<()> {
        self.dispatch_aggregate(msg_stream_id, base_timestamp, payload, false, 0, 0)
    }

    /// Continue an aggregate that stopped at the track budget or relay
    /// backpressure. Returns `Ok(())` with `pending_aggregate` still set when
    /// the host must drain `pending_relay` before more sub-tags can run.
    fn resume_pending_aggregate(&mut self) -> Result<()> {
        let Some(pending) = self.pending_aggregate.take() else {
            return Ok(());
        };
        self.dispatch_aggregate(
            pending.msg_stream_id,
            pending.base_timestamp,
            &pending.remaining,
            pending.have_base,
            pending.sub_base_ts,
            pending.subtags,
        )
    }

    /// True when the relay queue is at one of its caps.
    fn relay_full(&self) -> bool {
        self.pending_relay.len() >= MAX_PENDING_RELAY_FRAMES
            || self.pending_relay_bytes() >= self.max_pending_relay_bytes
    }

    /// True when the next relay frame of `payload_len` bytes cannot be queued.
    /// The check includes that frame's retained size, not just current usage,
    /// so a frame that fits an empty queue is deferred instead of making
    /// `queue_relay_frame` fail and tear down the connection.
    fn relay_backpressured_for(&self, payload_len: usize) -> bool {
        let route_len = self
            .app
            .len()
            .saturating_add(self.relay_route_key_str().len())
            .saturating_add(32);
        // Payload plus the normalized cache payload in the worst case.
        let retained = payload_len.saturating_mul(2).saturating_add(route_len);
        if retained > self.max_pending_relay_bytes {
            // It cannot fit even an empty queue: let `queue_relay_frame`
            // report the permanent overflow instead of deferring forever.
            return false;
        }
        self.relay_full()
            || self.pending_relay_bytes().saturating_add(retained) > self.max_pending_relay_bytes
    }

    fn dispatch_aggregate(
        &mut self,
        msg_stream_id: u32,
        base_timestamp: u32,
        payload: &[u8],
        mut have_base: bool,
        mut sub_base_ts: u32,
        mut subtags: usize,
    ) -> Result<()> {
        let mut pos = 0;

        while pos + 11 <= payload.len() {
            if subtags >= MAX_AGGREGATE_SUBTAGS {
                return Err(ErrorCode::Protocol);
            }

            let tag_type = payload[pos];
            let data_size = ((payload[pos + 1] as u32) << 16)
                | ((payload[pos + 2] as u32) << 8)
                | (payload[pos + 3] as u32);
            let ts = ((payload[pos + 4] as u32) << 16)
                | ((payload[pos + 5] as u32) << 8)
                | (payload[pos + 6] as u32)
                | ((payload[pos + 7] as u32) << 24);

            let body = pos + 11;
            let data_size = data_size as usize;
            if body + data_size > payload.len() {
                return Err(ErrorCode::Protocol);
            }
            // A zero-length audio sub-tag is the RTMP audio-silence message
            // (a zero-length audio payload without an AudioTagHeader), which
            // the standalone media path accepts and relays. Rejecting it here
            // made a conforming aggregate tear down the whole publisher
            // session. Other zero-length sub-tags remain rejected: an empty
            // video/data tag is not a valid message, and the loop's
            // MAX_AGGREGATE_SUBTAGS bound already caps the work an attacker
            // can pack into the container.
            if data_size == 0 && tag_type != msg_dispatch::RTMP_MSG_AUDIO {
                return Err(ErrorCode::Protocol);
            }
            // An aggregate is one wire message, but its sub-tags are real
            // work. Stop at the shared track budget or when the relay queue
            // cannot hold this frame, and keep the unprocessed tail for the
            // next batch; the aggregate has already been consumed from
            // `recv_buffer`.
            let tag_payload = &payload[body..body + data_size];
            if self.recv_track_budget == 0 || self.relay_backpressured_for(tag_payload.len()) {
                self.pending_aggregate = Some(PendingAggregate {
                    msg_stream_id,
                    base_timestamp,
                    remaining: payload[pos..].to_vec(),
                    have_base,
                    sub_base_ts,
                    subtags,
                });
                return Ok(());
            }
            subtags += 1;

            if !have_base {
                sub_base_ts = ts;
                have_base = true;
            }
            // Use wrapping arithmetic: a sub-tag ts less than the first sub-tag's
            // ts (malformed but possible) must not panic in debug or silently
            // wrap in an unexpected direction in release.
            let out_ts = base_timestamp.wrapping_add(ts.wrapping_sub(sub_base_ts));

            let budget_before = self.recv_track_budget;
            match tag_type {
                msg_dispatch::RTMP_MSG_AUDIO => {
                    self.handle_media_frame(
                        msg_stream_id,
                        FrameType::Audio,
                        out_ts,
                        tag_payload,
                        None,
                    )?;
                }
                msg_dispatch::RTMP_MSG_VIDEO => {
                    self.handle_media_frame(
                        msg_stream_id,
                        FrameType::Video,
                        out_ts,
                        tag_payload,
                        None,
                    )?;
                }
                msg_dispatch::RTMP_MSG_AMF0_DATA => {
                    // Metadata parsing and allocation are not charged by
                    // `handle_media_frame`; charge them here.
                    self.recv_track_budget = self.recv_track_budget.saturating_sub(1);
                    self.handle_publisher_data_message(msg_stream_id, out_ts, tag_payload)?;
                }
                _ => {
                    self.recv_track_budget = self.recv_track_budget.saturating_sub(1);
                }
            }
            // A media sub-tag on a non-active stream returns without charging.
            // Every sub-tag still costs at least one unit of shared work.
            if matches!(
                tag_type,
                msg_dispatch::RTMP_MSG_AUDIO | msg_dispatch::RTMP_MSG_VIDEO
            ) && self.recv_track_budget == budget_before
            {
                self.recv_track_budget = self.recv_track_budget.saturating_sub(1);
            }

            pos = body + data_size + 4;
        }

        Ok(())
    }

    /// `conn <id> [<addr>]` prefix for log lines about this connection.
    pub(crate) fn log_peer(&self) -> String {
        format!("RTMP conn {} [{}]", self.conn_id, self.remote_addr)
    }

    /// Record why this connection is closing. The first reason wins, so the
    /// root cause is not overwritten by follow-up failures during teardown.
    pub(crate) fn set_close_reason(
        &mut self,
        level: crate::log::LogLevel,
        reason: impl Into<String>,
    ) {
        if self.close_reason.is_none() {
            self.close_reason = Some((level, reason.into()));
        }
    }

    /// Log the connection teardown once, with the recorded close reason.
    pub(crate) fn log_close(&mut self) {
        let (level, reason) = self
            .close_reason
            .take()
            .unwrap_or((crate::log::LogLevel::Debug, "closed by server".to_string()));
        crate::log::log(
            level,
            file!(),
            line!(),
            format_args!(
                "{}: closed in state {:?} after {} ms: {}",
                self.log_peer(),
                self.state,
                self.created_at.elapsed().as_millis(),
                reason
            ),
        );
    }

    /// The socket handle backing this connection, or
    /// [`crate::net::INVALID_SOCKET`] once it is disconnected.
    ///
    /// The transport owns the socket; the value is for diagnostics and for
    /// registering the connection with an external readiness loop.
    ///
    /// # Examples
    ///
    /// ```
    /// use librtmp2::net::INVALID_SOCKET;
    /// use librtmp2::session::conn::Conn;
    ///
    /// // A connection that never had a transport reports the invalid handle.
    /// let conn = Conn::new();
    /// assert_eq!(conn.get_fd(), INVALID_SOCKET);
    /// ```
    pub fn get_fd(&self) -> crate::net::RawSocket {
        self.client_fd
    }

    /// Inbound staging cap for this connection. It follows a raised
    /// `max_msg_length` so an embedder that explicitly accepts larger messages
    /// is not rejected by a compile-time cap derived from the default. The
    /// default (or a lowered limit) keeps the historical 8 MiB staging bound.
    fn recv_staging_cap(&self) -> usize {
        let configured = self.chunk_reg.max_msg_length.min(RTMP_WIRE_MAX_MSG_LENGTH) as usize;
        (2 * configured).max(MAX_RECV_BUFFER_BYTES)
    }

    /// Feed raw bytes read from the socket into the connection.
    ///
    /// Appends `data` to [`Conn::recv_buffer`] and then drains as many complete
    /// messages as the per-batch budgets allow. An empty slice is legal and is
    /// how a host asks the connection to keep draining a buffer that already
    /// holds complete messages (see [`Conn::has_buffered_messages`]).
    ///
    /// # Errors
    ///
    /// Returns [`ErrorCode::Protocol`] when accumulating `data` would exceed the
    /// connection's inbound staging cap, after recording the close reason.
    ///
    /// # Examples
    ///
    /// ```
    /// use librtmp2::session::conn::Conn;
    ///
    /// let mut conn = Conn::new();
    /// // `recv` only stages bytes until the handshake has completed, but an
    /// // empty feed is always a valid no-op drain request.
    /// conn.recv(&[]).unwrap();
    /// ```
    pub fn recv(&mut self, data: &[u8]) -> Result<()> {
        if !data.is_empty()
            && self.recv_buffer.available().saturating_add(data.len()) > self.recv_staging_cap()
        {
            self.set_close_reason(
                crate::log::LogLevel::Warn,
                format!(
                    "receive buffer limit exceeded ({} bytes unprocessed)",
                    self.recv_buffer.available()
                ),
            );
            return Err(ErrorCode::Protocol);
        }
        self.recv_buffer
            .write(data)
            .map_err(|_| ErrorCode::Internal)?;
        self.bytes_received = self.bytes_received.saturating_add(data.len() as u64);
        if !data.is_empty() {
            self.last_recv_progress = Some(Instant::now());
        }
        self.budget_exhausted = false;
        let mut max_iter = 256;
        let mut no_progress = 0;
        let mut messages_budget = MAX_MESSAGES_PER_RECV;
        self.recv_track_budget = MAX_TRACKS_PER_RECV;
        while max_iter > 0 {
            if messages_budget == 0 || self.recv_track_budget == 0 {
                self.budget_exhausted = true;
                break;
            }
            max_iter -= 1;
            let avail = self.recv_buffer.available();
            // An empty buffer is still work when an aggregate tail is pending:
            // the aggregate was consumed from `recv_buffer` and its sub-tags
            // are dispatched from `pending_aggregate`.
            if avail == 0 && self.state != ConnState::Handshake && self.pending_aggregate.is_none()
            {
                break;
            }
            let before = avail;
            let rc = self.process(&mut messages_budget);
            if rc < 0 {
                let err = match rc {
                    -1 => ErrorCode::Io,
                    -2 => ErrorCode::Timeout,
                    -3 => ErrorCode::Protocol,
                    -4 => ErrorCode::Handshake,
                    -5 => ErrorCode::Chunk,
                    -6 => ErrorCode::Amf,
                    -7 => ErrorCode::Unsupported,
                    -8 => ErrorCode::Auth,
                    -9 => ErrorCode::Internal,
                    _ => ErrorCode::Internal,
                };
                // Specific failure sites record a more precise reason first;
                // this is the catch-all.
                self.set_close_reason(
                    crate::log::LogLevel::Warn,
                    format!("{} in state {:?}", err.as_str(), self.state),
                );
                return Err(err);
            }
            // Drive the no-progress guard from bytes consumed, not from `rc`:
            // `read_messages` always returns 1, so keying off `rc == 0` left
            // every recv that ends on a partial chunk spinning to `max_iter`.
            let after = self.recv_buffer.available();
            if after == before {
                no_progress += 1;
                if no_progress > 3 {
                    break;
                }
            } else {
                no_progress = 0;
            }
            if after == 0 && self.state < ConnState::Closing {
                break;
            }
        }
        // A peer chunk size up to 16 MiB lets one chunk grow this buffer to
        // the full message size; give that memory back once it is read.
        self.recv_buffer
            .release_excess(crate::buffer::RECV_BUFFER_KEEP_CAPACITY);
        if self.window_ack_size > 0
            && self.bytes_received.saturating_sub(self.bytes_at_last_ack)
                >= self.window_ack_size as u64
        {
            self.send_acknowledgement(self.bytes_received as u32)?;
            self.bytes_at_last_ack = self.bytes_received;
        }
        Ok(())
    }

    /// Run one state-machine step for this connection.
    ///
    /// Dispatches on [`Conn::state`]: the handshake states advance the
    /// handshake, the connected states drain and dispatch messages, and the
    /// closing states are a no-op. `messages_budget` is a shared per-poll budget
    /// of complete messages; each handled message decrements it.
    ///
    /// Returns `0` on success or progress, or a negative
    /// [`ErrorCode`] value on failure. A failure means
    /// the connection should be torn down.
    ///
    /// # Examples
    ///
    /// ```
    /// use librtmp2::session::conn::Conn;
    /// use librtmp2::types::ConnState;
    ///
    /// let mut conn = Conn::new();
    /// let mut budget = 64usize;
    /// // A freshly accepted connection has no bytes yet; the step performs no
    /// // work and reports success.
    /// assert_eq!(conn.process(&mut budget), 0);
    /// assert_eq!(conn.state, ConnState::TcpAccepted);
    /// ```
    pub fn process(&mut self, messages_budget: &mut usize) -> i32 {
        match self.state {
            ConnState::TcpAccepted | ConnState::Handshake => self.do_handshake(),
            ConnState::Connected
            | ConnState::AppConnected
            | ConnState::StreamCreated
            | ConnState::Publishing
            | ConnState::Playing
            | ConnState::CapsNegotiated => self.read_messages(messages_budget),
            ConnState::Closing | ConnState::Closed => 0,
        }
    }

    /// Advance the RTMP handshake by as many steps as the buffered bytes allow.
    ///
    /// Reads C0/C1/C2 (or S0/S1/S2 for a client) from
    /// [`Conn::recv_buffer`], queues the matching responses in
    /// [`Conn::send_buffer`], and moves [`Conn::state`] to
    /// [`ConnState::Handshake`] and then [`ConnState::Connected`].
    ///
    /// Returns `0` when more bytes are needed or the handshake completed, and a
    /// negative [`ErrorCode`] value when the peer sent
    /// something this library does not speak (an unsupported version byte, TLS
    /// on a plaintext port, or an HTTP request) — the close reason is recorded
    /// in that case.
    ///
    /// ```
    /// use librtmp2::session::conn::Conn;
    ///
    /// // No bytes buffered yet, so the handshake reports "need more data".
    /// let mut conn = Conn::new();
    /// assert_eq!(conn.do_handshake(), 0);
    /// ```
    pub fn do_handshake(&mut self) -> i32 {
        match self.handshake.state {
            HandshakeState::ServerWaitC0 => {
                handshake::server_init(&mut self.handshake);
                let c0 = self.recv_buffer.peek().first().copied();
                match handshake::server_read_c0(&mut self.handshake, &mut self.recv_buffer) {
                    Ok(()) => {
                        self.state = ConnState::Handshake;
                        self.do_handshake_recurse()
                    }
                    Err(ErrorCode::Io) => 0,
                    Err(e) => {
                        let c0 = c0.unwrap_or(0);
                        let hint = match c0 {
                            0x06 | 0x08 => " (RTMPE encrypted handshake, not supported)",
                            0x16 => " (TLS ClientHello: RTMPS client on a plain RTMP port)",
                            b'G' | b'P' | b'H' => " (HTTP request on the RTMP port)",
                            _ => "",
                        };
                        self.set_close_reason(
                            crate::log::LogLevel::Warn,
                            format!("handshake: unsupported C0 version byte 0x{c0:02x}{hint}"),
                        );
                        e as i32
                    }
                }
            }
            HandshakeState::ServerWaitC1 => self.do_handshake_recurse(),
            HandshakeState::ServerWaitC2 => {
                match handshake::server_read_c2(&mut self.handshake, &mut self.recv_buffer) {
                    Ok(()) => {
                        self.state = ConnState::Connected;
                        crate::log_debug!("{}: handshake complete", self.log_peer());
                        1
                    }
                    Err(ErrorCode::Io) => 0,
                    Err(e) => e as i32,
                }
            }
            HandshakeState::Done => {
                self.state = ConnState::Connected;
                1
            }
            _ => -1,
        }
    }

    fn do_handshake_recurse(&mut self) -> i32 {
        let c1_version = self
            .recv_buffer
            .peek()
            .get(4..8)
            .map(|v| format!("{}.{}.{}.{}", v[0], v[1], v[2], v[3]))
            .unwrap_or_default();
        match handshake::server_read_c1_mode(&mut self.handshake, &mut self.recv_buffer) {
            Ok(mode) => {
                match mode {
                    handshake::HandshakeMode::Simple => crate::log_debug!(
                        "{}: plain handshake (C1 version {c1_version})",
                        self.log_peer()
                    ),
                    handshake::HandshakeMode::Digest(base) => crate::log_debug!(
                        "{}: digest handshake, schema {} (C1 version {c1_version})",
                        self.log_peer(),
                        if base == 8 { 1 } else { 0 }
                    ),
                    handshake::HandshakeMode::SimpleFallback => crate::log_info!(
                        "{}: C1 advertises version {c1_version} but carries no valid digest; \
                         answering with the plain handshake",
                        self.log_peer()
                    ),
                }
                if self.client_fd != crate::net::INVALID_SOCKET {
                    let s0 = [0x03u8];
                    if self.send_buffer.write(&s0).is_err() {
                        return ErrorCode::Internal as i32;
                    }
                    let out_data = self.handshake.out.peek();
                    if self.send_buffer.write(out_data).is_err() {
                        return ErrorCode::Internal as i32;
                    }
                }
                self.handshake.out.reset();
                1
            }
            Err(ErrorCode::Io) => 0,
            Err(e) => e as i32,
        }
    }

    /// Drain complete messages from [`Conn::recv_buffer`] and dispatch them.
    ///
    /// Each iteration reassembles one RTMP message from chunks and routes it to
    /// the matching handler (control messages, AMF commands, audio/video,
    /// shared objects, aggregates). Stops when the buffer runs out of complete
    /// messages, the per-read message cap is hit, or `messages_budget` reaches
    /// zero; in the latter two cases [`Conn::has_buffered_messages`] stays
    /// `true` so the host keeps draining.
    ///
    /// Returns `0` on success and a negative
    /// [`ErrorCode`] value on a protocol failure.
    ///
    /// Hosts that drive the state machine themselves call this instead of
    /// [`Conn::process`]; doing so starts a fresh per-batch sub-track budget.
    ///
    /// # Examples
    ///
    /// ```
    /// use librtmp2::session::conn::Conn;
    ///
    /// let mut conn = Conn::new();
    /// // The handshake has not produced any messages yet, so the pass does nothing.
    /// let mut budget = 64usize;
    /// // Nothing is buffered yet, so no message budget is consumed.
    /// conn.read_messages(&mut budget);
    /// assert_eq!(budget, 64);
    /// ```
    pub fn read_messages(&mut self, messages_budget: &mut usize) -> i32 {
        // `recv` re-arms the per-batch track budget, but this public entry
        // point can also be driven directly by an embedding host (and is the
        // state-machine step `process` dispatches to). Treat every direct call
        // as a new batch: otherwise a depleted budget stops all inbound
        // processing for good, with no error and an open connection. Inside
        // `recv` the loop never calls back in after the budget hits zero, so
        // the per-recv bound is unchanged.
        if self.recv_track_budget == 0 {
            self.recv_track_budget = MAX_TRACKS_PER_RECV;
        }
        // `has_buffered_messages()` reports this flag, and only `recv` clears
        // it. A host that loops while it stays true would never exit even after
        // the buffer drained, so a new direct batch starts with a clear flag.
        self.budget_exhausted = false;
        let mut processed = 0usize;

        loop {
            if processed >= MAX_MESSAGES_PER_READ
                || *messages_budget == 0
                || self.recv_track_budget == 0
            {
                // Stopped because the budget ran out, not because the buffer
                // is empty -- there may still be complete messages sitting in
                // `recv_buffer` that the caller needs to keep draining.
                self.budget_exhausted = true;
                break;
            }
            match self.resume_pending_aggregate_before_read() {
                Ok(true) => {
                    // The relay queue is still full; let the host drain it
                    // before dispatching more sub-tags. `has_buffered_messages`
                    // sees the full queue and reports no work, so a host that
                    // loops on it does not spin here.
                    self.budget_exhausted = true;
                    break;
                }
                Ok(false) => {}
                Err(e) => return error_code_number(e),
            }
            match self.read_one_message(messages_budget, &mut processed) {
                ReadStep::Continue => {}
                ReadStep::Stop => break,
                ReadStep::Fatal(code) => return code,
            }
        }

        1
    }

    /// Resume an aggregate tail if one is pending; `true` means the host must
    /// drain `pending_relay` before more sub-tags can be dispatched.
    fn resume_pending_aggregate_before_read(&mut self) -> Result<bool> {
        if self.pending_aggregate.is_none() {
            return Ok(false);
        }
        if let Err(e) = self.resume_pending_aggregate() {
            self.set_close_reason(
                crate::log::LogLevel::Warn,
                format!("failed to resume aggregate dispatch: {}", e.as_str()),
            );
            return Err(e);
        }
        Ok(self.pending_aggregate.is_some())
    }

    /// Read and dispatch at most one complete message from `recv_buffer`.
    fn read_one_message(&mut self, messages_budget: &mut usize, processed: &mut usize) -> ReadStep {
        let before = self.recv_buffer.available();
        let header_byte = self.recv_buffer.peek().first().copied();
        let mut msg = ChunkMessage::default();

        match chunk_read_owned(&mut self.recv_buffer, &mut self.chunk_reg, &mut msg) {
            Ok((0, _)) => {
                if self.recv_buffer.available() >= before {
                    ReadStep::Stop
                } else {
                    ReadStep::Continue
                }
            }
            Ok((1, payload_owned)) => {
                if !msg.is_complete {
                    return ReadStep::Continue;
                }
                *processed += 1;
                if let Err(e) = self.handle_message(&msg, &payload_owned, messages_budget) {
                    self.set_close_reason(
                        crate::log::LogLevel::Warn,
                        format!(
                            "failed to handle message type 0x{:02x} ({} bytes) on stream {}: {}",
                            msg.msg_type_id,
                            payload_owned.len(),
                            msg.msg_stream_id,
                            e.as_str()
                        ),
                    );
                    return ReadStep::Fatal(error_code_number(e));
                }
                // A play that was just accepted queued NetStream.Play.Start and
                // requested the init-frame replay: leave both for the server to
                // send in one write once it has appended the cached frames, so
                // the player gets its first frame together with the status
                // instead of in a later read. This holds for replies to
                // messages pipelined after the play too; the server flushes
                // every connection at the end of the poll either way.
                if !self.needs_init_frames {
                    let _ = self.flush();
                }
                ReadStep::Continue
            }
            Ok(_) => {
                if self.recv_buffer.available() >= before {
                    ReadStep::Stop
                } else {
                    ReadStep::Continue
                }
            }
            Err(ErrorCode::Chunk) => {
                let b = header_byte.unwrap_or(0);
                self.set_close_reason(
                    crate::log::LogLevel::Warn,
                    format!(
                        "malformed or unsupported chunk header (fmt {}, csid {}) in state {:?}",
                        b >> 6,
                        b & 0x3f,
                        self.state
                    ),
                );
                ReadStep::Fatal(-5)
            }
            Err(e) => {
                self.set_close_reason(
                    crate::log::LogLevel::Warn,
                    format!("chunk read failed: {}", e.as_str()),
                );
                ReadStep::Fatal(-1)
            }
        }
    }

    fn handle_message(
        &mut self,
        msg: &ChunkMessage,
        payload: &[u8],
        messages_budget: &mut usize,
    ) -> Result<()> {
        match msg.msg_type_id {
            msg_dispatch::RTMP_MSG_AGGREGATE => {
                // An aggregate is one wire message: charge it once, then let
                // `recv_track_budget` bound the sub-tag work. Charging each
                // sub-tag would drop the tail of any aggregate wider than the
                // per-recv message budget.
                if *messages_budget == 0 {
                    return Ok(());
                }
                *messages_budget = messages_budget.saturating_sub(1);
                return self.handle_aggregate(msg.msg_stream_id, msg.timestamp, payload);
            }
            _ => {
                if *messages_budget == 0 {
                    return Ok(());
                }
                *messages_budget = messages_budget.saturating_sub(1);
            }
        }

        match msg.msg_type_id {
            msg_dispatch::RTMP_MSG_SET_CHUNK_SIZE
            | msg_dispatch::RTMP_MSG_ABORT_MESSAGE
            | msg_dispatch::RTMP_MSG_ACKNOWLEDGEMENT
            | msg_dispatch::RTMP_MSG_WINDOW_ACK_SIZE
            | msg_dispatch::RTMP_MSG_SET_PEER_BANDWIDTH => {
                self.handle_control(msg.msg_type_id, payload)
            }
            msg_dispatch::RTMP_MSG_USER_CONTROL => self.handle_user_control(payload),
            msg_dispatch::RTMP_MSG_AMF0_COMMAND => self.handle_command(payload),
            msg_dispatch::RTMP_MSG_AMF3_COMMAND => {
                if !payload.is_empty() && payload[0] == 0x00 {
                    self.handle_command(&payload[1..])
                } else {
                    self.handle_command(payload)
                }
            }
            msg_dispatch::RTMP_MSG_AUDIO => self.handle_media_frame(
                msg.msg_stream_id,
                FrameType::Audio,
                msg.timestamp,
                payload,
                Some(messages_budget),
            ),
            msg_dispatch::RTMP_MSG_VIDEO => self.handle_media_frame(
                msg.msg_stream_id,
                FrameType::Video,
                msg.timestamp,
                payload,
                Some(messages_budget),
            ),
            msg_dispatch::RTMP_MSG_AMF0_DATA => {
                self.handle_publisher_data_message(msg.msg_stream_id, msg.timestamp, payload)
            }
            msg_dispatch::RTMP_MSG_AMF3_DATA => {
                if !payload.is_empty() && payload[0] == 0x00 {
                    self.handle_publisher_data_message(
                        msg.msg_stream_id,
                        msg.timestamp,
                        &payload[1..],
                    )
                } else {
                    self.handle_publisher_data_message(msg.msg_stream_id, msg.timestamp, payload)
                }
            }
            msg_dispatch::RTMP_MSG_AMF3_SHARED_OBJECT => {
                let data = if !payload.is_empty() && payload[0] == 0x00 {
                    &payload[1..]
                } else {
                    payload
                };
                self.handle_amf3_shared_object(data)
            }
            msg_dispatch::RTMP_MSG_AGGREGATE => Ok(()),
            _ => Ok(()),
        }
    }

    fn handle_amf3_shared_object(&mut self, payload: &[u8]) -> Result<()> {
        // Shared objects are an application-scoped feature: reject them
        // before `connect` completes, when `self.app` is still empty and no
        // connect-time authorization has run, so the host callback is never
        // handed a message it cannot attribute to an application.
        if self.state < ConnState::AppConnected {
            return Ok(());
        }
        // Malformed shared-object messages are dropped, not fatal to the
        // connection -- mirrors how other opportunistic-parse paths (e.g.
        // onMetaData) degrade on bad input rather than closing the session.
        let Ok(so) = shared_object::parse(payload) else {
            return Ok(());
        };
        if self.on_shared_object_cb.is_none() {
            return Ok(());
        }
        match self.on_shared_object_auth_cb {
            Some(auth_cb) if !auth_cb(self.conn_id, &so) => return Ok(()),
            None if self.on_publish_cb.is_some()
                || self.on_play_cb.is_some()
                || self.on_publish_auth_cb.is_some()
                || self.on_play_auth_cb.is_some()
                || self.c_publish_auth.callback.is_some()
                || self.c_play_auth.callback.is_some()
                || self.on_media_cb.is_some()
                || self.on_frame_cb.is_some()
                || self.on_release_stream_cb.is_some() =>
            {
                return Ok(());
            }
            _ => {}
        }
        if let Some(cb) = self.on_shared_object_cb {
            cb(self.conn_id, &so);
        }
        Ok(())
    }

    /// Send an AMF3 Shared Object message (RTMP message type `0x10`) on this
    /// connection.
    ///
    /// # Examples
    ///
    /// ```
    /// use librtmp2::message::shared_object::SharedObjectMessage;
    /// use librtmp2::session::conn::Conn;
    ///
    /// let mut conn = Conn::new();
    /// let msg = SharedObjectMessage {
    ///     name: "chat".to_string(),
    ///     version: 0,
    ///     flags: 0,
    ///     events: Vec::new(),
    /// };
    ///
    /// conn.send_shared_object(&msg).unwrap();
    /// assert!(conn.send_buffer.available() > 0);
    /// ```
    pub fn send_shared_object(&mut self, so: &SharedObjectMessage) -> Result<()> {
        let mut amf_buf = Buffer::with_capacity(256);
        shared_object::write(so, &mut amf_buf)?;
        // AMF3 command/data/shared-object messages carry a leading 0x00
        // marker byte ahead of the AMF3 payload (mirrors how this module's
        // AMF3 command/data paths are unwrapped on read).
        let mut wire = Vec::with_capacity(amf_buf.available() + 1);
        wire.push(0x00);
        wire.extend_from_slice(amf_buf.as_slice());

        let mut cmsg = ChunkMessage::default();
        cmsg.msg_length = wire.len() as u32;
        cmsg.msg_stream_id = 0;
        cmsg.fmt = 0;
        cmsg.csid = 3;
        cmsg.msg_type_id = msg_dispatch::RTMP_MSG_AMF3_SHARED_OBJECT;
        chunk_write(
            &mut self.send_buffer,
            &cmsg,
            &wire,
            wire.len(),
            self.active_chunk_size as usize,
        )
    }

    fn handle_data_message(&mut self, payload: &[u8]) -> Result<()> {
        let mut buf = Buffer::from_slice(payload);
        let first_byte = match buf.peek().first().copied() {
            Some(b) => b,
            None => return Ok(()),
        };
        if first_byte != crate::amf::amf0::Amf0Type::String as u8
            && first_byte != crate::amf::amf0::Amf0Type::LongString as u8
        {
            return Ok(());
        }

        let mut name = [0u8; 64];
        let Some(name_len) = read_data_event_name(
            &mut buf,
            first_byte == crate::amf::amf0::Amf0Type::String as u8,
            &mut name,
        ) else {
            return Ok(());
        };
        let name_str = std::str::from_utf8(&name[..name_len]).unwrap_or("");

        if name_str == "@setDataFrame" {
            let next_byte = match buf.peek().first().copied() {
                Some(b) => b,
                None => return Ok(()),
            };
            if next_byte != crate::amf::amf0::Amf0Type::String as u8
                && next_byte != crate::amf::amf0::Amf0Type::LongString as u8
            {
                return Ok(());
            }
            let mut inner = [0u8; 64];
            let Some(inner_len) = read_data_event_name(
                &mut buf,
                next_byte == crate::amf::amf0::Amf0Type::String as u8,
                &mut inner,
            ) else {
                return Ok(());
            };
            let inner_str = std::str::from_utf8(&inner[..inner_len]).unwrap_or("");
            if inner_str != "onMetaData" {
                return Ok(());
            }
        } else if name_str != "onMetaData" {
            return Ok(());
        }

        self.clear_detected_stream_metadata();
        self.parse_on_metadata_object(&mut buf)
    }

    fn parse_on_metadata_object(&mut self, buf: &mut Buffer) -> Result<()> {
        let ty = match crate::amf::amf0::read_type(buf) {
            Ok(t) => t,
            Err(_) => return Ok(()),
        };
        if ty != crate::amf::amf0::Amf0Type::Object && ty != crate::amf::amf0::Amf0Type::EcmaArray {
            return Ok(());
        }
        if ty == crate::amf::amf0::Amf0Type::EcmaArray {
            let mut count_bytes = [0u8; 4];
            if buf.read(&mut count_bytes).is_err() {
                return Ok(());
            }
        }

        let mut keys = 0usize;
        while !crate::amf::amf0::is_object_end(buf) {
            keys += 1;
            if keys > crate::amf::amf0::MAX_OBJECT_KEYS {
                return Ok(());
            }
            let mut key = [0u8; 256];
            if crate::amf::amf0::read_object_key(buf, &mut key).is_err() {
                return Ok(());
            }
            let key_len = key.iter().position(|&b| b == 0).unwrap_or(key.len());
            let key_str = std::str::from_utf8(&key[..key_len]).unwrap_or("");
            if !self.apply_metadata_key(key_str, buf) {
                return Ok(());
            }
        }
        let mut end = [0u8; 3];
        if buf.read(&mut end).is_err() {
            return Ok(());
        }
        Ok(())
    }

    fn apply_metadata_key(&mut self, key: &str, buf: &mut Buffer) -> bool {
        let ty = match crate::amf::amf0::read_type(buf) {
            Ok(t) => t,
            Err(_) => return false,
        };
        match key {
            "width" => {
                if ty == crate::amf::amf0::Amf0Type::Number {
                    let v = match crate::amf::amf0::read_number(buf) {
                        Ok(v) => v,
                        Err(_) => return false,
                    };
                    if let Some(w) = positive_f64_to_u32(v) {
                        self.detected_video_width = Some(w);
                    }
                } else {
                    return crate::amf::amf0::skip_value_after_type(buf, ty).is_ok();
                }
            }
            "height" => {
                if ty == crate::amf::amf0::Amf0Type::Number {
                    let v = match crate::amf::amf0::read_number(buf) {
                        Ok(v) => v,
                        Err(_) => return false,
                    };
                    if let Some(h) = positive_f64_to_u32(v) {
                        self.detected_video_height = Some(h);
                    }
                } else {
                    return crate::amf::amf0::skip_value_after_type(buf, ty).is_ok();
                }
            }
            "framerate" | "videoframerate" => {
                if ty == crate::amf::amf0::Amf0Type::Number {
                    let v = match crate::amf::amf0::read_number(buf) {
                        Ok(v) => v,
                        Err(_) => return false,
                    };
                    if sane_framerate(v) {
                        self.detected_video_framerate = Some(v);
                    }
                } else {
                    return crate::amf::amf0::skip_value_after_type(buf, ty).is_ok();
                }
            }
            "audiosamplerate" => {
                if ty == crate::amf::amf0::Amf0Type::Number {
                    let v = match crate::amf::amf0::read_number(buf) {
                        Ok(v) => v,
                        Err(_) => return false,
                    };
                    if let Some(sr) = positive_f64_to_u32(v) {
                        self.detected_audio_sample_rate = Some(sr);
                    }
                } else {
                    return crate::amf::amf0::skip_value_after_type(buf, ty).is_ok();
                }
            }
            "audiochannels" => {
                if ty == crate::amf::amf0::Amf0Type::Number {
                    let v = match crate::amf::amf0::read_number(buf) {
                        Ok(v) => v,
                        Err(_) => return false,
                    };
                    if let Some(ch) = positive_f64_to_u32(v) {
                        if ch > 0 && ch <= 32 {
                            self.detected_audio_channels = Some(ch);
                        }
                    }
                } else {
                    return crate::amf::amf0::skip_value_after_type(buf, ty).is_ok();
                }
            }
            "stereo" => {
                if ty == crate::amf::amf0::Amf0Type::Boolean {
                    let stereo = match crate::amf::amf0::read_boolean(buf) {
                        Ok(v) => v,
                        Err(_) => return false,
                    };
                    self.detected_audio_channels = Some(if stereo { 2 } else { 1 });
                } else {
                    return crate::amf::amf0::skip_value_after_type(buf, ty).is_ok();
                }
            }
            _ => return crate::amf::amf0::skip_value_after_type(buf, ty).is_ok(),
        }
        true
    }

    fn handle_control(&mut self, msg_type_id: u8, payload: &[u8]) -> Result<()> {
        match msg_type_id {
            msg_dispatch::RTMP_MSG_SET_CHUNK_SIZE => {
                let cs = match control::read_set_chunk_size(payload) {
                    Ok(cs) => cs,
                    Err(e) => {
                        let raw = payload.get(..4).map(crate::bytes::ntoh32);
                        self.set_close_reason(
                            crate::log::LogLevel::Warn,
                            format!("invalid SetChunkSize {raw:?} from peer"),
                        );
                        return Err(e);
                    }
                };
                crate::log_debug!("{}: peer SetChunkSize {cs}", self.log_peer());
                self.chunk_reg.set_all_chunk_size(cs);
            }
            msg_dispatch::RTMP_MSG_ABORT_MESSAGE => {
                if payload.len() >= 4 {
                    if let Ok(csid) = control::read_abort_message(payload) {
                        self.chunk_reg.abort_stream(csid);
                    }
                }
            }
            msg_dispatch::RTMP_MSG_WINDOW_ACK_SIZE => {
                if payload.len() >= 4 {
                    if let Ok(win) = control::read_window_ack_size(payload) {
                        crate::log_debug!("{}: peer WindowAckSize {win}", self.log_peer());
                        self.window_ack_size = win;
                    }
                }
            }
            msg_dispatch::RTMP_MSG_ACKNOWLEDGEMENT => {
                if payload.len() >= 4 {
                    let _ = control::read_acknowledgement_size(payload);
                }
            }
            msg_dispatch::RTMP_MSG_SET_PEER_BANDWIDTH => {
                if payload.len() >= 5 {
                    let _ = control::read_set_peer_bandwidth(payload);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Apply a chunk size to outbound writes and inbound reassembly.
    ///
    /// # Examples
    ///
    /// ```
    /// use librtmp2::session::conn::Conn;
    ///
    /// let mut conn = Conn::new();
    /// conn.apply_chunk_size(4096);
    ///
    /// // Applies to the announced size, the active outbound size and every stream.
    /// assert_eq!(conn.chunk_size, 4096);
    /// assert_eq!(conn.chunk_reg.default_chunk_size, 4096);
    /// ```
    pub fn apply_chunk_size(&mut self, chunk_size: u32) {
        self.chunk_size = chunk_size;
        self.active_chunk_size = chunk_size;
        self.chunk_reg.set_all_chunk_size(chunk_size);
    }

    /// Switch the outbound chunk size to the size announced to the peer.
    /// Inbound reassembly is deliberately left untouched: a peer's inbound
    /// chunk size is only known from *its* SetChunkSize (see `handle_control`),
    /// and applying our own announced size here would misparse peers that keep
    /// sending at the default 128.
    fn activate_announced_chunk_size(&mut self) {
        self.active_chunk_size = self.chunk_size;
    }

    fn handle_user_control(&mut self, payload: &[u8]) -> Result<()> {
        if payload.len() < 6 {
            return Ok(());
        }
        let event_type = ((payload[0] as u16) << 8) | (payload[1] as u16);
        let (event_type, param1, param2) = if event_type == UCTRL_SET_BUFFER_LENGTH {
            control::read_user_control(payload, true)?
        } else {
            let (ty, p1, _) = control::read_user_control(payload, false)?;
            (ty, p1, None)
        };
        match event_type {
            UCTRL_PING_RESPONSE => {
                if let Some(sent_at) = self.pending_pings.remove(&param1) {
                    self.rtt_ms = sent_at.elapsed().as_secs_f64() * 1000.0;
                }
            }
            UCTRL_PING_REQUEST => {
                let now = Instant::now();
                if let Some(start) = self.inbound_ping_window_start {
                    if now.duration_since(start) >= INBOUND_PING_WINDOW {
                        self.inbound_ping_window_start = Some(now);
                        self.inbound_ping_responses = 0;
                    }
                } else {
                    self.inbound_ping_window_start = Some(now);
                }
                if self.inbound_ping_responses >= MAX_INBOUND_PING_RESPONSES {
                    return Err(ErrorCode::Protocol);
                }
                self.inbound_ping_responses += 1;
                self.send_user_control_ping_response(param1)?;
            }
            UCTRL_STREAM_BEGIN => {
                let _ = param1;
            }
            UCTRL_STREAM_EOF => {
                let _ = param1;
            }
            UCTRL_SET_BUFFER_LENGTH => {
                if let Some(ms) = param2 {
                    self.buffer_length_ms = ms;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Send an RTMP ping when due and measure RTT from the client's response.
    ///
    /// # Examples
    ///
    /// ```
    /// use librtmp2::session::conn::Conn;
    ///
    /// let mut conn = Conn::new();
    /// // No ping is sent before the connection reaches `AppConnected`.
    /// conn.maybe_send_ping().unwrap();
    /// assert_eq!(conn.send_buffer.available(), 0);
    /// ```
    pub fn maybe_send_ping(&mut self) -> Result<()> {
        if self.state < ConnState::AppConnected {
            return Ok(());
        }
        let now = Instant::now();
        // A peer that keeps sending but stopped reading stays "alive" by
        // the checks below, so a full socket alone must end it.
        if self
            .send_stalled_since
            .is_some_and(|t| now.duration_since(t) >= WRITE_STALL_TIMEOUT)
        {
            return Err(ErrorCode::Protocol);
        }
        if self
            .last_ping_sent
            .is_some_and(|t| now.duration_since(t) < PING_INTERVAL)
        {
            return Ok(());
        }
        // A player on a slow link can have seconds of media queued ahead of a
        // ping, so its pong comes back late even though it is reading. Media
        // visibly flowing to the peer proves liveness on its own; judge
        // pings by it only once that stops (e.g. a dead host whose socket
        // buffer has filled). Likewise a publisher that keeps sending is
        // alive even if it never answers pings (some hardware encoders,
        // e.g. DJI cameras, don't).
        let media_to_peer = self.peer_is_draining(now);
        let data_from_peer = self.peer_is_sending(now);
        let draining = media_to_peer || data_from_peer;
        if data_from_peer && !media_to_peer {
            // No backlog delays this peer's pong, so a ping it has not
            // answered within PING_TIMEOUT never will be. Drop it so a later
            // ping can still measure RTT if the peer starts answering.
            self.pending_pings
                .retain(|_, sent| now.duration_since(*sent) < PING_TIMEOUT);
        }
        if let Some(queued) = &self.queued_ping {
            if !draining && now.duration_since(queued.queued_at) >= PING_TIMEOUT {
                return Err(ErrorCode::Protocol);
            }
            return Ok(());
        }
        if draining && !self.pending_pings.is_empty() {
            // Don't pile more pings behind the backlog while one is still
            // in flight.
            return Ok(());
        }

        let had_stale_ping = !draining
            && self
                .pending_pings
                .values()
                .any(|sent| now.duration_since(*sent) >= PING_TIMEOUT);
        if !draining {
            self.pending_pings
                .retain(|_, sent| now.duration_since(*sent) < PING_TIMEOUT);
        }
        if had_stale_ping {
            return Err(ErrorCode::Protocol);
        }
        if self.pending_pings.len() + usize::from(self.queued_ping.is_some()) >= MAX_PENDING_PINGS {
            return Err(ErrorCode::Protocol);
        }

        let token = self.next_ping_token;
        self.next_ping_token = self.next_ping_token.wrapping_add(1);
        self.send_user_control_ping_request(token)?;
        self.queued_ping = Some(QueuedPing {
            token,
            queued_at: now,
            bytes_until_flushed: self.send_buffer.available(),
        });
        Ok(())
    }

    /// Whether a meaningful amount of data (not just pings and control
    /// messages) reached the peer within the last [`PING_TIMEOUT`].
    fn peer_is_draining(&self, now: Instant) -> bool {
        self.last_send_progress
            .is_some_and(|t| now.duration_since(t) < PING_TIMEOUT)
    }

    /// Whether the peer sent us anything within the last [`PING_TIMEOUT`].
    fn peer_is_sending(&self, now: Instant) -> bool {
        self.last_recv_progress
            .is_some_and(|t| now.duration_since(t) < PING_TIMEOUT)
    }

    /// True when any configured callback implies publish/play must be explicitly
    /// authorized via `on_publish_cb` / `on_play_cb` (mirrors the cross-gate
    /// used for `on_media_cb` / `on_frame_cb`).
    fn requires_explicit_publish_auth(&self) -> bool {
        self.on_play_cb.is_some()
            || self.on_play_auth_cb.is_some()
            || self.c_play_auth.callback.is_some()
            || self.on_media_cb.is_some()
            || self.on_frame_cb.is_some()
            || self.on_shared_object_cb.is_some()
            || self.on_shared_object_auth_cb.is_some()
            || self.on_release_stream_cb.is_some()
    }

    fn requires_explicit_play_auth(&self) -> bool {
        self.on_publish_cb.is_some()
            || self.on_publish_auth_cb.is_some()
            || self.c_publish_auth.callback.is_some()
            || self.on_media_cb.is_some()
            || self.on_frame_cb.is_some()
            || self.on_shared_object_cb.is_some()
            || self.on_shared_object_auth_cb.is_some()
            || self.on_release_stream_cb.is_some()
    }

    fn send_publish_denied(&mut self) -> Result<()> {
        self.send_onstatus(
            0,
            "error",
            "NetStream.Publish.BadName",
            "Publish not authorized",
        )
    }

    fn send_play_denied(&mut self) -> Result<()> {
        self.send_onstatus(0, "error", "NetStream.Play.Failed", "Play not authorized")
    }

    /// Finish an authorized `publish` request: claim the route, transition
    /// the state machine, and send `NetStream.Publish.Start`. Called either
    /// immediately (synchronous `Allow`) or later from
    /// [`Self::complete_publish_authorization`] (`Pending` -> `Allow`).
    fn complete_publish_authorized(&mut self, name_str: String) -> Result<()> {
        // Use current_stream.is_publishing rather than self.state here:
        // conn_transition() only allows forward moves through ConnState, so
        // a play-then-publish sequence leaves self.state stuck at Playing
        // (Publishing < Playing) even though this stream is genuinely
        // publishing again. `play` explicitly clears is_publishing when it
        // takes over a stream, so the flag accurately reflects whether this
        // specific current_stream is the one actively publishing.
        let was_publishing = self
            .current_stream
            .as_ref()
            .map(|s| s.is_publishing)
            .unwrap_or(false);
        let was_playing = self.current_stream.as_ref().is_some_and(|s| s.is_playing);
        let prev_route_key = self.relay_route_key();
        let next_route_key = if !self.relay_key.is_empty() {
            self.relay_key.clone()
        } else {
            name_str.clone()
        };
        let renaming_route =
            was_publishing && !prev_route_key.is_empty() && prev_route_key != next_route_key;
        // `claim_publish_route` already queues an eviction for the previous
        // route key on a rename (when a PublishRouteRegistry is active);
        // remember what was pending so the block below does not queue the
        // same eviction a second time and burn two slots of
        // MAX_PENDING_CACHE_EVICTIONS for one rename.
        let eviction_len_before_claim = self.pending_cache_evictions.len();
        match self.claim_publish_route(&next_route_key) {
            PublishRouteClaimOutcome::Claimed => {}
            PublishRouteClaimOutcome::Contended => {
                return self.send_onstatus(
                    0,
                    "error",
                    "NetStream.Publish.BadName",
                    "Route already publishing",
                );
            }
            PublishRouteClaimOutcome::EvictionQueueFull => {
                // The route was free: the claim was rolled back because the
                // local cache-eviction queue is full, so report that local
                // limit instead of blaming another publisher for the route.
                return self.send_onstatus(
                    0,
                    "error",
                    "NetStream.Publish.BadName",
                    "Publish not authorized",
                );
            }
        }
        let claim_queued_prev_eviction = self
            .pending_cache_evictions
            .get(eviction_len_before_claim..)
            .is_some_and(|queued| queued.iter().any(|(_, route)| route == &prev_route_key));
        if renaming_route && !claim_queued_prev_eviction {
            if self
                .push_pending_cache_eviction(self.app.clone(), prev_route_key.clone())
                .is_err()
            {
                if let Some(routes) = self.publish_routes.as_ref() {
                    routes.release(self.conn_id, &self.app, &next_route_key);
                    let _ = routes.claim(self.conn_id, &self.app, &prev_route_key);
                }
                self.claimed_publish_route = Some(prev_route_key);
                return self.send_onstatus(
                    0,
                    "error",
                    "NetStream.Publish.BadName",
                    "Publish not authorized",
                );
            }
        }
        // Only once the publish grant is certain (the claim succeeded and its
        // eviction was queued) withdraw the opposite role's in-flight request:
        // `publish` supersedes a pending `play` decision on this connection, so
        // a late play completion must become the documented no-op instead of
        // calling `complete_play_authorized`, which would evict this publish
        // route and flip the connection into Playing. The peer still expects a
        // terminal answer for the play transaction, so deny it explicitly; the
        // request id is remembered so that later completion resolves nothing
        // while the slot stays free for a later play request. A failed publish
        // grant above leaves the play pending for the host to resolve.
        self.deny_pending_play_auth()?;
        // Keep the deadline across duplicate active publishes and empty
        // unpublish/republish cycles. A route change, a transition from play,
        // or new media followed by a fresh publish starts a new window.
        let route_changed = self
            .publish_media_deadline_route
            .as_deref()
            .is_none_or(|armed| armed != next_route_key.as_str());
        let media_since_arm = self.media_flowed_since_arm();
        if route_changed || was_playing || (!was_publishing && media_since_arm) {
            self.session_setup_started = Instant::now();
            // Injected and socket-received activity from a prior publish/idle
            // epoch must not exempt a new empty publish from the media
            // deadline. `media_bytes_received` stays cumulative lifetime
            // telemetry, so rebase the epoch on a snapshot of it.
            self.injected_media_bytes = 0;
            self.media_bytes_at_epoch_start = self.media_bytes_received;
            self.media_frames_at_epoch_start = self.media_frames_received;
            self.injected_bytes_at_epoch_start = self.injected_media_bytes_total;
            self.publish_media_deadline_route = Some(next_route_key.clone());
        }
        if self.defer_media_relay {
            // Reset only when leaving a prior play role or switching the
            // RTMP publish name. Duplicate `publish` for the same name must
            // keep an already-authorized deferred relay and its pending
            // frames (integrator re-auth is unchanged). Detect switches via
            // stream.name â€” with a pinned relay_key, next_route_key stays on
            // the old DB id so renaming_route alone cannot see Aâ†’B.
            let was_playing = self.current_stream.as_ref().is_some_and(|s| s.is_playing);
            let publish_name_changed = self
                .current_stream
                .as_ref()
                .is_none_or(|s| s.name != name_str);
            if was_playing || (was_publishing && publish_name_changed) {
                self.relay_enabled = false;
                self.pending_relay.clear();
                self.pending_aggregate = None;
            }
        } else {
            self.relay_enabled = true;
        }
        {
            if let Some(ref mut stream) = self.current_stream {
                stream.is_publishing = true;
                stream.is_playing = false;
                stream.name = name_str;
            }
            self.clear_detected_stream_metadata();
            let _ = state_machine::conn_transition(&mut self.state, ConnState::Publishing);
            let sid = self
                .current_stream
                .as_ref()
                .map(|s| s.stream_id)
                .unwrap_or(0);
            self.send_onstatus(sid, "status", "NetStream.Publish.Start", "Publishing")?;
        }
        Ok(())
    }

    /// Finish an authorized `play` request: transition the state machine and
    /// send `NetStream.Play.Start`. Called either immediately (synchronous
    /// `Allow`) or later from [`Self::complete_play_authorization`]
    /// (`Pending` -> `Allow`).
    fn complete_play_authorized(&mut self, name_str: String) -> Result<()> {
        // Mirror of the withdrawal in `complete_publish_authorized`: this grant
        // takes the session over for play, so an in-flight publish decision on
        // the same connection must not be able to flip it back into Publishing
        // when its completion arrives. Deny it so the peer's publish
        // transaction terminates instead of waiting for a decision that can no
        // longer change anything.
        self.deny_pending_publish_auth()?;
        if !self.defer_media_relay {
            self.relay_enabled = true;
        }
        // `play` supersedes any publish role this current_stream held: evict
        // the abandoned publish route's cache key now (there's no "next"
        // publish route to preserve it for), and clear is_publishing so it
        // can't be mistaken for an active publish by a later command.
        self.evict_active_publish_route();
        let already_playing_same = self
            .current_stream
            .as_ref()
            .map(|s| s.is_playing && s.name == name_str)
            .unwrap_or(false);
        if let Some(ref mut stream) = self.current_stream {
            stream.is_playing = true;
            stream.is_publishing = false;
            // Mirror the FCUnpublish/deleteStream/closeStream teardown arms:
            // relay delivery is gated on !paused, so a fresh play
            // (resume/stream switch) on a previously paused stream must
            // clear it or the player receives no relayed frames and gets
            // reaped.
            stream.paused = false;
            stream.name = name_str;
        }
        // A fresh play (or resume) starts from the init-frame replay, which
        // bypasses flow control; congestion from before no longer applies
        // and would otherwise skip live video until the next keyframe.
        self.relay_congestion = None;
        if !already_playing_same {
            // Relay bytes from a previous play route are historical for
            // pause-grace purposes. A new route must deliver fresh bytes
            // before it can earn another grace reset.
            self.pause_grace_media_bytes_sent = self.media_bytes_sent;
            self.request_init_replay();
        }
        let _ = state_machine::conn_transition(&mut self.state, ConnState::Playing);
        let sid = self
            .current_stream
            .as_ref()
            .map(|s| s.stream_id)
            .unwrap_or(0);
        self.send_onstatus(sid, "status", "NetStream.Play.Start", "Playing")?;
        self.send_stream_lifecycle_begin(sid)?;
        Ok(())
    }

    /// Resolve a `publish` request left `Pending` by `on_publish_auth_cb`.
    ///
    /// Harmless no-op when there is no pending publish authorization on this
    /// connection -- covers a second completion call, and a completion for a
    /// connection that already disconnected (the built-in server just won't
    /// find the `conn_id` at all in that case; see
    /// [`crate::server::Server::complete_publish_authorization`]).
    ///
    /// A completion that arrives after the pending-authorization timeout reap
    /// already denied the request is equally inert: it applies to nothing, and
    /// it does *not* lift the seal the reap set. The reap is terminal for the
    /// connection (the built-in server tears it down), so the sealed slot is
    /// never reopened for a request made after the reap.
    ///
    /// # Examples
    ///
    /// ```
    /// use librtmp2::session::conn::Conn;
    ///
    /// let mut conn = Conn::new();
    /// // No publish request is pending, so the completion cannot match one. The
    /// // library reports a protocol error rather than authorizing some later request.
    /// let _ = conn.complete_publish_authorization(1, true);
    /// assert!(!conn.has_pending_publish_authorization());
    /// ```
    pub fn complete_publish_authorization(&mut self, request_id: u64, allow: bool) -> Result<()> {
        // A completion that does not match the request currently waiting is
        // either a duplicate or a decision for a request this connection
        // already discarded (torn down, replaced, or superseded by the
        // opposite role). Resolving nothing keeps it from granting/denying a
        // request it was never issued for.
        if !self
            .pending_publish_auth
            .as_ref()
            .is_some_and(|pending| pending.request_id == request_id)
        {
            // Do not remember this id. The ring only holds ids this connection
            // actually answered or dropped; a duplicate or never-issued
            // completion must not evict one of those, and must not block a
            // later request that legitimately uses this id.
            return Ok(());
        }
        let Some(pending) = self.pending_publish_auth.take() else {
            return Ok(());
        };
        self.remember_publish_auth_id(request_id);
        if allow {
            // Pending authorization may start a fresh window only if it did
            // not supersede an active publisher already holding this route.
            let next_route = if self.relay_key.is_empty() {
                pending.stream_name.as_str()
            } else {
                self.relay_key.as_str()
            };
            let already_publishing_same_route = self
                .current_stream
                .as_ref()
                .is_some_and(|s| s.is_publishing)
                && self.publish_media_deadline_route.as_deref() == Some(next_route);
            if !already_publishing_same_route {
                self.publish_media_deadline_route = None;
            }
            self.complete_publish_authorized(pending.stream_name)
        } else {
            self.send_publish_denied()
        }
    }

    /// Resolve a `play` request left `Pending` by `on_play_auth_cb`. See
    /// [`Self::complete_publish_authorization`] for no-op semantics, including
    /// that a completion for a reaped request leaves `play_auth_sealed` set.
    ///
    /// # Examples
    ///
    /// ```
    /// use librtmp2::session::conn::Conn;
    ///
    /// let mut conn = Conn::new();
    /// assert!(!conn.has_pending_play_authorization());
    /// let _ = conn.complete_play_authorization(1, true);
    /// ```
    pub fn complete_play_authorization(&mut self, request_id: u64, allow: bool) -> Result<()> {
        if !self
            .pending_play_auth
            .as_ref()
            .is_some_and(|pending| pending.request_id == request_id)
        {
            return Ok(());
        }
        let Some(pending) = self.pending_play_auth.take() else {
            return Ok(());
        };
        self.remember_play_auth_id(request_id);
        if allow {
            self.complete_play_authorized(pending.stream_name)
        } else {
            self.send_play_denied()
        }
    }

    /// How many answered request ids are remembered per role. A connection
    /// never has more than one request per role in flight, so a handful covers
    /// every completion that can still arrive; the bound keeps a long-lived
    /// connection from growing this list without limit.
    const RESOLVED_AUTH_ID_MEMORY: usize = 8;

    fn remember_resolved_auth_id(ids: &mut Vec<u64>, request_id: u64) {
        if ids.contains(&request_id) {
            return;
        }
        if ids.len() >= Self::RESOLVED_AUTH_ID_MEMORY {
            ids.remove(0);
        }
        ids.push(request_id);
    }

    fn remember_publish_auth_id(&mut self, request_id: u64) {
        Self::remember_resolved_auth_id(&mut self.resolved_publish_auth_ids, request_id);
    }

    fn remember_play_auth_id(&mut self, request_id: u64) {
        Self::remember_resolved_auth_id(&mut self.resolved_play_auth_ids, request_id);
    }

    /// Drop any in-flight publish/play authorization: the stream it was
    /// requested for is being torn down or replaced, so a later completion must
    /// not resurrect it. The ids are remembered instead of the requests, so the
    /// slot stays free for the next request of that role -- a completion for the
    /// dropped request carries a different id and resolves nothing.
    fn drop_pending_authorizations(&mut self) {
        if let Some(pending) = self.pending_publish_auth.take() {
            self.remember_publish_auth_id(pending.request_id);
        }
        if let Some(pending) = self.pending_play_auth.take() {
            self.remember_play_auth_id(pending.request_id);
        }
    }

    /// Withdraw the opposite role's in-flight request when this role was just
    /// granted the session: the grant takes the connection over, so a decision
    /// for that request must not be able to flip it back. Unlike a teardown
    /// drop, the peer is still waiting for an answer to that transaction, so
    /// send its terminal denial (`NetStream.Play.Failed` /
    /// `NetStream.Publish.BadName`) before forgetting it. The id is remembered
    /// so the host's later completion is the documented no-op and the slot
    /// stays free for the next request of that role.
    fn deny_pending_publish_auth(&mut self) -> Result<()> {
        if let Some(pending) = self.pending_publish_auth.take() {
            self.remember_publish_auth_id(pending.request_id);
            return self.send_publish_denied();
        }
        Ok(())
    }

    fn deny_pending_play_auth(&mut self) -> Result<()> {
        if let Some(pending) = self.pending_play_auth.take() {
            self.remember_play_auth_id(pending.request_id);
            return self.send_play_denied();
        }
        Ok(())
    }

    /// True while this connection is waiting on `complete_publish_authorization`
    /// or `complete_play_authorization`. While pending, no media flows either
    /// direction: `is_active_publisher_stream`/relay delivery both stay gated
    /// on `stream.is_publishing`/`stream.is_playing`, which are only set once
    /// the authorization completes as `Allow`. A request dropped by a stream
    /// teardown, or withdrawn because the opposite role was granted, keeps its
    /// id remembered but not its slot: the withdrawn request was already
    /// answered with a terminal denial, so the stale completion resolves
    /// nothing and the role stays free for a new request.
    ///
    /// # Examples
    ///
    /// ```
    /// use librtmp2::session::conn::Conn;
    ///
    /// let conn = Conn::new();
    /// // Nothing is pending on a fresh connection.
    /// assert!(!conn.has_pending_authorization());
    /// assert!(!conn.has_pending_publish_authorization());
    /// assert!(!conn.has_pending_play_authorization());
    /// ```
    pub fn has_pending_authorization(&self) -> bool {
        self.pending_publish_auth.is_some() || self.pending_play_auth.is_some()
    }

    /// True while a `publish` request is awaiting
    /// `complete_publish_authorization`. Media/route gates on the publish role
    /// use this instead of [`Self::has_pending_authorization`] so a pending
    /// `play` decision cannot stop an authorized publisher's relay.
    ///
    /// # Examples
    ///
    /// ```
    /// use librtmp2::session::conn::Conn;
    ///
    /// let mut conn = Conn::new();
    /// assert!(!conn.has_pending_publish_authorization());
    ///
    /// // Installing a three-state callback does not itself create a pending request;
    /// // only an incoming `publish` command can.
    /// conn.on_publish_auth_cb = Some(|_, _, _| {
    ///     librtmp2::types::AuthorizationResult::Allow
    /// });
    /// assert!(!conn.has_pending_publish_authorization());
    /// ```
    pub fn has_pending_publish_authorization(&self) -> bool {
        self.pending_publish_auth.is_some()
    }

    /// True while a `play` request is awaiting `complete_play_authorization`.
    /// Symmetric counterpart of [`Self::has_pending_publish_authorization`] for
    /// the player-side relay gates.
    ///
    /// # Examples
    ///
    /// ```
    /// use librtmp2::session::conn::Conn;
    ///
    /// let conn = Conn::new();
    /// assert!(!conn.has_pending_play_authorization());
    /// assert!(!conn.has_pending_authorization());
    /// ```
    pub fn has_pending_play_authorization(&self) -> bool {
        self.pending_play_auth.is_some()
    }

    /// Auto-deny any publish/play authorization that has been `Pending`
    /// longer than `timeout`, so a stuck or forgotten integrator worker
    /// cannot hold this connection open forever. Called every
    /// [`crate::server::Server::poll`] tick; harmless when nothing is pending.
    ///
    /// The reap is terminal for this connection: it seals the freed slot
    /// (`publish_auth_sealed`/`play_auth_sealed`) so the request the completion
    /// is still owed can never be confused with one made after the reap, and
    /// returns `true` so the caller tears the connection down (see
    /// [`crate::server::Server::reap_timed_out_pending_auth`]). A completion
    /// that arrives afterwards is a no-op that leaves the seal set.
    pub(crate) fn reap_timed_out_pending_auth(&mut self, timeout: Duration) -> bool {
        let mut reaped = false;
        if let Some(request_id) = self
            .pending_publish_auth
            .as_ref()
            .filter(|p| p.requested_at.elapsed() >= timeout)
            .map(|p| p.request_id)
        {
            self.publish_auth_sealed = true;
            let _ = self.complete_publish_authorization(request_id, false);
            reaped = true;
        }
        if let Some(request_id) = self
            .pending_play_auth
            .as_ref()
            .filter(|p| p.requested_at.elapsed() >= timeout)
            .map(|p| p.request_id)
        {
            self.play_auth_sealed = true;
            let _ = self.complete_play_authorization(request_id, false);
            reaped = true;
        }
        reaped
    }

    /// Decode and dispatch one AMF0 command payload.
    ///
    /// Handles `connect`, `createStream`, `publish`, `play`, `pause`,
    /// `deleteStream`, `closeStream`, `releaseStream`, `FCUnpublish` and
    /// `FCPublish`, plus the `onStatus`/`_result`/`_error` replies a client
    /// sends. Unknown commands are ignored rather than rejected, so a peer
    /// sending an extension command cannot break the session.
    ///
    /// # Errors
    ///
    /// A payload whose command name cannot even be read is **ignored**
    /// (returns `Ok`) rather than rejected, and so is a well-formed but unknown
    /// command name: a peer sending an extension command must not break the
    /// session. Errors come from a known command with malformed arguments.
    ///
    /// # Examples
    ///
    /// ```
    /// use librtmp2::session::conn::Conn;
    ///
    /// let mut conn = Conn::new();
    ///
    /// // A payload with no readable command name is ignored, not an error.
    /// conn.handle_command(&[0xFF, 0xFF]).unwrap();
    ///
    /// // A well-formed but unknown command name is ignored.
    /// let mut buf = librtmp2::buffer::Buffer::new();
    /// librtmp2::amf::amf0::write_string(&mut buf, "onSomethingElse").unwrap();
    /// conn.handle_command(buf.peek()).unwrap();
    /// ```
    pub fn handle_command(&mut self, payload: &[u8]) -> Result<()> {
        let mut buf = Buffer::from_slice(payload);
        let mut name_buf = [0u8; 64];
        if command::peek_name(&mut buf, &mut name_buf).is_err() {
            return Ok(());
        }
        let name = std::str::from_utf8(&name_buf)
            .unwrap_or("")
            .trim_end_matches('\0');
        crate::log_debug!(
            "{}: command {name:?} in state {:?}",
            self.log_peer(),
            self.state
        );
        match name {
            "connect" => {
                // A connection may only negotiate its app namespace once. Without
                // this guard a peer that's already publishing/playing under an
                // authorized app could send a second `connect` with a different
                // app, silently repointing `self.app` (and therefore relay/cache
                // routing) to a namespace `on_publish_cb`/`on_play_cb` never
                // authorized -- cache poisoning / cross-app playback.
                if self.state >= ConnState::AppConnected {
                    return Ok(());
                }
                let mut info = ConnectInfo::default();
                let Ok(object_encoding) = command::read_connect_with_encoding(&mut buf, &mut info)
                else {
                    self.send_command_error(
                        info.transaction_id,
                        "NetConnection.Connect.Rejected",
                        "Invalid connect command or capability negotiation.",
                    )?;
                    return Ok(());
                };
                self.app = match command::decode_route_amf_string(&info.app) {
                    Ok(app) => app,
                    Err(_) => {
                        self.send_command_error(
                            info.transaction_id,
                            "NetConnection.Connect.Rejected",
                            "Invalid connect app name.",
                        )?;
                        return Ok(());
                    }
                };
                if self.app.is_empty() {
                    self.send_command_error(
                        info.transaction_id,
                        "NetConnection.Connect.Rejected",
                        "Empty connect app name.",
                    )?;
                    return Ok(());
                }
                let needs_caps = info.has_four_cc_list
                    || info.has_caps_ex
                    || info.has_video_four_cc_info_map
                    || info.has_reconnect;
                if needs_caps {
                    let _ =
                        state_machine::conn_transition(&mut self.state, ConnState::CapsNegotiated);
                }
                let negotiated = if needs_caps {
                    let caps = negotiate_caps(&info);
                    self.negotiated_caps = caps.clone();
                    Some(caps)
                } else {
                    None
                };
                self.connect_object_encoding = object_encoding;
                crate::log_info!(
                    "{}: connect app={:?} tcUrl={:?} flashVer={:?} objectEncoding={} e-rtmp={}",
                    self.log_peer(),
                    redact_url_query(&self.app),
                    redact_url_query(&cstr_lossy(&info.tc_url)),
                    cstr_lossy(&info.flash_ver),
                    object_encoding,
                    needs_caps
                );
                let _ = state_machine::conn_transition(&mut self.state, ConnState::AppConnected);
                self.send_connect_response(info.transaction_id, negotiated.as_ref())?;
                if !self.connect_cb_fired {
                    self.connect_cb_fired = true;
                    if let Some(cb) = self.on_connect_cb {
                        cb();
                    }
                }
            }
            "createStream" => {
                if self.state < ConnState::AppConnected {
                    return self.send_onstatus(
                        0,
                        "error",
                        "NetStream.Failed",
                        "connect required before createStream",
                    );
                }
                let mut txn = None;
                let parsed = command::read_create_stream_partial(&mut buf, &mut txn);
                let Some(txn) = txn else {
                    // No transaction id to match an `_error` against.
                    return self.send_onstatus(
                        0,
                        "error",
                        "NetStream.Failed",
                        "Invalid createStream",
                    );
                };
                if parsed.is_err() {
                    // Echo the request's transaction id: a createStream refused
                    // without one leaves the client unable to resolve the
                    // request it is still waiting on.
                    return self.send_command_error(
                        txn,
                        "NetStream.Failed",
                        "Invalid createStream",
                    );
                }
                // Cap *concurrent* streams, not the lifetime id counter: a
                // fresh createStream replaces current_stream (net zero), so a
                // long-lived connection that repeatedly creates streams must
                // never be permanently locked out once `next_stream_id` passes
                // the limit. `next_stream_id` stays a pure id generator.
                let replacing_stream = self.current_stream.is_some();
                let projected_stream_count = if replacing_stream {
                    self.active_stream_count
                } else {
                    self.active_stream_count.saturating_add(1)
                };
                if projected_stream_count > MAX_STREAMS_PER_CONN {
                    self.send_command_error(txn, "NetStream.Failed", "Too many streams")?;
                } else {
                    // A fresh createStream replaces current_stream outright;
                    // if the stream it's replacing was actively publishing,
                    // that route is being abandoned and must be evicted now
                    // rather than left as a dangling cache-key tracking
                    // entry until this connection eventually disconnects.
                    let was_active = self
                        .current_stream
                        .as_ref()
                        .is_some_and(|s| s.is_publishing || s.is_playing);
                    self.evict_active_publish_route();
                    // Mirror FCUnpublish/deleteStream/closeStream: a fresh
                    // createStream abandons the current publish/play role but
                    // must not leave a stale `relay_enabled` from a prior
                    // integrator approval, or `defer_media_relay` servers can
                    // be bypassed by createStream -> publish without
                    // re-authorization.
                    self.relay_enabled = false;
                    // Withdraw any in-flight authorization for the replaced
                    // stream: a late completion must be the documented no-op,
                    // not a grant for the new stream.
                    self.drop_pending_authorizations();
                    self.active_stream_count = projected_stream_count;
                    self.next_stream_id += 1;
                    let stream_id = self.next_stream_id;
                    self.current_stream = Some(Box::new(Stream::new(stream_id)));
                    // Replacing a live play/publish role is a role switch, not
                    // an idle teardown: without a fresh window the reaper sees
                    // an idle stream on a long-lived connection and closes it
                    // before the client's publish/play on the new stream is
                    // read. A peer that only cycles publishâ†’createStream with
                    // no media is still bounded by the publish-media squat
                    // timer, and `teardown_refreshes_setup_timer` grants the
                    // window only after media actually flowed or was sent.
                    if was_active && self.teardown_refreshes_setup_timer() {
                        self.session_setup_started = Instant::now();
                    }
                    let _ =
                        state_machine::conn_transition(&mut self.state, ConnState::StreamCreated);
                    self.send_create_stream_response(txn, stream_id)?;
                }
            }
            "publish" => {
                let mut publish_type = [0u8; 64];
                let Some(name_str) = self.read_stream_name(
                    &mut buf,
                    Some(publish_type.as_mut()),
                    "NetStream.Publish.BadName",
                    "NetStream.Publish.BadConnection",
                )?
                else {
                    return Ok(());
                };
                // A decision is already in flight for this role -- never
                // overwrite `pending_publish_auth` with a second request, or
                // the completion that eventually arrives would authorize
                // whichever stream name was stored last rather than the one the
                // resolving decision was for. A slot sealed by the reap is off
                // limits for the same reason: the reap already answered that
                // request, so its completion must not be able to reach a
                // request made after it.
                if self.pending_publish_auth.is_some() || self.publish_auth_sealed {
                    return self.send_publish_denied();
                }
                if let Some(cb) = self.c_publish_auth.callback {
                    if !c_auth_allows(
                        cb,
                        self.conn_id,
                        &self.app,
                        &name_str,
                        self.c_publish_auth.userdata,
                    ) {
                        return self.send_publish_denied();
                    }
                } else if let Some(cb) = self.on_publish_auth_cb {
                    match cb(self.conn_id, &self.app, &name_str) {
                        AuthorizationResult::Allow => {}
                        AuthorizationResult::Deny => {
                            return self.send_publish_denied();
                        }
                        AuthorizationResult::Pending { request_id } => {
                            if self.resolved_publish_auth_ids.contains(&request_id) {
                                // This connection already answered a request
                                // with this id, so the completion still owed for
                                // it is indistinguishable from the one this
                                // request would wait for. Refuse rather than
                                // let a stale decision resolve the new stream.
                                return self.send_publish_denied();
                            }
                            self.pending_publish_auth = Some(PendingAuth {
                                stream_name: name_str,
                                requested_at: Instant::now(),
                                request_id,
                            });
                            return Ok(());
                        }
                    }
                } else {
                    if self.on_publish_cb.is_none() && self.requires_explicit_publish_auth() {
                        return self.send_publish_denied();
                    }
                    if let Some(cb) = self.on_publish_cb {
                        if !cb(self.conn_id, &self.app, &name_str) {
                            return self.send_publish_denied();
                        }
                    }
                }
                self.complete_publish_authorized(name_str)?;
            }
            "play" => {
                let Some(name_str) = self.read_stream_name(
                    &mut buf,
                    None,
                    "NetStream.Play.Failed",
                    "NetStream.Play.BadConnection",
                )?
                else {
                    return Ok(());
                };
                // See the matching guard in the "publish" arm above: never let
                // a second request overwrite an in-flight `pending_play_auth`,
                // or claim a slot the reap has already sealed.
                if self.pending_play_auth.is_some() || self.play_auth_sealed {
                    return self.send_play_denied();
                }
                if let Some(cb) = self.c_play_auth.callback {
                    if !c_auth_allows(
                        cb,
                        self.conn_id,
                        &self.app,
                        &name_str,
                        self.c_play_auth.userdata,
                    ) {
                        return self.send_play_denied();
                    }
                } else if let Some(cb) = self.on_play_auth_cb {
                    match cb(self.conn_id, &self.app, &name_str) {
                        AuthorizationResult::Allow => {}
                        AuthorizationResult::Deny => {
                            return self.send_play_denied();
                        }
                        AuthorizationResult::Pending { request_id } => {
                            if self.resolved_play_auth_ids.contains(&request_id) {
                                // See the matching guard in the "publish" arm:
                                // an id this connection already answered cannot
                                // be told apart from the completion still owed
                                // for the earlier request.
                                return self.send_play_denied();
                            }
                            self.pending_play_auth = Some(PendingAuth {
                                stream_name: name_str,
                                requested_at: Instant::now(),
                                request_id,
                            });
                            return Ok(());
                        }
                    }
                } else {
                    if self.on_play_cb.is_none() && self.requires_explicit_play_auth() {
                        return self.send_play_denied();
                    }
                    if let Some(cb) = self.on_play_cb {
                        if !cb(self.conn_id, &self.app, &name_str) {
                            return self.send_play_denied();
                        }
                    }
                }
                self.complete_play_authorized(name_str)?;
            }
            "FCUnpublish" | "deleteStream" => {
                // The client is explicitly tearing down its publish or play
                // role -- deleteStream is sent by both publishers and
                // players, not just publishers, so this must clear
                // is_playing too or a player using deleteStream would never
                // be considered idle (see `session_setup_timed_out`).
                // Release the claimed publish route now rather than holding
                // it until the TCP connection eventually closes, so a
                // different connection can immediately republish the same
                // (app, stream) route.
                let was_active = self
                    .current_stream
                    .as_ref()
                    .is_some_and(|s| s.is_publishing || s.is_playing);
                self.evict_active_publish_route();
                if let Some(ref mut stream) = self.current_stream {
                    stream.is_publishing = false;
                    stream.is_playing = false;
                    // Matches closeStream: play() never resets `paused`, so
                    // a stale true here would leave a later play on this
                    // connection silently receiving no relayed frames
                    // (relay delivery is gated on !paused).
                    stream.paused = false;
                }
                self.relay_congestion = None;
                // Free this stream's slot for the concurrent-stream cap.
                self.active_stream_count = self.active_stream_count.saturating_sub(1);
                // Give this connection a fresh setup-timeout window now that
                // it's gone idle, rather than treating the moment it stops
                // publishing/playing as an immediate setup failure --
                // otherwise a client that has been legitimately active for a
                // long time gets reaped the instant it tears down if it
                // doesn't restart within whatever's left of the original 10s
                // window (see `session_setup_timed_out`). Only reset when
                // this was a genuine active->idle transition: a peer that
                // was never active gets no reset here, so it can't use
                // repeated FCUnpublish/deleteStream calls to keep dodging
                // the reaper forever.
                if was_active && self.teardown_refreshes_setup_timer() {
                    self.session_setup_started = Instant::now();
                }
                // Clear relay_enabled along with the publish role: with
                // `defer_media_relay`, the publish handler leaves it
                // untouched on the next `publish` (the integrator must
                // explicitly re-authorize it via on_publish_cb), so a stale
                // `true` here would let a new publish on this connection
                // relay before it's actually re-authorized.
                self.relay_enabled = false;
                // Withdraw any in-flight authorization for the torn-down
                // stream: a late completion must be the documented no-op,
                // not a grant.
                self.drop_pending_authorizations();
                if let Some(sid) = self.current_stream.as_ref().map(|s| s.stream_id) {
                    let _ = self.send_stream_lifecycle_eof(sid);
                }
            }
            "FCPublish" => {}
            "releaseStream" => {
                let mut stream_name = [0u8; 256];
                if command::read_release_stream(&mut buf, &mut stream_name).is_ok() {
                    if let Ok(name_str) = command::decode_route_amf_string(&stream_name) {
                        if !name_str.is_empty() {
                            // Force-releasing a route can evict a *different*,
                            // still-live connection's active publish claim, so
                            // this stays a safe no-op unless the host
                            // explicitly authorizes it -- unlike
                            // on_media_cb/on_publish_cb, there is no
                            // permissive default here.
                            let authorized = self
                                .on_release_stream_cb
                                .is_some_and(|cb| cb(self.conn_id, &self.app, &name_str));
                            if authorized {
                                if let Some(ref routes) = self.publish_routes {
                                    routes.force_release(&self.app, &name_str);
                                    // An integrator may pin `relay_key` to a
                                    // different route (librtmp2-server uses the
                                    // database stream id), and the claimed route
                                    // then lives under that key. Only the
                                    // explicitly pinned key is released here:
                                    // the fallback used for media routing may be
                                    // the currently played stream, which this
                                    // callback was not authorized to evict.
                                    let pinned = self.relay_key.clone();
                                    if !pinned.is_empty()
                                        && pinned != name_str
                                        && !self
                                            .current_stream
                                            .as_ref()
                                            .is_some_and(|s| s.is_playing)
                                    {
                                        routes.force_release(&self.app, &pinned);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            "pause" => {
                if let Ok(pause_flag) = command::read_pause(&mut buf) {
                    if let Some(ref mut stream) = self.current_stream {
                        if pause_flag && stream.is_playing && !stream.paused {
                            // Give paused players the same setup-timeout grace
                            // window as FCUnpublish/deleteStream so a brief pause
                            // during playback is not reaped immediately. Require
                            // relay activity since the previous grace reset; the
                            // lifetime `media_bytes_sent` counter alone would let
                            // historical bytes power unlimited pause cycling.
                            if self.media_bytes_sent > self.pause_grace_media_bytes_sent {
                                self.session_setup_started = Instant::now();
                                self.pause_grace_media_bytes_sent = self.media_bytes_sent;
                            }
                        }
                        stream.paused = pause_flag;
                    }
                    if !pause_flag {
                        // Nothing was relayed while paused, so congestion
                        // from before the pause no longer reflects the
                        // player's backlog.
                        self.relay_congestion = None;
                    }
                    let sid = self
                        .current_stream
                        .as_ref()
                        .map(|s| s.stream_id)
                        .unwrap_or(0);
                    let (code, desc) = if pause_flag {
                        ("NetStream.Pause.Notify", "Paused")
                    } else {
                        ("NetStream.Unpause.Notify", "Unpaused")
                    };
                    self.send_onstatus(sid, "status", code, desc)?;
                }
            }
            "seek" => {
                let _millis = command::read_seek(&mut buf).unwrap_or(0.0);
                let sid = self
                    .current_stream
                    .as_ref()
                    .map(|s| s.stream_id)
                    .unwrap_or(0);
                self.send_onstatus(sid, "status", "NetStream.Seek.Notify", "Seeking")?;
            }
            "receiveAudio" => {
                if let Ok(flag) = command::read_bool_command(&mut buf) {
                    if let Some(ref mut stream) = self.current_stream {
                        stream.receive_audio = flag;
                    }
                }
            }
            "receiveVideo" => {
                if let Ok(flag) = command::read_bool_command(&mut buf) {
                    if let Some(ref mut stream) = self.current_stream {
                        stream.receive_video = flag;
                    }
                }
            }
            "closeStream" => {
                let target_id = command::read_close_stream(&mut buf)
                    .ok()
                    .flatten()
                    .or_else(|| self.current_stream.as_ref().map(|s| s.stream_id))
                    .unwrap_or(0);
                if self.current_stream.as_ref().map(|s| s.stream_id) == Some(target_id) {
                    let was_active = self
                        .current_stream
                        .as_ref()
                        .is_some_and(|s| s.is_publishing || s.is_playing);
                    self.evict_active_publish_route();
                    if let Some(ref mut stream) = self.current_stream {
                        stream.is_playing = false;
                        stream.is_publishing = false;
                        stream.paused = false;
                    }
                    self.relay_congestion = None;
                    // Free this stream's slot for the concurrent-stream cap.
                    self.active_stream_count = self.active_stream_count.saturating_sub(1);
                    // See the matching comment in the FCUnpublish/deleteStream
                    // arm: give this connection a fresh setup-timeout window
                    // now that it's gone idle, but only on a genuine
                    // active->idle transition -- a peer that was never
                    // publishing/playing gets no reset, so it can't use
                    // repeated closeStream calls to dodge the reaper forever.
                    if was_active && self.teardown_refreshes_setup_timer() {
                        self.session_setup_started = Instant::now();
                    }
                    self.relay_enabled = false;
                    // Withdraw any in-flight authorization for the closed
                    // stream: a late completion must be the documented no-op,
                    // not a grant.
                    self.drop_pending_authorizations();
                    let _ = self.send_stream_lifecycle_eof(target_id);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Send the `_result` reply to a `connect` command.
    ///
    /// Emits the RTMP control messages a server must send first
    /// (WindowAckSize, SetPeerBandwidth, SetChunkSize), then the AMF0 `_result`
    /// with the server properties FMS/nginx-rtmp/SRS send. When `caps` is
    /// `Some`, the negotiated E-RTMP v2 capabilities are appended to the same
    /// object.
    ///
    /// `transaction_id` must echo the id from the peer's `connect` command.
    ///
    /// # Errors
    ///
    /// Propagates encoding and buffer-growth failures.
    ///
    /// # Examples
    ///
    /// ```
    /// use librtmp2::session::conn::Conn;
    ///
    /// let mut conn = Conn::new();
    /// // `None` means "no Enhanced RTMP capabilities negotiated".
    /// conn.send_connect_response(1.0, None).unwrap();
    ///
    /// // Emits WindowAckSize, SetPeerBandwidth, SetChunkSize and the `_result`.
    /// assert!(conn.send_buffer.available() > 0);
    /// ```
    pub fn send_connect_response(
        &mut self,
        transaction_id: f64,
        caps: Option<&NegotiatedCaps>,
    ) -> Result<()> {
        let win = SERVER_WINDOW_ACK_SIZE.to_be_bytes();
        self.send_control(0x05, &win)?;
        let mut bw = [0u8; 5];
        let bw_val = SERVER_PEER_BANDWIDTH.to_be_bytes();
        bw[..4].copy_from_slice(&bw_val);
        bw[4] = PEER_BANDWIDTH_DYNAMIC;
        self.send_control(0x06, &bw)?;
        let cs = self.chunk_size.to_be_bytes();
        self.send_control(0x01, &cs)?;
        // Negotiation complete: subsequent server chunks use the announced
        // size (connect AMF above was still at 128). Inbound parsing keeps the
        // default until the peer sends its own SetChunkSize.
        self.activate_announced_chunk_size();
        let mut amf_buf = Buffer::with_capacity(512);
        crate::amf::amf0::write_string(&mut amf_buf, "_result")?;
        crate::amf::amf0::write_number(&mut amf_buf, transaction_id)?;
        // Server properties, as FMS/nginx-rtmp/SRS send them. Some hardware
        // encoders expect an object here and hang up on `null`.
        crate::amf::amf0::write_object_begin(&mut amf_buf)?;
        crate::amf::amf0::write_object_key(&mut amf_buf, "fmsVer")?;
        crate::amf::amf0::write_string(&mut amf_buf, CONNECT_FMS_VERSION)?;
        crate::amf::amf0::write_object_key(&mut amf_buf, "capabilities")?;
        crate::amf::amf0::write_number(&mut amf_buf, CONNECT_CAPABILITIES)?;
        crate::amf::amf0::write_object_key(&mut amf_buf, "mode")?;
        crate::amf::amf0::write_number(&mut amf_buf, 1.0)?;
        crate::amf::amf0::write_object_end(&mut amf_buf)?;
        crate::amf::amf0::write_object_begin(&mut amf_buf)?;
        crate::amf::amf0::write_object_key(&mut amf_buf, "level")?;
        crate::amf::amf0::write_string(&mut amf_buf, "status")?;
        crate::amf::amf0::write_object_key(&mut amf_buf, "code")?;
        crate::amf::amf0::write_string(&mut amf_buf, "NetConnection.Connect.Success")?;
        crate::amf::amf0::write_object_key(&mut amf_buf, "description")?;
        crate::amf::amf0::write_string(&mut amf_buf, "Connection succeeded.")?;
        crate::amf::amf0::write_object_key(&mut amf_buf, "objectEncoding")?;
        crate::amf::amf0::write_number(&mut amf_buf, self.connect_object_encoding)?;
        if let Some(caps) = caps {
            write_negotiated_caps(&mut amf_buf, caps)?;
        }
        crate::amf::amf0::write_object_end(&mut amf_buf)?;
        self.send_command(0, amf_buf.as_slice())
    }

    /// Answer a command with an AMF0 `_error` reply.
    ///
    /// `code` is the `NetConnection`/`NetStream` status code (for example
    /// `"NetConnection.Call.Failed"`) and `description` is the free-form
    /// human-readable message. Sent on message stream 0 with `transaction_id`
    /// echoed from the request.
    ///
    /// # Errors
    ///
    /// Propagates encoding and buffer-growth failures.
    ///
    /// # Examples
    ///
    /// ```
    /// use librtmp2::session::conn::Conn;
    ///
    /// let mut conn = Conn::new();
    /// conn.send_command_error(1.0, "NetConnection.Call.Failed", "unsupported")
    ///     .unwrap();
    /// assert!(conn.send_buffer.available() > 0);
    /// ```
    pub fn send_command_error(
        &mut self,
        transaction_id: f64,
        code: &str,
        description: &str,
    ) -> Result<()> {
        crate::log_warn!(
            "{}: answering command (txn {transaction_id}) with _error {code}: {description}",
            self.log_peer()
        );
        let mut amf_buf = Buffer::with_capacity(256);
        command::build_error(&mut amf_buf, transaction_id, code, description)?;
        self.send_command(0, amf_buf.as_slice())
    }

    /// Send the `_result` reply to a `createStream` command.
    ///
    /// `stream_id` is the message stream id to hand the peer; the connection
    /// already recorded it in [`Conn::next_stream_id`].
    ///
    /// # Errors
    ///
    /// Propagates encoding and buffer-growth failures.
    ///
    /// # Examples
    ///
    /// ```
    /// use librtmp2::session::conn::Conn;
    ///
    /// let mut conn = Conn::new();
    /// conn.send_create_stream_response(4.0, 1).unwrap();
    /// assert!(conn.send_buffer.available() > 0);
    /// ```
    pub fn send_create_stream_response(
        &mut self,
        transaction_id: f64,
        stream_id: u32,
    ) -> Result<()> {
        let mut amf_buf = Buffer::with_capacity(256);
        command::build_create_stream_result(&mut amf_buf, transaction_id, stream_id as f64)?;
        self.send_command(0, amf_buf.as_slice())
    }

    /// Send an `onStatus` command to the peer.
    ///
    /// `level` is the RTMP status level (`"status"`, `"warning"` or
    /// `"error"`), `code` the status code (e.g. `"NetStream.Publish.Start"`),
    /// and `description` a human-readable message. Errors are also logged at
    /// warn level. `stream_id` selects the message stream the status applies to.
    ///
    /// # Errors
    ///
    /// Propagates encoding and buffer-growth failures.
    ///
    /// # Examples
    ///
    /// ```
    /// use librtmp2::session::conn::Conn;
    ///
    /// let mut conn = Conn::new();
    /// conn.send_onstatus(1, "status", "NetStream.Publish.Start", "publishing")
    ///     .unwrap();
    ///
    /// // The reply is staged in the send buffer, ready for `flush`.
    /// assert!(conn.send_buffer.available() > 0);
    /// ```
    pub fn send_onstatus(
        &mut self,
        stream_id: u32,
        level: &str,
        code: &str,
        description: &str,
    ) -> Result<()> {
        if level == "error" {
            crate::log_warn!(
                "{}: onStatus error {code} on stream {stream_id}: {description}",
                self.log_peer()
            );
        } else {
            crate::log_debug!("{}: onStatus {code} on stream {stream_id}", self.log_peer());
        }
        let mut amf_buf = Buffer::with_capacity(512);
        command::build_onstatus(&mut amf_buf, level, code, description)?;
        self.send_command(stream_id, amf_buf.as_slice())
    }

    /// Answer a `publish`/`play` request this connection cannot honor and
    /// report no stream name for it. Both arms report on stream 0 at level
    /// `error` and differ only in the `NetStream` code the client matches on;
    /// `desc` names the fault.
    fn refuse_stream_request(&mut self, code: &str, desc: &str) -> Result<Option<String>> {
        self.send_onstatus(0, "error", code, desc)?;
        Ok(None)
    }

    /// Read the stream name a `publish`/`play` body carried and check that a
    /// stream exists to put it on. A name the command or its AMF string
    /// decoder rejected, an empty name, and a missing stream are all answered
    /// with the calling arm's `NetStream` codes -- the client sees the same
    /// onStatus it saw when each arm spelled this out. `Ok(None)` means the
    /// client was already answered, so the caller must stop handling the
    /// command. `publish_type` is `Some` for a `publish` body, which carries a
    /// publish-type argument after the name; a `play` body has none.
    fn read_stream_name(
        &mut self,
        buf: &mut Buffer,
        publish_type: Option<&mut [u8]>,
        code: &str,
        no_stream_code: &str,
    ) -> Result<Option<String>> {
        let mut stream_name = [0u8; 256];
        let read = match publish_type {
            Some(publish_type) => command::read_publish(buf, &mut stream_name, publish_type),
            None => command::read_play(buf, &mut stream_name),
        };
        if read.is_err() {
            return self.refuse_stream_request(code, "Invalid stream name");
        }
        let name = match command::decode_route_amf_string(&stream_name) {
            Ok(name) => name,
            Err(_) => return self.refuse_stream_request(code, "Invalid stream name"),
        };
        if name.is_empty() {
            return self.refuse_stream_request(code, "Empty stream name");
        }
        if self.current_stream.is_none() {
            return self.refuse_stream_request(no_stream_code, "No stream created");
        }
        Ok(Some(name))
    }

    /// Ask the client to reconnect, per the E-RTMP v2 reconnect mechanism:
    /// sends `NetConnection.Connect.ReconnectRequest` on the connection
    /// (stream id 0). `tc_url` redirects the client to a different server;
    /// `None` tells it to reuse its current connection URL. The client is
    /// expected to keep streaming through the next media boundary, then
    /// establish a new connection and disconnect from this one -- this call
    /// only sends the request, it does not close the connection itself.
    ///
    /// # Examples
    ///
    /// ```
    /// use librtmp2::session::conn::Conn;
    ///
    /// let mut conn = Conn::new();
    /// // `None` means "reuse your current URL"; `Some(url)` redirects.
    /// conn.send_reconnect_request(None, Some("draining")).unwrap();
    ///
    /// assert!(conn.send_buffer.available() > 0);
    /// ```
    pub fn send_reconnect_request(
        &mut self,
        tc_url: Option<&str>,
        description: Option<&str>,
    ) -> Result<()> {
        let mut amf_buf = Buffer::with_capacity(512);
        command::build_reconnect_request(&mut amf_buf, tc_url, description)?;
        self.send_command(0, amf_buf.as_slice())
    }

    /// Write as much of [`Conn::send_buffer`] to the socket as it accepts.
    ///
    /// Non-blocking: stops at the first short write and keeps the remainder
    /// queued for the next call. Releases buffer capacity once the queue drains
    /// and tracks send progress for stall detection. Safe to call on a
    /// connection with no transport, in which case it is a no-op.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorCode::Io`] when the socket reports a fatal error.
    ///
    /// # Examples
    ///
    /// ```
    /// use librtmp2::session::conn::Conn;
    ///
    /// // Nothing queued and no socket: flushing is a no-op.
    /// let mut conn = Conn::new();
    /// conn.flush().unwrap();
    /// ```
    pub fn flush(&mut self) -> Result<()> {
        if self.client_fd == crate::net::INVALID_SOCKET || self.send_buffer.available() == 0 {
            self.commit_flushed_ping();
            return Ok(());
        }
        while self.send_buffer.available() > 0 {
            let Some(transport) = self.transport.as_mut() else {
                break;
            };
            let n = transport.try_send(self.send_buffer.peek(), &mut 0i32)?;
            if n == 0 {
                break;
            }
            self.send_buffer.drain(n);
            self.note_bytes_sent(n);
        }
        if self.send_buffer.available() == 0 {
            // Fully flushed: release capacity a keyframe burst grew the
            // buffer to, instead of pinning it for the life of the player.
            self.send_buffer.reset();
            self.send_stalled_since = None;
        } else if self.transport.is_some() && self.send_stalled_since.is_none() {
            self.send_stalled_since = Some(Instant::now());
        }
        self.commit_flushed_ping();
        Ok(())
    }

    /// Account `n` bytes that reached the socket, in queue order.
    fn note_bytes_sent(&mut self, n: usize) {
        if n > 0 {
            self.send_stalled_since = None;
        }
        self.send_progress_bytes = self.send_progress_bytes.saturating_add(n);
        if self.send_progress_bytes >= SEND_PROGRESS_BYTES {
            self.send_progress_bytes = 0;
            self.last_send_progress = Some(Instant::now());
        }
        if let Some(ref mut queued) = self.queued_ping {
            queued.bytes_until_flushed = queued.bytes_until_flushed.saturating_sub(n);
        }
    }

    /// Drop the transport and clear the embedder-visible fd copy.
    ///
    /// # Examples
    ///
    /// ```
    /// use librtmp2::net::INVALID_SOCKET;
    /// use librtmp2::session::conn::Conn;
    ///
    /// let mut conn = Conn::new();
    /// conn.disconnect_transport();
    ///
    /// // After teardown there is no transport and the fd copy is invalid.
    /// assert!(conn.transport.is_none());
    /// assert_eq!(conn.get_fd(), INVALID_SOCKET);
    /// ```
    pub fn disconnect_transport(&mut self) {
        self.transport = None;
        self.client_fd = crate::net::INVALID_SOCKET;
    }

    fn commit_flushed_ping(&mut self) {
        let Some(queued) = self.queued_ping.as_ref() else {
            return;
        };
        if queued.bytes_until_flushed > 0 {
            return;
        }
        let now = Instant::now();
        self.pending_pings.insert(queued.token, now);
        self.last_ping_sent = Some(now);
        self.queued_ping = None;
    }

    /// Queue one audio/video/script message for sending.
    ///
    /// Chunks `payload` with this connection's outbound chunk size and stages it
    /// in [`Conn::send_buffer`]; call [`Conn::flush`] to push it to the socket.
    /// Updated codec/session state (detected codec, sequence-header caching,
    /// media byte telemetry) is handled by the caller, not here.
    ///
    /// `timestamp` is the RTMP message timestamp in milliseconds.
    ///
    /// # Errors
    ///
    /// Propagates buffer-growth failures from the chunk writer.
    ///
    /// # Examples
    ///
    /// ```
    /// use librtmp2::session::conn::Conn;
    /// use librtmp2::types::FrameType;
    ///
    /// let mut conn = Conn::new();
    /// conn.send_frame(FrameType::Script, 0, &[0x02, 0x00, 0x0A]).unwrap();
    /// // The message is chunked into the send buffer, ready for `flush`.
    /// assert!(conn.send_buffer.available() > 0);
    /// ```
    pub fn send_frame(
        &mut self,
        frame_type: FrameType,
        timestamp: u32,
        payload: &[u8],
    ) -> Result<()> {
        let chunk_size = self.media_chunk_size();
        let msg_stream_id = self.media_stream_id();
        write_media_message(
            &mut self.send_buffer,
            &mut self.media_out_headers,
            self.compact_media_headers,
            MediaMessageInfo {
                frame_type,
                msg_stream_id,
                timestamp,
            },
            payload,
            chunk_size,
        )?;
        self.media_bytes_sent = self.media_bytes_sent.saturating_add(payload.len() as u64);
        Ok(())
    }

    /// Send an AMF0 data message (e.g. onMetaData) on the current stream.
    ///
    /// # Examples
    ///
    /// ```
    /// use librtmp2::session::conn::Conn;
    ///
    /// let mut conn = Conn::new();
    /// // An AMF0 data message body, e.g. a script tag payload.
    /// conn.send_data_message(0, &[0x02, 0x00, 0x0A]).unwrap();
    /// assert!(conn.send_buffer.available() > 0);
    /// ```
    pub fn send_data_message(&mut self, timestamp: u32, payload: &[u8]) -> Result<()> {
        self.send_frame(FrameType::Script, timestamp, payload)
    }

    /// Outbound chunk size used for media on this connection. Together with
    /// the frame's chunk stream and timestamp it fully determines the chunk
    /// body [`encode_media_body`] produces, so the relay fan-out can chunk a
    /// frame once and share the body among every player on the same chunk
    /// size; only the (per-player, delta-compressed) first header differs.
    pub(crate) fn media_chunk_size(&self) -> usize {
        match self.active_chunk_size {
            0 => 128,
            n => n as usize,
        }
    }

    /// Queue a media message whose chunk body was already produced by
    /// [`encode_media_body`] for this connection's
    /// [`media_chunk_size`](Self::media_chunk_size). Writes this
    /// connection's own first-chunk header in front of it.
    pub(crate) fn send_encoded_media_body(
        &mut self,
        frame_type: FrameType,
        timestamp: u32,
        payload_len: usize,
        body: &[u8],
    ) -> Result<()> {
        let msg_stream_id = self.media_stream_id();
        let msg = MediaMessageInfo {
            frame_type,
            msg_stream_id,
            timestamp,
        };
        write_media_message_with_body(
            &mut self.send_buffer,
            &mut self.media_out_headers,
            self.compact_media_headers,
            msg,
            payload_len,
            body,
        )?;
        self.media_bytes_sent = self.media_bytes_sent.saturating_add(payload_len as u64);
        Ok(())
    }

    /// Whether relayed media can be staged for [`Self::send_staged_media`]
    /// instead of copied into the send buffer: nothing is queued ahead of
    /// it and the socket takes a vectored write (plaintext).
    pub(crate) fn can_stage_media(&self) -> bool {
        self.send_buffer.available() == 0
            && self.client_fd != crate::net::INVALID_SOCKET
            && self.transport.as_ref().is_some_and(|t| !t.is_tls())
    }

    /// Stage a media message whose chunk body [`encode_media_body`]
    /// already produced for this connection's chunk size: choose and
    /// commit this connection's first-chunk header and append it to
    /// `headers`, returning its length. The caller must hand the header
    /// and body, in order with every other message it stages for this
    /// connection, to [`Self::send_staged_media`] before anything else is
    /// queued on it.
    pub(crate) fn stage_encoded_media_body(
        &mut self,
        frame_type: FrameType,
        timestamp: u32,
        payload_len: usize,
        body_len: usize,
        headers: &mut Buffer,
    ) -> Result<usize> {
        let header = self.media_out_headers.choose(
            self.compact_media_headers,
            frame_type,
            self.media_stream_id(),
            timestamp,
            payload_len,
        )?;
        let head_len = header.encoded_len();
        headers.reserve(head_len)?;
        header.write(headers)?;
        self.media_out_headers.commit(header);
        self.media_bytes_sent = self.media_bytes_sent.saturating_add(payload_len as u64);
        self.staged_media_bytes = self.staged_media_bytes.saturating_add(head_len + body_len);
        Ok(head_len)
    }

    /// Bytes staged by [`Self::stage_encoded_media_body`] and not yet sent.
    pub(crate) fn staged_media_bytes(&self) -> usize {
        self.staged_media_bytes
    }

    /// Send the staged messages' `parts` (headers and bodies, in order)
    /// straight to the socket in as few `sendmsg` calls as the socket
    /// takes, and queue only what it does not take. A player that keeps
    /// up then never holds a copy of a relayed frame, and its send buffer
    /// never grows to keyframe size.
    pub(crate) fn send_staged_media(&mut self, parts: &[&[u8]]) -> Result<()> {
        self.staged_media_bytes = 0;
        let mut next = 0;
        let mut offset = 0;
        while next < parts.len() {
            let Some(transport) = self.transport.as_mut() else {
                break;
            };
            let mut sent = transport.try_send_vectored(&parts[next..], offset, &mut 0i32)?;
            if sent == 0 {
                break;
            }
            self.note_bytes_sent(sent);
            // Advance past what went out.
            while sent > 0 {
                let left = parts[next].len() - offset;
                if sent < left {
                    offset += sent;
                    sent = 0;
                } else {
                    sent -= left;
                    next += 1;
                    offset = 0;
                }
            }
        }
        if next < parts.len() {
            let rest = parts[next].len() - offset
                + parts[next + 1..].iter().map(|p| p.len()).sum::<usize>();
            self.send_buffer.reserve(rest)?;
            self.send_buffer.write(&parts[next][offset..])?;
            for part in &parts[next + 1..] {
                self.send_buffer.write(part)?;
            }
        }
        Ok(())
    }

    fn media_stream_id(&self) -> u32 {
        self.current_stream
            .as_ref()
            .map(|s| s.stream_id)
            .unwrap_or(1)
    }

    fn send_control(&mut self, ty: u8, data: &[u8]) -> Result<()> {
        let mut msg = ChunkMessage::default();
        msg.csid = 2;
        msg.fmt = 0;
        msg.msg_length = data.len() as u32;
        msg.msg_type_id = ty;
        msg.msg_stream_id = 0;
        chunk_write(
            &mut self.send_buffer,
            &msg,
            data,
            data.len(),
            self.active_chunk_size as usize,
        )
    }

    fn send_command(&mut self, msg_stream_id: u32, amf_data: &[u8]) -> Result<()> {
        let mut cmd_msg = ChunkMessage::default();
        cmd_msg.csid = 3;
        cmd_msg.fmt = 0;
        cmd_msg.timestamp = 0;
        cmd_msg.msg_length = amf_data.len() as u32;
        cmd_msg.msg_type_id = 0x14;
        cmd_msg.msg_stream_id = msg_stream_id;
        chunk_write(
            &mut self.send_buffer,
            &cmd_msg,
            amf_data,
            amf_data.len(),
            self.active_chunk_size as usize,
        )
    }

    fn send_acknowledgement(&mut self, seq: u32) -> Result<()> {
        self.send_control(0x03, &seq.to_be_bytes())
    }

    fn send_user_control_ping_request(&mut self, timestamp: u32) -> Result<()> {
        let mut buf = Buffer::with_capacity(6);
        control::write_user_control_ping_request(&mut buf, timestamp)?;
        self.send_control(msg_dispatch::RTMP_MSG_USER_CONTROL, buf.as_slice())
    }

    fn send_user_control_ping_response(&mut self, timestamp: u32) -> Result<()> {
        let mut buf = Buffer::with_capacity(6);
        control::write_user_control_ping_response(&mut buf, timestamp)?;
        self.send_control(msg_dispatch::RTMP_MSG_USER_CONTROL, buf.as_slice())
    }

    fn send_stream_lifecycle_begin(&mut self, stream_id: u32) -> Result<()> {
        let mut buf = Buffer::with_capacity(14);
        control::write_user_control_stream_begin(&mut buf, stream_id)?;
        self.send_control(msg_dispatch::RTMP_MSG_USER_CONTROL, buf.as_slice())?;
        buf.reset();
        control::write_user_control_set_buffer_length(&mut buf, stream_id, self.buffer_length_ms)?;
        self.send_control(msg_dispatch::RTMP_MSG_USER_CONTROL, buf.as_slice())
    }

    fn send_stream_lifecycle_eof(&mut self, stream_id: u32) -> Result<()> {
        let mut buf = Buffer::with_capacity(6);
        control::write_user_control_stream_eof(&mut buf, stream_id)?;
        self.send_control(msg_dispatch::RTMP_MSG_USER_CONTROL, buf.as_slice())
    }

    fn invoke_multitrack_on_frame_cb(
        &mut self,
        cb: fn(&Frame),
        frame_type: FrameType,
        timestamp: u32,
        track_id: u8,
        fourcc: [u8; 4],
        packet_type: u8,
        video_frame_type: u8,
        payload: &[u8],
    ) {
        self.frame_cb_scratch.clear();
        self.frame_cb_scratch.extend_from_slice(payload);
        let mut frame = Frame {
            frame_type,
            timestamp,
            size: self.frame_cb_scratch.len() as u32,
            data: self.frame_cb_scratch.as_ptr(),
            track_id,
            ..Default::default()
        };
        populate_multitrack_frame(&mut frame, fourcc, packet_type, video_frame_type);
        cb(&frame);
    }
    fn invoke_on_frame_cb(
        &mut self,
        cb: fn(&Frame),
        frame_type: FrameType,
        timestamp: u32,
        track_id: u8,
        payload: &[u8],
    ) {
        self.frame_cb_scratch.clear();
        self.frame_cb_scratch.extend_from_slice(payload);
        let mut frame = Frame {
            frame_type,
            timestamp,
            size: self.frame_cb_scratch.len() as u32,
            data: self.frame_cb_scratch.as_ptr(),
            track_id,
            ..Default::default()
        };
        populate_av_frame(&mut frame, &self.frame_cb_scratch);
        cb(&frame);
    }
}

impl Default for Conn {
    fn default() -> Self {
        Self::new()
    }
}

fn positive_f64_to_u32(v: f64) -> Option<u32> {
    if !v.is_finite() || v < 0.0 || v > u32::MAX as f64 {
        return None;
    }
    Some(v as u32)
}

fn sane_framerate(v: f64) -> bool {
    v.is_finite() && v > 0.0 && v <= 1000.0
}

fn read_data_event_name(buf: &mut Buffer, is_string: bool, out: &mut [u8; 64]) -> Option<usize> {
    match if is_string {
        crate::amf::amf0::read_string(buf, out)
    } else {
        crate::amf::amf0::read_long_string(buf, out)
    } {
        Ok(n) => Some(n),
        Err(_) => None,
    }
}

/// Wildcard FourCC (`*`) is valid in E-RTMP capability objects but must not
/// appear on publisher media tags â€” it carries no concrete codec identity and
/// would let codec-specific `on_media_cb` deny lists be bypassed.
fn is_wildcard_media_fourcc(fourcc: &[u8; 4]) -> bool {
    fourcc[0] == b'*'
}

/// Codec label for `on_media_cb`, or `None` when the wire FourCC cannot be
/// authorized (wildcard / unknown-enhanced identity).
fn media_fourcc_auth_label(fourcc: &[u8; 4]) -> Option<String> {
    if is_wildcard_media_fourcc(fourcc) {
        return None;
    }
    Some(fourcc_auth_label(fourcc))
}

/// Stable codec label for `on_media_cb` authorization. Valid UTF-8 FourCCs are
/// passed through; non-UTF-8 bytes are hex-encoded so deny-list policies can
/// still observe the identity instead of receiving `None`.
fn fourcc_auth_label(fourcc: &[u8; 4]) -> String {
    match std::str::from_utf8(fourcc) {
        Ok(label) if !label.is_empty() => label.to_string(),
        _ => format!(
            "fourcc:{:02x}{:02x}{:02x}{:02x}",
            fourcc[0], fourcc[1], fourcc[2], fourcc[3]
        ),
    }
}

/// Codec label reported for an E-RTMP VideoCommand frame, which carries no
/// codec FourCC. It exists only so a media hook cannot auto-deny the frame;
/// it is not a detected codec (see `update_detected_media_metadata`).
const VIDEO_COMMAND_CODEC_LABEL: &str = "command";

/// Codec label reported for the RTMP "audio silence" message (a zero-length
/// audio payload). The spec defines it as silence without an AudioTagHeader,
/// so it has no codec; the label exists only so a media hook cannot auto-deny
/// a conforming silence message.
const AUDIO_SILENCE_CODEC_LABEL: &str = "silence";

fn detect_video_codec(payload: &[u8]) -> Option<String> {
    if let Some(cc) = first_track_fourcc(FrameType::Video, payload) {
        return media_fourcc_auth_label(&cc);
    }
    let mut hdr = VideoHeader::default();
    if crate::ertmp::exvideo::exvideo_parse(payload, &mut hdr).is_err() {
        return None;
    }
    if hdr.is_ex_header != 0 {
        // A VideoCommand frame (frame type 5, non-Metadata packet type) carries
        // no codec FourCC -- its low nibble is not a packet type. Report a
        // stable non-`None` label so a media hook cannot auto-deny it.
        // ModEx wrappers are excluded: an unpeeled chain's frame type describes
        // the inner packet, so classifying it as a command would let a wrapper
        // around a disallowed codec pass a codec deny list.
        if hdr.frame_type == crate::ertmp::exvideo::VIDEO_FRAME_TYPE_COMMAND
            && hdr.packet_type != ERTMP_PACKET_TYPE_METADATA
            && hdr.packet_type != ERTMP_PACKET_TYPE_MODEX
        {
            return Some(VIDEO_COMMAND_CODEC_LABEL.to_string());
        }
        // Unpeeled ModEx wrappers expose extension metadata at bytes 1..5,
        // not the inner codec FourCC â€” treat as unknown so deny lists apply.
        if hdr.packet_type == ERTMP_PACKET_TYPE_MODEX {
            return None;
        }
        let mut fourcc = [0u8; 4];
        fourcc.copy_from_slice(&hdr.fourcc[..4]);
        return media_fourcc_auth_label(&fourcc);
    } else {
        // Legacy FLV frame type 5 is a VideoCommand: its low nibble is a
        // UI8 command, not a codec id, so report the same stable command
        // label as the enhanced framing instead of `legacy:<nibble>`.
        if hdr.frame_type == crate::ertmp::exvideo::VIDEO_FRAME_TYPE_COMMAND {
            return Some(VIDEO_COMMAND_CODEC_LABEL.to_string());
        }
        match payload[0] & 0x0F {
            7 => Some("avc1".to_string()),
            12 => Some("hvc1".to_string()),
            13 => Some("av01".to_string()),
            nibble => Some(format!("legacy:{nibble:x}")),
        }
    }
}

fn detect_audio_codec(payload: &[u8]) -> Option<String> {
    // E-RTMP / RTMP "audio silence": a zero-length audio message has no
    // AudioTagHeader and therefore no codec. Report a stable non-None label so
    // a media hook cannot auto-deny a conforming silence message.
    if payload.is_empty() {
        return Some(AUDIO_SILENCE_CODEC_LABEL.to_string());
    }
    if let Some(cc) = first_track_fourcc(FrameType::Audio, payload) {
        return media_fourcc_auth_label(&cc);
    }
    let mut hdr = AudioHeader::default();
    if crate::ertmp::exaudio::exaudio_parse(payload, &mut hdr).is_err() {
        return None;
    }
    if hdr.is_ex_header != 0 {
        if hdr.packet_type == ERTMP_PACKET_TYPE_MODEX {
            return None;
        }
        let mut fourcc = [0u8; 4];
        fourcc.copy_from_slice(&hdr.fourcc[..4]);
        return media_fourcc_auth_label(&fourcc);
    } else {
        match hdr.audio_codec {
            AudioCodec::Aac => Some("mp4a".to_string()),
            AudioCodec::Mp3 => Some("mp3".to_string()),
            AudioCodec::Opus => Some("Opus".to_string()),
            other => Some(format!("legacy:{other:?}")),
        }
    }
}

pub(crate) use crate::chunk::media_out::encode_media_body;

/// NUL-terminated byte buffer to a lossy `String`.
fn cstr_lossy(buf: &[u8]) -> String {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

/// Drop the query string of a URL before logging it: RTMP tcUrls can carry
/// tokens or stream keys there.
fn redact_url_query(url: &str) -> String {
    match url.split_once('?') {
        Some((base, _)) => format!("{base}?<redacted>"),
        None => url.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::amf::amf0;
    use crate::session::stream::Stream;

    /// Test callback that allows every request.
    unsafe extern "C" fn c_allow(
        _conn_id: u64,
        _app: *const std::ffi::c_char,
        _stream: *const std::ffi::c_char,
        _userdata: *mut std::ffi::c_void,
    ) -> std::ffi::c_int {
        0
    }

    /// Test callback that denies every request.
    unsafe extern "C" fn c_deny(
        _conn_id: u64,
        _app: *const std::ffi::c_char,
        _stream: *const std::ffi::c_char,
        _userdata: *mut std::ffi::c_void,
    ) -> std::ffi::c_int {
        1
    }

    #[test]
    fn c_auth_callback_maps_zero_to_allow_and_nonzero_to_deny() {
        assert!(c_auth_allows(c_allow, 7, "live", "cam", 0));
        assert!(!c_auth_allows(c_deny, 7, "live", "cam", 0));
        // A NUL in either name cannot be represented in C; fail closed.
        assert!(!c_auth_allows(c_allow, 7, "li\0ve", "cam", 0));
        assert!(!c_auth_allows(c_allow, 7, "live", "ca\0m", 0));
    }

    /// Decode every complete message in `wire` with the library's own
    /// chunk reader, as (type id, stream id, timestamp, payload).
    fn decode_wire(wire: &mut Buffer) -> Vec<(u8, u32, u32, Vec<u8>)> {
        let mut reg = ChunkRegistry::new();
        let mut out = Vec::new();
        while wire.available() > 0 {
            let mut msg = ChunkMessage::default();
            let (status, payload) = chunk_read_owned(wire, &mut reg, &mut msg).unwrap();
            if status == 1 && msg.is_complete {
                out.push((msg.msg_type_id, msg.msg_stream_id, msg.timestamp, payload));
            } else if status == 0 && wire.available() == 0 {
                break;
            }
        }
        out
    }

    fn media_sequence() -> Vec<(FrameType, u32, Vec<u8>)> {
        let big: Vec<u8> = (0..1000u32).map(|i| i as u8).collect();
        vec![
            (FrameType::Video, 0, big.clone()),
            (FrameType::Audio, 0, vec![0xAF, 1, 2, 3]),
            (FrameType::Video, 33, big.clone()), // fmt=2: same length/type
            (FrameType::Audio, 23, vec![0xAF, 1, 4, 5]),
            (FrameType::Audio, 46, vec![0xAF, 1, 4, 5, 6]), // fmt=1: new length
            // Two empty messages in a row: the second must not be fmt=2,
            // since a zero prior length reads as "no prior header".
            (FrameType::Audio, 47, Vec::new()),
            (FrameType::Audio, 48, Vec::new()),
            (FrameType::Audio, 49, vec![0xAF, 1, 7]),
            (FrameType::Video, 66, big[..300].to_vec()),
            (FrameType::Script, 70, vec![2, 0, 1, b'x']),
            (FrameType::Video, 50, big[..10].to_vec()), // backwards -> fmt=0
            (FrameType::Video, 0x00FF_FFF0, big.clone()),
            (FrameType::Video, 0x0100_0000, big.clone()), // extended -> fmt=0
            (FrameType::Video, 0x0100_0021, big[..5].to_vec()),
            (FrameType::Video, 20, big[..200].to_vec()),
        ]
    }

    #[test]
    fn compact_media_headers_round_trip_through_chunk_reader() {
        for compact in [true, false] {
            let mut conn = Conn::new();
            conn.compact_media_headers = compact;
            let frames = media_sequence();
            for (ft, ts, payload) in &frames {
                conn.send_frame(*ft, *ts, payload).unwrap();
            }
            let wire_len = conn.send_buffer.available();
            let decoded = decode_wire(&mut conn.send_buffer);
            assert_eq!(decoded.len(), frames.len(), "compact={compact}");
            for ((ft, ts, payload), (type_id, stream_id, dts, dpayload)) in
                frames.iter().zip(&decoded)
            {
                let expected_type = match ft {
                    FrameType::Audio => 0x08,
                    FrameType::Video => 0x09,
                    _ => 0x12,
                };
                assert_eq!(*type_id, expected_type);
                assert_eq!(*stream_id, 1);
                assert_eq!(dts, ts, "compact={compact}");
                assert_eq!(dpayload, payload);
            }
            if compact {
                let mut full = Conn::new();
                full.compact_media_headers = false;
                for (ft, ts, payload) in &frames {
                    full.send_frame(*ft, *ts, payload).unwrap();
                }
                assert!(wire_len < full.send_buffer.available());
            }
        }
    }

    #[test]
    fn stream_id_change_falls_back_to_full_header() {
        let mut conn = Conn::new();
        conn.send_frame(FrameType::Video, 10, &[0x17, 1]).unwrap();
        conn.current_stream = Some(Box::new(Stream {
            stream_id: 7,
            name: "s".into(),
            is_publishing: false,
            is_playing: true,
            paused: false,
            receive_audio: true,
            receive_video: true,
        }));
        conn.send_frame(FrameType::Video, 20, &[0x27, 1]).unwrap();
        let decoded = decode_wire(&mut conn.send_buffer);
        assert_eq!(decoded[0].1, 1);
        assert_eq!(decoded[1].1, 7);
        assert_eq!(decoded[1].2, 20);
    }

    #[test]
    fn shared_relay_body_matches_send_frame_wire_output() {
        // The relay fan-out chunks a frame's body once via
        // `encode_media_body` and hands it to every player on the same chunk
        // size, each writing its own first header; that must be
        // byte-identical to each player sending the frame itself.
        let mut direct = Conn::new();
        let mut shared = Conn::new();
        for (ft, ts, payload) in media_sequence() {
            direct.send_frame(ft, ts, &payload).unwrap();
            let mut body = Buffer::new();
            encode_media_body(&mut body, ft, ts, &payload, shared.media_chunk_size()).unwrap();
            shared
                .send_encoded_media_body(ft, ts, payload.len(), body.peek())
                .unwrap();
        }
        assert_eq!(direct.send_buffer.peek(), shared.send_buffer.peek());
        assert_eq!(direct.media_bytes_sent, shared.media_bytes_sent);
    }

    #[test]
    fn relay_budget_counts_actual_retained_bytes() {
        let mut conn = Conn::new();
        conn.max_pending_relay_bytes = 6;

        assert!(
            conn.queue_relay_frame(FrameType::Video, 0, b"data", b"data")
                .is_ok()
        );
        assert_eq!(conn.pending_relay_bytes(), 4);
        assert!(conn.pending_relay[0].cache_payload.is_none());
        assert_eq!(conn.pending_relay[0].cache_payload(), b"data");

        assert!(
            conn.queue_relay_frame(FrameType::Video, 0, b"x", b"y")
                .is_ok()
        );
        assert_eq!(conn.pending_relay_bytes(), 6);
        assert!(
            conn.queue_relay_frame(FrameType::Video, 0, b"z", b"z")
                .is_err()
        );
    }
    #[test]
    fn relay_route_key_prefers_relay_key_over_rtmp_name() {
        let mut conn = Conn::new();
        conn.relay_key = "stream-db-id".to_string();
        conn.current_stream = Some(Box::new(Stream::new(1)));
        if let Some(ref mut stream) = conn.current_stream {
            stream.name = "pub_or_play_key".to_string();
        }
        assert_eq!(conn.relay_route_key(), "stream-db-id");
    }

    #[test]
    fn relay_route_key_falls_back_to_rtmp_stream_name() {
        let mut conn = Conn::new();
        conn.current_stream = Some(Box::new(Stream::new(1)));
        if let Some(ref mut stream) = conn.current_stream {
            stream.name = "legacy_name".to_string();
        }
        assert_eq!(conn.relay_route_key(), "legacy_name");
    }

    #[test]
    fn connect_with_caps_sets_negotiated_state_and_caps() {
        let mut conn = Conn::new();
        conn.state = ConnState::Connected;

        let mut buf = Buffer::new();
        amf0::write_string(&mut buf, "connect").unwrap();
        amf0::write_number(&mut buf, 1.0).unwrap();
        amf0::write_object_begin(&mut buf).unwrap();
        amf0::write_object_key(&mut buf, "app").unwrap();
        amf0::write_string(&mut buf, "live").unwrap();
        amf0::write_object_key(&mut buf, "fourCcList").unwrap();
        buf.write(&[0x0A, 0x00, 0x00, 0x00, 0x02]).unwrap();
        amf0::write_string(&mut buf, "av01").unwrap();
        amf0::write_string(&mut buf, "hvc1").unwrap();
        amf0::write_object_end(&mut buf).unwrap();

        conn.handle_command(buf.as_slice()).unwrap();
        assert_eq!(conn.state, ConnState::AppConnected);
        assert!(conn.negotiated_caps.has_four_cc_list);
        assert_eq!(conn.negotiated_caps.four_cc_list.count, 2);
    }

    #[test]
    fn connect_with_caps_ex_enables_multitrack() {
        let mut conn = Conn::new();
        conn.state = ConnState::Connected;

        let mut buf = Buffer::new();
        amf0::write_string(&mut buf, "connect").unwrap();
        amf0::write_number(&mut buf, 1.0).unwrap();
        amf0::write_object_begin(&mut buf).unwrap();
        amf0::write_object_key(&mut buf, "app").unwrap();
        amf0::write_string(&mut buf, "live").unwrap();
        amf0::write_object_key(&mut buf, "capsEx").unwrap();
        amf0::write_number(&mut buf, CAPS_EX_MASK_MULTITRACK as f64).unwrap();
        amf0::write_object_end(&mut buf).unwrap();

        conn.handle_command(buf.as_slice()).unwrap();
        assert_eq!(conn.state, ConnState::AppConnected);
        assert!(conn.negotiated_caps.has_caps_ex);
        assert!(conn.negotiated_caps.multitrack_enabled);
    }

    #[test]
    fn connect_parse_failure_sends_error_response() {
        let mut conn = Conn::new();
        let mut buf = Buffer::with_capacity(512);
        let long_app = "a".repeat(256);
        command::build_connect(
            &mut buf,
            &long_app,
            "rtmp://host/app",
            "",
            "",
            "FMLE/3.0",
            0,
            0,
            None,
        )
        .unwrap();
        assert_eq!(conn.handle_command(buf.as_slice()), Ok(()));
        assert!(conn.app.is_empty());
        assert_ne!(conn.state, ConnState::AppConnected);
        assert!(
            conn.send_buffer
                .peek()
                .windows(b"_error".len())
                .any(|window| window == b"_error")
        );
    }

    #[test]
    fn connect_after_app_connected_does_not_repoint_app_namespace() {
        let mut conn = Conn::new();

        let mut buf = Buffer::with_capacity(256);
        command::build_connect(
            &mut buf,
            "public",
            "rtmp://host/public",
            "",
            "",
            "FMLE/3.0",
            0,
            0,
            None,
        )
        .unwrap();
        conn.handle_command(buf.as_slice()).unwrap();
        assert_eq!(conn.app, "public");
        assert_eq!(conn.state, ConnState::AppConnected);

        // A second `connect` after the app namespace is already authorized
        // must be ignored -- it must not silently repoint `self.app` (and
        // therefore relay/cache routing) to a namespace that was never
        // passed through on_publish_cb/on_play_cb.
        let mut buf2 = Buffer::with_capacity(256);
        command::build_connect(
            &mut buf2,
            "private",
            "rtmp://host/private",
            "",
            "",
            "FMLE/3.0",
            0,
            0,
            None,
        )
        .unwrap();
        conn.handle_command(buf2.as_slice()).unwrap();
        assert_eq!(conn.app, "public");
        assert_eq!(conn.state, ConnState::AppConnected);
    }

    fn build_publish_with_raw_stream_name(stream_bytes: &[u8]) -> Buffer {
        let mut buf = Buffer::with_capacity(128);
        amf0::write_string(&mut buf, "publish").unwrap();
        amf0::write_number(&mut buf, 1.0).unwrap();
        amf0::write_null(&mut buf).unwrap();
        let len = stream_bytes.len();
        assert!(len <= u16::MAX as usize);
        buf.write(&[amf0::Amf0Type::String as u8, (len >> 8) as u8, len as u8])
            .unwrap();
        buf.write(stream_bytes).unwrap();
        amf0::write_string(&mut buf, "live").unwrap();
        buf
    }

    fn build_connect_with_raw_app(app_bytes: &[u8]) -> Buffer {
        let mut buf = Buffer::with_capacity(256);
        amf0::write_string(&mut buf, "connect").unwrap();
        amf0::write_number(&mut buf, 1.0).unwrap();
        amf0::write_object_begin(&mut buf).unwrap();
        amf0::write_object_key(&mut buf, "app").unwrap();
        let len = app_bytes.len();
        assert!(len <= u16::MAX as usize);
        buf.write(&[amf0::Amf0Type::String as u8, (len >> 8) as u8, len as u8])
            .unwrap();
        buf.write(app_bytes).unwrap();
        amf0::write_object_key(&mut buf, "tcUrl").unwrap();
        amf0::write_string(&mut buf, "rtmp://host/live").unwrap();
        amf0::write_object_end(&mut buf).unwrap();
        buf
    }

    #[test]
    fn connect_rejects_invalid_utf8_app_name() {
        let mut conn = Conn::new();
        let buf = build_connect_with_raw_app(&[0xFF, 0xFE]);
        conn.handle_command(buf.as_slice()).unwrap();
        assert_eq!(conn.app, "");
        assert_eq!(conn.state, ConnState::TcpAccepted);
    }

    #[test]
    fn publish_rejects_invalid_utf8_stream_name() {
        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream::new(1)));
        let buf = build_publish_with_raw_stream_name(&[0x80, 0x81]);
        conn.handle_command(buf.as_slice()).unwrap();
        assert!(!conn.current_stream.as_ref().unwrap().is_publishing);
    }

    #[test]
    fn publish_rejects_play_only_connections_when_publish_cb_missing() {
        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.on_play_cb = Some(|_, _, _| true);

        let mut play = Buffer::with_capacity(128);
        command::build_play(&mut play, "viewer").unwrap();
        conn.handle_command(play.as_slice()).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_playing);

        let mut publish = Buffer::with_capacity(128);
        command::build_publish(&mut publish, "inject", "live").unwrap();
        conn.handle_command(publish.as_slice()).unwrap();
        assert!(
            !conn.current_stream.as_ref().unwrap().is_publishing,
            "play-authorized peers must not publish when on_publish_cb is unset"
        );
    }

    #[test]
    fn play_rejects_publish_only_connections_when_play_cb_missing() {
        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.on_publish_cb = Some(|_, _, _| true);

        let mut play = Buffer::with_capacity(128);
        command::build_play(&mut play, "viewer").unwrap();
        conn.handle_command(play.as_slice()).unwrap();
        assert!(
            !conn.current_stream.as_ref().unwrap().is_playing,
            "publish-authorized peers must not play when on_play_cb is unset"
        );
        assert!(
            !conn.relay_enabled,
            "relay must stay disabled when play is rejected on a publish-only server"
        );
    }

    #[test]
    fn publish_rejects_media_only_connections_when_publish_cb_missing() {
        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.on_media_cb = Some(|_, _, _| true);

        let mut publish = Buffer::with_capacity(128);
        command::build_publish(&mut publish, "inject", "live").unwrap();
        conn.handle_command(publish.as_slice()).unwrap();
        assert!(
            !conn.current_stream.as_ref().unwrap().is_publishing,
            "media-filtered servers must not accept publish without on_publish_cb"
        );
        assert!(
            !conn.relay_enabled,
            "relay must stay disabled when publish is rejected on a media-only server"
        );
    }

    #[test]
    fn play_rejects_media_only_connections_when_play_cb_missing() {
        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.on_media_cb = Some(|_, _, _| true);

        let mut play = Buffer::with_capacity(128);
        command::build_play(&mut play, "viewer").unwrap();
        conn.handle_command(play.as_slice()).unwrap();
        assert!(
            !conn.current_stream.as_ref().unwrap().is_playing,
            "media-filtered servers must not accept play without on_play_cb"
        );
        assert!(
            !conn.relay_enabled,
            "relay must stay disabled when play is rejected on a media-only server"
        );
    }

    #[test]
    fn publish_rejects_frame_only_connections_when_publish_cb_missing() {
        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.on_frame_cb = Some(|_| {});

        let mut publish = Buffer::with_capacity(128);
        command::build_publish(&mut publish, "inject", "live").unwrap();
        conn.handle_command(publish.as_slice()).unwrap();
        assert!(
            !conn.current_stream.as_ref().unwrap().is_publishing,
            "frame-observing servers must not accept publish without on_publish_cb"
        );
        assert!(
            !conn.relay_enabled,
            "relay must stay disabled when publish is rejected on a frame-only server"
        );
    }

    #[test]
    fn play_rejects_frame_only_connections_when_play_cb_missing() {
        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.on_frame_cb = Some(|_| {});

        let mut play = Buffer::with_capacity(128);
        command::build_play(&mut play, "viewer").unwrap();
        conn.handle_command(play.as_slice()).unwrap();
        assert!(
            !conn.current_stream.as_ref().unwrap().is_playing,
            "frame-observing servers must not accept play without on_play_cb"
        );
        assert!(
            !conn.relay_enabled,
            "relay must stay disabled when play is rejected on a frame-only server"
        );
    }

    #[test]
    fn publish_rejects_shared_object_auth_only_connections_when_publish_cb_missing() {
        use crate::message::shared_object::{SharedObjectEvent, SharedObjectEventType};

        fn allow_so(_conn_id: u64, _so: &SharedObjectMessage) -> bool {
            true
        }

        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.on_shared_object_auth_cb = Some(allow_so);

        let mut publish = Buffer::with_capacity(128);
        command::build_publish(&mut publish, "inject", "live").unwrap();
        conn.handle_command(publish.as_slice()).unwrap();
        assert!(
            !conn.current_stream.as_ref().unwrap().is_publishing,
            "shared-object-auth servers must not accept publish without on_publish_cb"
        );
        assert!(
            !conn.relay_enabled,
            "relay must stay disabled when publish is rejected on a shared-object-auth server"
        );

        // Sanity: shared-object auth still applies to AMF3 shared objects.
        conn.on_shared_object_cb = Some(|_, _| {});
        let so = SharedObjectMessage {
            name: "chat".to_string(),
            version: 1,
            flags: 0,
            events: vec![SharedObjectEvent {
                event_type: SharedObjectEventType::Use,
                data: Vec::new(),
            }],
        };
        let mut amf_buf = Buffer::with_capacity(64);
        shared_object::write(&so, &mut amf_buf).unwrap();
        let mut payload = vec![0x00];
        payload.extend_from_slice(amf_buf.as_slice());
        let msg = ChunkMessage {
            csid: 3,
            fmt: 0,
            timestamp: 0,
            msg_length: payload.len() as u32,
            msg_type_id: msg_dispatch::RTMP_MSG_AMF3_SHARED_OBJECT,
            msg_stream_id: 0,
            is_complete: true,
        };
        conn.handle_message_for_test(&msg, &payload).unwrap();
    }

    #[test]
    fn play_rejects_shared_object_auth_only_connections_when_play_cb_missing() {
        fn allow_so(_conn_id: u64, _so: &SharedObjectMessage) -> bool {
            true
        }

        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.on_shared_object_auth_cb = Some(allow_so);

        let mut play = Buffer::with_capacity(128);
        command::build_play(&mut play, "viewer").unwrap();
        conn.handle_command(play.as_slice()).unwrap();
        assert!(
            !conn.current_stream.as_ref().unwrap().is_playing,
            "shared-object-auth servers must not accept play without on_play_cb"
        );
        assert!(
            !conn.relay_enabled,
            "relay must stay disabled when play is rejected on a shared-object-auth server"
        );
    }

    #[test]
    fn publish_rejects_shared_object_cb_only_connections_when_publish_cb_missing() {
        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.on_shared_object_cb = Some(|_, _| {});

        let mut publish = Buffer::with_capacity(128);
        command::build_publish(&mut publish, "inject", "live").unwrap();
        conn.handle_command(publish.as_slice()).unwrap();
        assert!(
            !conn.current_stream.as_ref().unwrap().is_publishing,
            "shared-object observer servers must not accept publish without on_publish_cb"
        );
        assert!(
            !conn.relay_enabled,
            "relay must stay disabled when publish is rejected on a shared-object-only server"
        );
    }

    #[test]
    fn play_rejects_shared_object_cb_only_connections_when_play_cb_missing() {
        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.on_shared_object_cb = Some(|_, _| {});

        let mut play = Buffer::with_capacity(128);
        command::build_play(&mut play, "viewer").unwrap();
        conn.handle_command(play.as_slice()).unwrap();
        assert!(
            !conn.current_stream.as_ref().unwrap().is_playing,
            "shared-object observer servers must not accept play without on_play_cb"
        );
        assert!(
            !conn.relay_enabled,
            "relay must stay disabled when play is rejected on a shared-object-only server"
        );
    }

    #[test]
    fn publish_rejects_release_stream_only_connections_when_publish_cb_missing() {
        fn allow_release(_conn_id: u64, _app: &str, _stream: &str) -> bool {
            true
        }

        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.on_release_stream_cb = Some(allow_release);

        let mut publish = Buffer::with_capacity(128);
        command::build_publish(&mut publish, "inject", "live").unwrap();
        conn.handle_command(publish.as_slice()).unwrap();
        assert!(
            !conn.current_stream.as_ref().unwrap().is_publishing,
            "release-stream servers must not accept publish without on_publish_cb"
        );
        assert!(
            !conn.relay_enabled,
            "relay must stay disabled when publish is rejected on a release-stream server"
        );
    }

    #[test]
    fn play_rejects_release_stream_only_connections_when_play_cb_missing() {
        fn allow_release(_conn_id: u64, _app: &str, _stream: &str) -> bool {
            true
        }

        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.on_release_stream_cb = Some(allow_release);

        let mut play = Buffer::with_capacity(128);
        command::build_play(&mut play, "viewer").unwrap();
        conn.handle_command(play.as_slice()).unwrap();
        assert!(
            !conn.current_stream.as_ref().unwrap().is_playing,
            "release-stream servers must not accept play without on_play_cb"
        );
        assert!(
            !conn.relay_enabled,
            "relay must stay disabled when play is rejected on a release-stream server"
        );
    }

    #[test]
    fn defer_media_relay_keeps_relay_disabled_without_publish_cb() {
        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.defer_media_relay = true;

        let mut publish = Buffer::with_capacity(128);
        command::build_publish(&mut publish, "stream", "live").unwrap();
        conn.handle_command(publish.as_slice()).unwrap();

        assert!(conn.current_stream.as_ref().unwrap().is_publishing);
        assert!(
            !conn.relay_enabled,
            "defer_media_relay must hold relay off until the integrator enables it"
        );
    }

    #[test]
    fn create_stream_clears_relay_enabled_under_defer_media_relay() {
        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.state = ConnState::AppConnected;
        conn.defer_media_relay = true;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        if let Some(stream) = conn.current_stream.as_mut() {
            stream.is_publishing = true;
        }
        conn.relay_enabled = true;

        let mut create = Buffer::with_capacity(128);
        command::build_create_stream(&mut create, 2.0).unwrap();
        conn.handle_command(create.as_slice()).unwrap();

        assert!(
            !conn.relay_enabled,
            "createStream must clear relay_enabled so defer_media_relay requires re-authorization"
        );

        let mut publish = Buffer::with_capacity(128);
        command::build_publish(&mut publish, "stream2", "live").unwrap();
        conn.handle_command(publish.as_slice()).unwrap();

        assert!(
            !conn.relay_enabled,
            "publish under defer_media_relay must not re-enable relay without integrator approval"
        );
    }

    #[test]
    fn invalid_utf8_stream_names_do_not_collide_on_empty_relay_namespace() {
        let mut first = Conn::new();
        first.app = "live".to_string();
        first.current_stream = Some(Box::new(Stream::new(1)));
        let buf = build_publish_with_raw_stream_name(&[0x80]);
        first.handle_command(buf.as_slice()).unwrap();
        assert!(!first.current_stream.as_ref().unwrap().is_publishing);

        let mut second = Conn::new();
        second.app = "live".to_string();
        second.current_stream = Some(Box::new(Stream::new(1)));
        let buf = build_publish_with_raw_stream_name(&[0x81]);
        second.handle_command(buf.as_slice()).unwrap();
        assert!(!second.current_stream.as_ref().unwrap().is_publishing);
    }

    #[test]
    fn apply_chunk_size_updates_outbound_and_inbound() {
        let mut conn = Conn::new();
        conn.apply_chunk_size(4096);
        assert_eq!(conn.chunk_size, 4096);
        assert_eq!(conn.active_chunk_size, 4096);
        assert_eq!(conn.chunk_reg.default_chunk_size, 4096);
    }

    #[test]
    fn new_connection_starts_at_rtmp_default_chunk_size() {
        let conn = Conn::new();
        assert_eq!(conn.chunk_size, DEFAULT_CHUNK_SIZE);
        assert_eq!(conn.active_chunk_size, DEFAULT_CHUNK_SIZE);
        assert_eq!(conn.chunk_reg.default_chunk_size, DEFAULT_CHUNK_SIZE);
    }

    #[test]
    fn enhanced_av1_media_frames_accepted_while_publishing() {
        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        if let Some(s) = conn.current_stream.as_mut() {
            s.is_publishing = true;
        }

        let av1_seq = vec![0x90, b'a', b'v', b'0', b'1', 0x01, 0x02, 0x03];
        assert!(
            conn.handle_media_frame(1, FrameType::Video, 0, &av1_seq, None)
                .is_ok()
        );

        let aac_seq = vec![0xAF, 0x00, 0x12, 0x10];
        assert!(
            conn.handle_media_frame(1, FrameType::Audio, 0, &aac_seq, None)
                .is_ok()
        );

        let av1_frame = vec![0x91, b'a', b'v', b'0', b'1', 0xDE, 0xAD, 0xBE, 0xEF];
        assert!(
            conn.handle_media_frame(1, FrameType::Video, 40, &av1_frame, None)
                .is_ok()
        );
    }

    #[test]
    fn publish_rename_with_relay_key_does_not_evict_stale_rtmp_name() {
        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.relay_key = "route-1".to_string();
        conn.current_stream = Some(Box::new(Stream::new(1)));

        let mut buf = Buffer::with_capacity(128);
        command::build_publish(&mut buf, "A", "live").unwrap();
        conn.handle_command(buf.as_slice()).unwrap();
        assert!(conn.pending_cache_evictions.is_empty());
        assert_eq!(conn.current_stream.as_ref().unwrap().name, "A");

        let mut buf = Buffer::with_capacity(128);
        command::build_publish(&mut buf, "B", "live").unwrap();
        conn.handle_command(buf.as_slice()).unwrap();

        // relay_route_key() is pinned to relay_key, so republishing under a new
        // RTMP stream name must NOT queue an eviction for the stale RTMP name
        // ("A") -- the real cache key ("route-1") never changed.
        assert!(conn.pending_cache_evictions.is_empty());
        assert_eq!(conn.current_stream.as_ref().unwrap().name, "B");
    }

    #[test]
    fn publish_rename_without_relay_key_evicts_old_route_key() {
        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream::new(1)));

        let mut buf = Buffer::with_capacity(128);
        command::build_publish(&mut buf, "A", "live").unwrap();
        conn.handle_command(buf.as_slice()).unwrap();
        assert!(conn.pending_cache_evictions.is_empty());

        let mut buf = Buffer::with_capacity(128);
        command::build_publish(&mut buf, "B", "live").unwrap();
        conn.handle_command(buf.as_slice()).unwrap();

        assert_eq!(
            conn.pending_cache_evictions,
            vec![("live".to_string(), "A".to_string())]
        );
    }

    #[test]
    fn play_then_publish_does_not_evict_foreign_cache_key() {
        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream::new(1)));

        let mut buf = Buffer::with_capacity(128);
        command::build_play(&mut buf, "victim").unwrap();
        conn.handle_command(buf.as_slice()).unwrap();
        assert_eq!(conn.current_stream.as_ref().unwrap().name, "victim");
        assert!(!conn.current_stream.as_ref().unwrap().is_publishing);

        let mut buf = Buffer::with_capacity(128);
        command::build_publish(&mut buf, "other", "live").unwrap();
        conn.handle_command(buf.as_slice()).unwrap();

        // This connection only ever played "victim" -- it never published it
        // -- so publishing "other" afterwards must not queue an eviction for
        // a cache key this connection never created.
        assert!(conn.pending_cache_evictions.is_empty());
        assert_eq!(conn.current_stream.as_ref().unwrap().name, "other");
        assert!(!conn.current_stream.as_ref().unwrap().is_playing);
    }

    #[test]
    fn evict_active_publish_route_evicts_both_claimed_and_pinned_relay_key() {
        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream::new(1)));

        // Publish claims the route under the RTMP name (no relay_key set
        // yet), so frames get cached under "A".
        let mut buf = Buffer::with_capacity(128);
        command::build_publish(&mut buf, "A", "live").unwrap();
        conn.handle_command(buf.as_slice()).unwrap();
        assert!(conn.pending_cache_evictions.is_empty());

        // Integrator pins relay_key mid-publish, after the route was
        // already claimed under "A". New frames from this point on are
        // cached under "route-pinned" (relay_route_key() is live at
        // frame-queue time), diverging from the claimed route key.
        conn.relay_key = "route-pinned".to_string();

        // `play` supersedes the active publish, evicting whatever was
        // being served. Both the originally claimed key ("A") and the
        // now-current relay route key ("route-pinned") must be evicted,
        // since cached frames may exist under either.
        let mut buf = Buffer::with_capacity(128);
        command::build_play(&mut buf, "victim").unwrap();
        conn.handle_command(buf.as_slice()).unwrap();

        assert_eq!(
            conn.pending_cache_evictions,
            vec![
                ("live".to_string(), "A".to_string()),
                ("live".to_string(), "route-pinned".to_string()),
            ]
        );
    }

    #[test]
    fn publish_then_play_then_publish_does_not_evict_played_stream_key() {
        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream::new(1)));

        let mut buf = Buffer::with_capacity(128);
        command::build_publish(&mut buf, "A", "live").unwrap();
        conn.handle_command(buf.as_slice()).unwrap();
        assert!(conn.pending_cache_evictions.is_empty());

        // `play` supersedes the active publish of "A" on this stream, so it
        // must evict "A" itself right away (there's no future publish
        // rename to hang that eviction off of, and is_publishing is cleared
        // so this stream can no longer be mistaken for an active publisher
        // of "A").
        let mut buf = Buffer::with_capacity(128);
        command::build_play(&mut buf, "victim").unwrap();
        conn.handle_command(buf.as_slice()).unwrap();
        assert_eq!(conn.current_stream.as_ref().unwrap().name, "victim");
        assert!(!conn.current_stream.as_ref().unwrap().is_publishing);
        assert_eq!(
            conn.pending_cache_evictions,
            vec![("live".to_string(), "A".to_string())]
        );
        conn.pending_cache_evictions.clear();

        let mut buf = Buffer::with_capacity(128);
        command::build_publish(&mut buf, "other", "live").unwrap();
        conn.handle_command(buf.as_slice()).unwrap();

        // This connection was never actively publishing "victim" -- it was
        // only playing it -- so publishing "other" must not queue a second
        // eviction for a cache key it never owned.
        assert!(conn.pending_cache_evictions.is_empty());
        assert_eq!(conn.current_stream.as_ref().unwrap().name, "other");
    }

    #[test]
    fn create_stream_evicts_active_publish_route() {
        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.state = ConnState::AppConnected;
        conn.current_stream = Some(Box::new(Stream::new(1)));

        let mut buf = Buffer::with_capacity(128);
        command::build_publish(&mut buf, "A", "live").unwrap();
        conn.handle_command(buf.as_slice()).unwrap();
        assert!(conn.pending_cache_evictions.is_empty());
        assert!(conn.current_stream.as_ref().unwrap().is_publishing);

        // A fresh createStream replaces current_stream outright, abandoning
        // the active publish of "A" with no future rename to hang an
        // eviction off of -- it must be evicted immediately here, not left
        // as a dangling publisher_cache_keys tracking entry until this
        // connection eventually disconnects.
        let mut buf = Buffer::with_capacity(128);
        command::build_create_stream(&mut buf, 4.0).unwrap();
        conn.handle_command(buf.as_slice()).unwrap();

        assert_eq!(
            conn.pending_cache_evictions,
            vec![("live".to_string(), "A".to_string())]
        );
        assert!(!conn.current_stream.as_ref().unwrap().is_publishing);
        assert_eq!(conn.current_stream.as_ref().unwrap().name, "");
    }

    #[test]
    fn handle_control_peer_set_chunk_size_updates_inbound_only() {
        let mut conn = Conn::new();
        conn.chunk_size = 4096;
        conn.handle_control(
            msg_dispatch::RTMP_MSG_SET_CHUNK_SIZE,
            &8192u32.to_be_bytes(),
        )
        .unwrap();
        assert_eq!(conn.chunk_size, 4096);
        assert_eq!(conn.active_chunk_size, DEFAULT_CHUNK_SIZE);
        assert_eq!(conn.chunk_reg.default_chunk_size, 8192);
    }

    #[test]
    fn handle_control_rejects_invalid_chunk_sizes_without_changing_state() {
        let mut conn = Conn::new();
        let before = conn.chunk_reg.default_chunk_size;
        for payload in [
            &[][..],
            &[0, 0, 0][..],
            &0u32.to_be_bytes()[..],
            &127u32.to_be_bytes()[..],
            // Reserved top bit set: must not be masked into a valid size.
            &0x8000_0100u32.to_be_bytes()[..],
            &u32::MAX.to_be_bytes()[..],
        ] {
            assert!(
                conn.handle_control(msg_dispatch::RTMP_MSG_SET_CHUNK_SIZE, payload)
                    .is_err(),
                "{payload:?} accepted"
            );
            assert_eq!(conn.chunk_reg.default_chunk_size, before);
        }
        // A rejected size does not poison later valid updates.
        conn.handle_control(
            msg_dispatch::RTMP_MSG_SET_CHUNK_SIZE,
            &4096u32.to_be_bytes(),
        )
        .unwrap();
        assert_eq!(conn.chunk_reg.default_chunk_size, 4096);
    }

    #[test]
    fn handle_control_tolerates_truncated_and_unknown_control_payloads() {
        let mut conn = Conn::new();
        for ty in [
            msg_dispatch::RTMP_MSG_ABORT_MESSAGE,
            msg_dispatch::RTMP_MSG_ACKNOWLEDGEMENT,
            msg_dispatch::RTMP_MSG_WINDOW_ACK_SIZE,
            msg_dispatch::RTMP_MSG_SET_PEER_BANDWIDTH,
            0x00,
            0x07,
            0xFF,
        ] {
            for len in 0..4 {
                assert!(conn.handle_control(ty, &vec![0xFF; len]).is_ok());
            }
        }
        assert_eq!(
            conn.window_ack_size, 0,
            "truncated payload must not set a window"
        );
    }

    #[test]
    fn handle_control_window_ack_size_bounds() {
        let mut conn = Conn::new();
        let set = |conn: &mut Conn, v: u32| {
            conn.handle_control(msg_dispatch::RTMP_MSG_WINDOW_ACK_SIZE, &v.to_be_bytes())
                .unwrap()
        };
        set(&mut conn, 2_500_000);
        // Amplification-prone tiny windows are ignored, not applied.
        set(&mut conn, 1);
        assert_eq!(conn.window_ack_size, 2_500_000);
        // Extreme values are accepted without overflow in later comparisons.
        set(&mut conn, u32::MAX);
        assert_eq!(conn.window_ack_size, u32::MAX);
        set(&mut conn, 0);
        assert_eq!(conn.window_ack_size, 0);
    }

    #[test]
    fn handle_control_abort_of_unknown_or_repeated_csid_is_harmless() {
        let mut conn = Conn::new();
        for csid in [0u32, 2, 3, 63, 64, 65599, 65600, u32::MAX] {
            for _ in 0..3 {
                conn.handle_control(msg_dispatch::RTMP_MSG_ABORT_MESSAGE, &csid.to_be_bytes())
                    .unwrap();
            }
        }
        assert_eq!(conn.chunk_reg.reassembly_bytes_in_use(), 0);
    }

    #[test]
    fn handle_user_control_ignores_unknown_and_short_events() {
        let mut conn = Conn::new();
        conn.client_fd = 0;
        conn.transport = None;
        conn.handle_user_control(&[]).unwrap();
        conn.handle_user_control(&[0, 3, 0, 0, 0]).unwrap();
        // SetBufferLength without its second parameter leaves state alone.
        conn.handle_user_control(&[0, 3, 0, 0, 0, 1]).unwrap();
        assert_eq!(conn.buffer_length_ms, 3000, "default must be unchanged");
        for event in [5u16, 8, 0x1234, 0xFFFF] {
            let mut p = event.to_be_bytes().to_vec();
            p.extend_from_slice(&[0xFF; 8]);
            conn.handle_user_control(&p).unwrap();
        }
        let mut full = vec![0, 3, 0, 0, 0, 1];
        full.extend_from_slice(&1500u32.to_be_bytes());
        conn.handle_user_control(&full).unwrap();
        assert_eq!(conn.buffer_length_ms, 1500);
    }

    #[test]
    fn control_message_flood_stays_bounded() {
        let mut conn = Conn::new();
        conn.client_fd = 0;
        conn.transport = None;
        let start = std::time::Instant::now();
        for i in 0..50_000u32 {
            conn.handle_control(
                msg_dispatch::RTMP_MSG_ABORT_MESSAGE,
                &(i % 70).to_be_bytes(),
            )
            .unwrap();
            conn.handle_control(msg_dispatch::RTMP_MSG_ACKNOWLEDGEMENT, &i.to_be_bytes())
                .unwrap();
            conn.handle_control(
                msg_dispatch::RTMP_MSG_SET_CHUNK_SIZE,
                &(128 + i % 4096).to_be_bytes(),
            )
            .unwrap();
        }
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
        assert_eq!(conn.chunk_reg.reassembly_bytes_in_use(), 0);
    }

    #[test]
    fn inbound_ping_requests_are_rate_limited() {
        let mut conn = Conn::new();
        conn.client_fd = 0;
        conn.transport = None;
        let mut ping = |token: u32| {
            let mut buf = Buffer::with_capacity(6);
            control::write_user_control_ping_request(&mut buf, token).unwrap();
            conn.handle_user_control(buf.as_slice())
        };
        for token in 0..8 {
            assert!(ping(token).is_ok(), "token {token} should be accepted");
        }
        assert!(
            matches!(ping(99), Err(ErrorCode::Protocol)),
            "9th ping in one second must be rejected"
        );
    }

    #[test]
    fn post_connect_idle_without_publish_or_play_times_out() {
        use std::time::{Duration, Instant};

        let mut conn = Conn::new();
        conn.state = ConnState::AppConnected;
        conn.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(11));
        assert!(
            conn.session_setup_timed_out(),
            "AppConnected peers that never publish/play must be reaped"
        );

        let mut publishing = Conn::new();
        publishing.state = ConnState::Publishing;
        publishing.current_stream = Some(Box::new(Stream {
            is_publishing: true,
            ..Stream::new(1)
        }));
        publishing.media_bytes_received = 1;
        publishing.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(11));
        assert!(
            !publishing.session_setup_timed_out(),
            "publishers that have sent media must not be reaped by the setup timer"
        );

        let mut injected_only = Conn::new();
        injected_only.state = ConnState::Publishing;
        injected_only.app = "live".to_string();
        injected_only.current_stream = Some(Box::new(Stream {
            is_publishing: true,
            name: "cam".to_string(),
            ..Stream::new(1)
        }));
        injected_only
            .inject_relay_frame(FrameType::Video, 0, &[0x17, 0x01, 0xAA])
            .unwrap();
        injected_only.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(11));
        assert_eq!(injected_only.media_bytes_received, 0);
        assert!(injected_only.injected_media_bytes > 0);
        assert!(
            !injected_only.session_setup_timed_out(),
            "trusted inject must count toward publisher liveness"
        );

        let mut script_only = Conn::new();
        script_only.state = ConnState::Publishing;
        script_only.app = "live".to_string();
        script_only.defer_media_relay = true;
        script_only.relay_enabled = false;
        script_only.current_stream = Some(Box::new(Stream {
            is_publishing: true,
            name: "meta".to_string(),
            ..Stream::new(1)
        }));
        let script = b"@setDataFrame";
        script_only
            .inject_relay_frame(FrameType::Script, 0, script)
            .unwrap();
        assert_eq!(
            script_only.injected_media_bytes,
            script.len() as u64,
            "script inject must count toward deferred-relay drain liveness"
        );
        assert_eq!(script_only.pending_relay.len(), 1);

        // Injected bytes from a prior epoch must not exempt a later empty publish.
        injected_only.evict_active_publish_route();
        injected_only.current_stream = Some(Box::new(Stream {
            is_publishing: true,
            ..Stream::new(2)
        }));
        injected_only.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(3));
        assert_eq!(injected_only.injected_media_bytes, 0);
        assert!(
            injected_only.session_setup_timed_out(),
            "new publish epoch without media must still time out"
        );

        // Idle inject (no publish role) must also clear on createStream/unpublish
        // paths that call evict while !was_publishing.
        let mut idle_inject = Conn::new();
        idle_inject.state = ConnState::StreamCreated;
        idle_inject.app = "live".to_string();
        idle_inject.current_stream = Some(Box::new(Stream {
            name: "cam".to_string(),
            ..Stream::new(1)
        }));
        idle_inject
            .inject_relay_frame(FrameType::Video, 0, &[0x17, 0x01, 0xAA])
            .unwrap();
        assert!(idle_inject.injected_media_bytes > 0);
        idle_inject.evict_active_publish_route();
        assert!(
            idle_inject.injected_media_bytes == 0,
            "idle inject must not carry into a later publish epoch"
        );

        // Active players must not claim a publish route via Conn inject.
        let mut playing = Conn::new();
        playing.app = "live".to_string();
        playing.current_stream = Some(Box::new(Stream {
            name: "cam".to_string(),
            is_playing: true,
            ..Stream::new(1)
        }));
        assert!(
            playing
                .inject_relay_frame(FrameType::Video, 0, &[0x17, 0x01, 0xAA])
                .is_err(),
            "playing connections must not squat publish routes via inject"
        );

        let mut squatting = Conn::new();
        squatting.state = ConnState::Publishing;
        squatting.current_stream = Some(Box::new(Stream {
            is_publishing: true,
            ..Stream::new(1)
        }));
        squatting.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(3));
        assert!(
            squatting.session_setup_timed_out(),
            "publishers that never send media must be reaped so they cannot squat routes"
        );

        // A peer that published and then unpublished before the deadline
        // must not be exempted forever just because `ConnState` only moves
        // forward -- the exemption must track the *current* is_publishing
        // flag, not the monotonic state.
        let mut unpublished = Conn::new();
        unpublished.state = ConnState::Publishing;
        unpublished.current_stream = Some(Box::new(Stream::new(1)));
        unpublished.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(11));
        assert!(
            unpublished.session_setup_timed_out(),
            "peers that unpublished before the deadline must be reaped"
        );

        let mut paused_player = Conn::new();
        paused_player.state = ConnState::Playing;
        paused_player.current_stream = Some(Box::new(Stream {
            is_playing: true,
            paused: true,
            ..Stream::new(1)
        }));
        paused_player.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(11));
        assert!(
            paused_player.session_setup_timed_out(),
            "paused players must be reaped after the setup grace window"
        );

        let mut active_player = Conn::new();
        active_player.state = ConnState::Playing;
        active_player.current_stream = Some(Box::new(Stream {
            is_playing: true,
            paused: false,
            ..Stream::new(1)
        }));
        active_player.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(11));
        assert!(
            active_player.session_setup_timed_out(),
            "unpaused players with no outbound relay must be reaped after the setup grace window"
        );

        let mut receiving_player = Conn::new();
        receiving_player.state = ConnState::Playing;
        receiving_player.current_stream = Some(Box::new(Stream {
            is_playing: true,
            paused: false,
            ..Stream::new(1)
        }));
        receiving_player.media_bytes_sent = 1;
        receiving_player
            .set_session_setup_started_for_test(Instant::now() - Duration::from_secs(11));
        assert!(
            !receiving_player.session_setup_timed_out(),
            "unpaused players receiving relay must not be reaped by the setup timer"
        );
    }

    #[test]
    fn pause_unpause_cycling_cannot_reset_setup_timer_without_relay() {
        use std::time::{Duration, Instant};

        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.state = ConnState::Playing;
        conn.current_stream = Some(Box::new(Stream {
            is_playing: true,
            paused: false,
            ..Stream::new(1)
        }));
        conn.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(11));

        let mut pause = Buffer::with_capacity(64);
        command::build_pause(&mut pause, true).unwrap();
        conn.handle_command(pause.as_slice()).unwrap();
        assert!(
            conn.session_setup_timed_out(),
            "pausing a viewer that never received relay must not refresh the setup timer"
        );

        let mut receiving = Conn::new();
        receiving.app = "live".to_string();
        receiving.state = ConnState::Playing;
        receiving.media_bytes_sent = 1;
        receiving.current_stream = Some(Box::new(Stream {
            is_playing: true,
            paused: false,
            ..Stream::new(1)
        }));
        receiving.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(11));

        let mut pause = Buffer::with_capacity(64);
        command::build_pause(&mut pause, true).unwrap();
        receiving.handle_command(pause.as_slice()).unwrap();
        assert!(
            !receiving.session_setup_timed_out(),
            "pausing a viewer that is receiving relay must still refresh the setup timer"
        );

        let mut unpause = Buffer::with_capacity(64);
        command::build_pause(&mut unpause, false).unwrap();
        receiving.handle_command(unpause.as_slice()).unwrap();
        receiving.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(11));

        let mut stale_pause = Buffer::with_capacity(64);
        command::build_pause(&mut stale_pause, true).unwrap();
        receiving.handle_command(stale_pause.as_slice()).unwrap();
        assert!(
            receiving.session_setup_timed_out(),
            "historical relay bytes must not refresh pause grace more than once"
        );

        let mut unpause = Buffer::with_capacity(64);
        command::build_pause(&mut unpause, false).unwrap();
        receiving.handle_command(unpause.as_slice()).unwrap();
        receiving.media_bytes_sent = 2;
        receiving.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(11));

        let mut fresh_pause = Buffer::with_capacity(64);
        command::build_pause(&mut fresh_pause, true).unwrap();
        receiving.handle_command(fresh_pause.as_slice()).unwrap();
        assert!(
            !receiving.session_setup_timed_out(),
            "fresh relay activity must allow another pause grace window"
        );
    }

    #[test]
    fn play_route_change_does_not_reuse_historical_relay_for_pause_grace() {
        use std::time::{Duration, Instant};

        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.state = ConnState::Playing;
        conn.media_bytes_sent = 1;
        conn.current_stream = Some(Box::new(Stream {
            is_playing: true,
            paused: false,
            name: "live-route".to_string(),
            ..Stream::new(1)
        }));

        let mut play = Buffer::with_capacity(128);
        command::build_play(&mut play, "dead-route").unwrap();
        conn.handle_command(play.as_slice()).unwrap();
        conn.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(11));

        let mut pause = Buffer::with_capacity(64);
        command::build_pause(&mut pause, true).unwrap();
        conn.handle_command(pause.as_slice()).unwrap();
        assert!(
            conn.session_setup_timed_out(),
            "relay bytes from a previous play route must not qualify a dead route for pause grace"
        );
    }

    #[test]
    fn repeated_publish_same_route_does_not_refresh_media_deadline() {
        use std::time::{Duration, Instant};

        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream::new(1)));

        let mut buf = Buffer::with_capacity(128);
        command::build_publish(&mut buf, "room", "live").unwrap();
        conn.handle_command(buf.as_slice()).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_publishing);

        conn.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(3));

        let mut buf = Buffer::with_capacity(128);
        command::build_publish(&mut buf, "room", "live").unwrap();
        conn.handle_command(buf.as_slice()).unwrap();

        assert!(
            conn.session_setup_timed_out(),
            "repeating publish for the already-owned route must not refresh the media deadline"
        );
    }

    #[test]
    fn publish_unpublish_cycle_same_route_does_not_refresh_media_deadline() {
        use std::time::{Duration, Instant};

        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream::new(1)));

        let mut buf = Buffer::with_capacity(128);
        command::build_publish(&mut buf, "room", "live").unwrap();
        conn.handle_command(buf.as_slice()).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_publishing);

        conn.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(3));

        let mut buf = Buffer::with_capacity(128);
        command::build_fcunpublish(&mut buf, "room").unwrap();
        conn.handle_command(buf.as_slice()).unwrap();
        assert!(!conn.current_stream.as_ref().unwrap().is_publishing);

        let mut buf = Buffer::with_capacity(128);
        command::build_publish(&mut buf, "room", "live").unwrap();
        conn.handle_command(buf.as_slice()).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_publishing);

        assert!(
            conn.session_setup_timed_out(),
            "publishing, unpublishing and republishing the same route without \
             media must not refresh the publish-media squat deadline"
        );
    }

    #[test]
    fn inject_only_publisher_same_route_republish_rearms_media_deadline() {
        use std::time::{Duration, Instant};

        let mut conn = app_conn();
        conn.handle_command(publish_buf("s").as_slice()).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_publishing);

        // Media arrives only through a trusted inject (no socket media).
        conn.inject_relay_frame(FrameType::Video, 0, &[0x17, 0x01, 0xAA])
            .unwrap();
        conn.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(30));

        let mut unpublish = Buffer::with_capacity(128);
        command::build_fcunpublish(&mut unpublish, "s").unwrap();
        conn.handle_command(unpublish.as_slice()).unwrap();
        assert!(!conn.current_stream.as_ref().unwrap().is_publishing);

        // The teardown cleared the per-epoch inject counter, but the inject was
        // real media: a same-route republish must still start a fresh window.
        conn.handle_command(publish_buf("s").as_slice()).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_publishing);
        assert!(
            !conn.session_setup_timed_out(),
            "an inject-only publisher's same-route republish must re-arm the media deadline"
        );
    }

    #[test]
    fn pending_publish_allow_starts_a_fresh_media_deadline() {
        use std::time::{Duration, Instant};

        let mut conn = app_conn();
        conn.handle_command(publish_buf("s").as_slice()).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_publishing);

        conn.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(30));
        let mut unpublish = Buffer::with_capacity(128);
        command::build_fcunpublish(&mut unpublish, "s").unwrap();
        conn.handle_command(unpublish.as_slice()).unwrap();
        assert!(!conn.current_stream.as_ref().unwrap().is_publishing);

        conn.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 1 });
        conn.handle_command(publish_buf("s").as_slice()).unwrap();
        assert!(conn.has_pending_authorization());

        // The pending window can last up to the pending-auth timeout, during
        // which the route was not held, so the completion must start a fresh
        // media window rather than inherit the old, expired deadline.
        conn.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(30));
        conn.complete_publish_authorization(1, true).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_publishing);
        assert!(
            !conn.session_setup_timed_out(),
            "a same-route completion after a pending publish must start a fresh media window"
        );
    }

    #[test]
    fn duplicate_publish_after_media_keeps_the_original_deadline() {
        use std::time::{Duration, Instant};

        let mut conn = app_conn();
        conn.handle_command(publish_buf("s").as_slice()).unwrap();
        conn.media_bytes_received = 1;
        let original = Instant::now() - Duration::from_secs(3);
        conn.set_session_setup_started_for_test(original);

        conn.handle_command(publish_buf("s").as_slice()).unwrap();
        assert_eq!(conn.session_setup_started, original);
        assert_eq!(conn.media_bytes_at_epoch_start, 0);
        assert!(!conn.session_setup_timed_out());
    }

    #[test]
    fn pending_duplicate_publish_keeps_the_original_deadline() {
        use std::time::{Duration, Instant};

        let mut conn = app_conn();
        conn.handle_command(publish_buf("s").as_slice()).unwrap();
        conn.media_bytes_received = 1;
        let original = Instant::now() - Duration::from_secs(3);
        conn.set_session_setup_started_for_test(original);

        conn.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 1 });
        conn.handle_command(publish_buf("s").as_slice()).unwrap();
        assert!(conn.has_pending_authorization());
        conn.complete_publish_authorization(1, true).unwrap();

        assert_eq!(conn.session_setup_started, original);
        assert_eq!(conn.media_bytes_at_epoch_start, 0);
        assert!(!conn.session_setup_timed_out());
    }

    #[test]
    fn play_to_publish_starts_a_new_media_deadline() {
        use std::time::{Duration, Instant};

        let mut conn = app_conn();
        conn.handle_command(publish_buf("s").as_slice()).unwrap();
        let mut play = Buffer::with_capacity(128);
        command::build_play(&mut play, "s").unwrap();
        conn.handle_command(play.as_slice()).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_playing);

        conn.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(3));
        conn.handle_command(publish_buf("s").as_slice()).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_publishing);
        assert!(!conn.session_setup_timed_out());
    }

    #[test]
    fn repeated_teardown_without_new_media_does_not_extend_grace() {
        use std::time::{Duration, Instant};

        let mut conn = app_conn();
        conn.handle_command(publish_buf("s").as_slice()).unwrap();
        conn.media_bytes_received = 1;
        conn.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(30));

        let mut unpublish = Buffer::with_capacity(128);
        command::build_fcunpublish(&mut unpublish, "s").unwrap();
        conn.handle_command(unpublish.as_slice()).unwrap();
        assert!(!conn.session_setup_timed_out());
        assert_eq!(
            conn.media_bytes_at_epoch_start, 0,
            "teardown must not rebase the publish-media epoch snapshot: it is \
             what proves the publish session being torn down carried media"
        );

        conn.handle_command(publish_buf("s").as_slice()).unwrap();
        conn.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(3));
        conn.handle_command(unpublish.as_slice()).unwrap();
        conn.handle_command(publish_buf("s").as_slice()).unwrap();
        assert!(conn.session_setup_timed_out());
    }

    #[test]
    fn same_route_republish_after_published_media_rearms_media_deadline() {
        use std::time::{Duration, Instant};

        // A publisher that sends media, unpublishes, idles past
        // PUBLISH_MEDIA_REQUIRED_TIMEOUT, and then republishes the same route
        // must get a fresh publish-media window: the teardown grants setup
        // grace, but that grace expires long before the 10 s setup timeout, so
        // without re-arming the squat timer the first frame after
        // NetStream.Publish.Start is never read and the session dies silently.
        let mut conn = app_conn();
        conn.handle_command(publish_buf("s").as_slice()).unwrap();
        conn.media_bytes_received = 1;

        let mut unpublish = Buffer::with_capacity(128);
        command::build_fcunpublish(&mut unpublish, "s").unwrap();
        conn.handle_command(unpublish.as_slice()).unwrap();
        assert!(!conn.current_stream.as_ref().unwrap().is_publishing);

        // The peer idles for 3 s (past the 2 s squat window) before republishing.
        conn.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(3));
        conn.handle_command(publish_buf("s").as_slice()).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_publishing);

        assert!(
            !conn.session_setup_timed_out(),
            "a same-route republish after media flowed during the previous \
             publish session must start a fresh publish-media window"
        );
    }

    #[test]
    fn unpublish_grants_a_fresh_setup_timeout_window() {
        use std::time::{Duration, Instant};

        // Regression test: a client that has been legitimately publishing
        // for a long time (well past RTMP_SESSION_SETUP_TIMEOUT) must not
        // be reaped the instant it unpublishes -- it should get a fresh
        // grace window to republish on the same connection, not be judged
        // against however little time is left of its original setup
        // window (which may already be long gone).
        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream::new(1)));

        let mut buf = Buffer::with_capacity(128);
        command::build_publish(&mut buf, "A", "live").unwrap();
        conn.handle_command(buf.as_slice()).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_publishing);
        conn.media_bytes_received = 1;

        // Simulate having been connected/publishing for a long time already.
        conn.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(60));
        assert!(
            !conn.session_setup_timed_out(),
            "an active publisher must not be reaped regardless of connection age"
        );

        let mut buf = Buffer::with_capacity(128);
        command::build_fcunpublish(&mut buf, "A").unwrap();
        conn.handle_command(buf.as_slice()).unwrap();
        assert!(!conn.current_stream.as_ref().unwrap().is_publishing);

        assert!(
            !conn.session_setup_timed_out(),
            "unpublishing must grant a fresh setup-timeout window, not reap \
             immediately using up whatever remained of the original window"
        );
    }

    #[test]
    fn create_stream_grants_a_fresh_setup_window_to_a_live_publisher() {
        use std::time::{Duration, Instant};

        let mut conn = Conn::new();
        conn.state = ConnState::Publishing;
        conn.app = "live".to_string();
        conn.next_stream_id = 1;
        conn.active_stream_count = 1;
        conn.current_stream = Some(Box::new(Stream {
            is_publishing: true,
            ..Stream::new(1)
        }));
        conn.media_bytes_received = 1;
        let original = Instant::now() - Duration::from_secs(11);
        conn.set_session_setup_started_for_test(original);
        assert!(
            !conn.session_setup_timed_out(),
            "an active publisher with media must be exempt from the setup timeout"
        );

        let mut create = Buffer::with_capacity(128);
        command::build_create_stream(&mut create, 2.0).unwrap();
        conn.handle_command(create.as_slice()).unwrap();
        let stream = conn.current_stream.as_ref().unwrap();
        assert_eq!(
            stream.stream_id, 2,
            "createStream must replace the active stream"
        );
        assert!(
            !stream.is_publishing,
            "the old publish role must be abandoned"
        );

        // A client that replaces a live stream gets the id back in the
        // `_result` and only then sends `publish`/`play` on it. The reaper
        // runs before the next read, so without a fresh window a compliant
        // multi-stream client is disconnected before its next command lands.
        assert!(
            conn.session_setup_started > original,
            "replacing a live stream must re-arm the setup window"
        );
        assert!(
            !conn.session_setup_timed_out(),
            "createStream must not instantly expire a connection that just \
             replaced a live publish role"
        );
    }

    #[test]
    fn create_stream_without_media_cannot_reset_setup_timer() {
        use std::time::{Duration, Instant};

        // No media ever flowed and no relay bytes were sent, so the teardown
        // grace helper refuses the refresh: cycling createStream on a silent
        // connection cannot dodge the reaper.
        let mut conn = Conn::new();
        conn.state = ConnState::AppConnected;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.next_stream_id = 1;
        conn.active_stream_count = 1;
        conn.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(11));

        let mut create = Buffer::with_capacity(128);
        command::build_create_stream(&mut create, 2.0).unwrap();
        conn.handle_command(create.as_slice()).unwrap();

        // Prove the handler ran (the state gate would otherwise short-circuit).
        assert_eq!(
            conn.current_stream.as_ref().unwrap().stream_id,
            2,
            "createStream must reach the stream replacement"
        );
        assert!(
            conn.session_setup_timed_out(),
            "a silent createStream must not refresh the setup timer"
        );
    }

    #[test]
    fn play_teardown_cycling_cannot_reset_setup_timer_without_relay() {
        use std::time::{Duration, Instant};

        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(11));

        let mut play = Buffer::with_capacity(128);
        command::build_play(&mut play, "room").unwrap();
        conn.handle_command(play.as_slice()).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_playing);

        let mut teardown = Buffer::with_capacity(128);
        command::build_deletestream(&mut teardown, 2.0, 1).unwrap();
        conn.handle_command(teardown.as_slice()).unwrap();
        assert!(
            conn.session_setup_timed_out(),
            "teardown of a viewer that never received relay must not refresh the setup timer"
        );

        conn.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(9));
        conn.current_stream.as_mut().unwrap().is_playing = true;

        let mut teardown = Buffer::with_capacity(128);
        command::build_deletestream(&mut teardown, 2.0, 1).unwrap();
        conn.handle_command(teardown.as_slice()).unwrap();

        let mut play = Buffer::with_capacity(128);
        command::build_play(&mut play, "room").unwrap();
        conn.handle_command(play.as_slice()).unwrap();

        conn.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(11));
        assert!(
            conn.session_setup_timed_out(),
            "play/teardown cycling without relay must not hold slots indefinitely"
        );
    }

    #[test]
    fn teardown_commands_do_not_refresh_timer_for_a_never_active_peer() {
        use std::time::{Duration, Instant};

        // Regression test: a peer that never published/played must not be
        // able to keep dodging the setup-timeout reaper forever by
        // repeatedly sending FCUnpublish/deleteStream/closeStream --
        // resetting session_setup_started must be conditioned on a genuine
        // active->idle transition, not fire on every teardown command.
        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(11));

        let mut buf = Buffer::with_capacity(128);
        command::build_fcunpublish(&mut buf, "A").unwrap();
        conn.handle_command(buf.as_slice()).unwrap();
        assert!(
            conn.session_setup_timed_out(),
            "FCUnpublish on a stream that was never publishing must not reset the timer"
        );

        conn.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(11));
        let mut buf = Buffer::with_capacity(128);
        command::build_deletestream(&mut buf, 2.0, 1).unwrap();
        conn.handle_command(buf.as_slice()).unwrap();
        assert!(
            conn.session_setup_timed_out(),
            "deleteStream on a stream that was never active must not reset the timer"
        );

        conn.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(11));
        let mut buf = Buffer::with_capacity(128);
        crate::amf::amf0::write_string(&mut buf, "closeStream").unwrap();
        crate::amf::amf0::write_number(&mut buf, 2.0).unwrap();
        crate::amf::amf0::write_null(&mut buf).unwrap();
        conn.handle_command(buf.as_slice()).unwrap();
        assert!(
            conn.session_setup_timed_out(),
            "closeStream on a stream that was never active must not reset the timer"
        );
    }

    #[test]
    fn delete_stream_clears_is_playing_and_grants_a_fresh_window() {
        use std::time::{Duration, Instant};

        // Regression test: deleteStream is sent by players, not just
        // publishers. The FCUnpublish/deleteStream arm must clear
        // is_playing too (not just is_publishing), otherwise a player that
        // tears down via deleteStream would never be considered idle and
        // could hold its slot forever.
        let mut conn = Conn::new();
        conn.app = "live".to_string();
        // Model a viewer that has actually received relay; squatters with
        // zero outbound relay are reaped separately (see
        // `session_setup_timed_out`).
        conn.media_bytes_sent = 1;
        conn.current_stream = Some(Box::new(Stream {
            is_playing: true,
            ..Stream::new(1)
        }));
        conn.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(60));
        assert!(
            !conn.session_setup_timed_out(),
            "an active player must not be reaped regardless of connection age"
        );

        let mut buf = Buffer::with_capacity(128);
        command::build_deletestream(&mut buf, 2.0, 1).unwrap();
        conn.handle_command(buf.as_slice()).unwrap();

        assert!(
            !conn.current_stream.as_ref().unwrap().is_playing,
            "deleteStream must clear is_playing"
        );
        assert!(
            !conn.session_setup_timed_out(),
            "tearing down an active player via deleteStream must grant a fresh setup-timeout \
             window, not reap immediately"
        );
    }

    #[test]
    fn delete_stream_clears_paused_flag() {
        // Regression test: deleteStream must reset `paused` like
        // closeStream does. play() never resets `paused` on its own, and
        // relay delivery is gated on !paused, so a pause -> deleteStream ->
        // play sequence on the same connection would otherwise leave
        // playback silently stuck with no relayed frames.
        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream {
            is_playing: true,
            paused: true,
            ..Stream::new(1)
        }));

        let mut buf = Buffer::with_capacity(128);
        command::build_deletestream(&mut buf, 2.0, 1).unwrap();
        conn.handle_command(buf.as_slice()).unwrap();

        assert!(
            !conn.current_stream.as_ref().unwrap().paused,
            "deleteStream must clear paused"
        );
    }

    #[test]
    fn unanswered_ping_timeouts_close_connection() {
        let mut conn = Conn::new();
        conn.client_fd = 0;
        conn.transport = None;
        conn.state = ConnState::AppConnected;
        conn.last_ping_sent = Some(Instant::now() - PING_TIMEOUT - Duration::from_secs(1));
        conn.pending_pings
            .insert(42, Instant::now() - PING_TIMEOUT - Duration::from_secs(1));

        assert!(
            matches!(conn.maybe_send_ping(), Err(ErrorCode::Protocol)),
            "stale unanswered pings must fail the connection"
        );
    }

    #[test]
    fn late_pong_is_tolerated_while_media_is_draining_to_the_peer() {
        let mut conn = Conn::new();
        conn.client_fd = 0;
        conn.transport = None;
        conn.state = ConnState::AppConnected;
        let stale = Instant::now() - PING_TIMEOUT - Duration::from_secs(1);
        conn.last_ping_sent = Some(stale);
        conn.pending_pings.insert(42, stale);
        // A slow viewer is still accepting media: its pong is merely stuck
        // behind the backlog, not missing.
        conn.last_send_progress = Some(Instant::now());
        conn.maybe_send_ping().unwrap();
        assert_eq!(
            conn.pending_pings.len(),
            1,
            "no extra pings piled up behind the backlog"
        );
        assert!(conn.queued_ping.is_none());

        // Once media stops flowing, the stale ping counts again.
        conn.last_send_progress = Some(stale);
        assert!(matches!(conn.maybe_send_ping(), Err(ErrorCode::Protocol)));
    }

    #[test]
    fn publisher_that_keeps_sending_survives_unanswered_pings() {
        let mut conn = Conn::new();
        conn.client_fd = 0;
        conn.transport = None;
        conn.state = ConnState::Publishing;
        let stale = Instant::now() - PING_TIMEOUT - Duration::from_secs(1);
        conn.last_ping_sent = Some(stale);
        conn.pending_pings.insert(42, stale);
        // Media keeps arriving from the encoder, which never answers pings.
        conn.last_recv_progress = Some(Instant::now());
        conn.maybe_send_ping().unwrap();
        assert!(
            conn.pending_pings.is_empty(),
            "the unanswered ping is dropped instead of blocking later probes"
        );
        let queued = conn.queued_ping.as_mut().expect("a new probe is sent");
        assert_ne!(queued.token, 42);

        // Once the encoder goes quiet too, the unanswered ping counts.
        queued.queued_at = stale;
        conn.last_recv_progress = Some(stale);
        assert!(matches!(conn.maybe_send_ping(), Err(ErrorCode::Protocol)));
    }

    #[test]
    fn publisher_that_stops_reading_is_closed_after_write_stall() {
        use crate::net::testing::stream_pair;

        let (end, _peer) = stream_pair().unwrap();
        end.set_nonblocking(true).unwrap();
        let mut conn = Conn::new();
        conn.client_fd = 0;
        conn.transport = Some(crate::net::testing::transport_from(end));
        conn.state = ConnState::Publishing;
        // The encoder keeps sending but never reads: fill its socket.
        let chunk = [0u8; 64 * 1024];
        while conn.send_stalled_since.is_none() {
            conn.send_buffer.write(&chunk).unwrap();
            conn.flush().unwrap();
        }
        conn.last_recv_progress = Some(Instant::now());
        conn.last_ping_sent = Some(Instant::now());
        conn.maybe_send_ping().unwrap();

        conn.send_stalled_since =
            Some(Instant::now() - WRITE_STALL_TIMEOUT - Duration::from_secs(1));
        assert!(matches!(conn.maybe_send_ping(), Err(ErrorCode::Protocol)));
    }

    #[test]
    fn any_flushed_byte_clears_the_write_stall() {
        let mut conn = Conn::new();
        conn.send_stalled_since = Some(Instant::now() - WRITE_STALL_TIMEOUT);
        conn.note_bytes_sent(1);
        assert!(conn.send_stalled_since.is_none());
    }

    #[test]
    fn control_sized_flushes_do_not_count_as_send_progress() {
        use crate::net::testing::{PairStream, stream_pair};

        let (end, _peer) = stream_pair().unwrap();
        end.set_nonblocking(true).unwrap();
        let mut conn = Conn::new();
        conn.client_fd = 0;
        conn.transport = Some(crate::net::testing::transport_from(end));
        conn.send_buffer.write(&[0u8; 64]).unwrap();
        conn.flush().unwrap();
        assert!(conn.last_send_progress.is_none());
        conn.send_buffer.write(&[0u8; SEND_PROGRESS_BYTES]).unwrap();
        conn.flush().unwrap();
        assert!(conn.last_send_progress.is_some());
    }

    /// Staged media sent straight to the socket must produce exactly the
    /// bytes the buffered path queues, and whatever the socket does not take
    /// must be queued in order behind what it did.
    #[test]
    fn staged_media_send_matches_buffered_bytes() {
        use crate::chunk::media_out::encode_media_body;
        use crate::net::testing::{PairStream, stream_pair};
        use std::io::Read;

        let (end, mut peer) = stream_pair().unwrap();
        end.set_nonblocking(true).unwrap();
        let mut direct = Conn::new();
        direct.client_fd = 0;
        direct.transport = Some(crate::net::testing::transport_from(end));
        let mut buffered = Conn::new();

        // Small frames the socket takes whole, then batches larger than the
        // socket buffer until part of one has to be queued. A Unix socket
        // takes part of the first large batch; Winsock accepts a whole send
        // while its buffer has room and refuses the next one, so there the
        // second large batch is the one that gets queued.
        let small = vec![vec![0x17u8; 300], vec![0xafu8; 40]];
        let large = vec![vec![0x27u8; 4 << 20], vec![0xafu8; 40]];
        let mut ts = 0;
        for n in 0..8 {
            if direct.send_buffer.available() > 0 {
                break;
            }
            let batch = if n == 0 { &small } else { &large };
            assert!(direct.can_stage_media());
            let mut headers = Buffer::new();
            let mut bodies = Vec::new();
            for payload in batch {
                let mut body = Buffer::new();
                encode_media_body(&mut body, FrameType::Video, ts, payload, 128).unwrap();
                let head_len = direct
                    .stage_encoded_media_body(
                        FrameType::Video,
                        ts,
                        payload.len(),
                        body.available(),
                        &mut headers,
                    )
                    .unwrap();
                buffered
                    .send_encoded_media_body(FrameType::Video, ts, payload.len(), body.peek())
                    .unwrap();
                bodies.push((head_len, body));
                ts += 33;
            }
            assert!(direct.staged_media_bytes() > 0);
            let mut parts: Vec<&[u8]> = Vec::new();
            let mut offset = 0;
            for (head_len, body) in &bodies {
                parts.push(&headers.peek()[offset..offset + head_len]);
                parts.push(body.peek());
                offset += head_len;
            }
            direct.send_staged_media(&parts).unwrap();
            assert_eq!(direct.staged_media_bytes(), 0);
            if n == 0 {
                assert_eq!(direct.send_buffer.available(), 0, "small batch sent whole");
            }
        }
        assert!(direct.send_buffer.available() > 0, "remainder queued");
        assert_eq!(direct.media_bytes_sent, buffered.media_bytes_sent);
        let expected = buffered.send_buffer.peek().to_vec();
        peer.set_nonblocking(true).unwrap();
        let mut received = Vec::new();
        let mut chunk = vec![0u8; 1 << 16];
        while received.len() < expected.len() {
            direct.flush().unwrap();
            match peer.read(&mut chunk) {
                Ok(n) => received.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("{e}"),
            }
        }
        assert_eq!(received, expected);
        assert_eq!(direct.send_buffer.available(), 0);
    }

    #[test]
    fn excessive_pending_pings_close_connection() {
        let mut conn = Conn::new();
        conn.client_fd = 0;
        conn.transport = None;
        conn.state = ConnState::AppConnected;
        conn.last_ping_sent = Some(Instant::now() - PING_INTERVAL - Duration::from_millis(1));
        for token in 1..=MAX_PENDING_PINGS as u32 {
            conn.pending_pings
                .insert(token, Instant::now() - Duration::from_millis(100));
        }

        assert!(
            matches!(conn.maybe_send_ping(), Err(ErrorCode::Protocol)),
            "too many unanswered pings must fail the connection"
        );
    }

    #[test]
    fn ping_timeout_starts_after_flush_not_queue() {
        use crate::net::testing::{PairStream, stream_pair};

        let (client_end, _peer) = stream_pair().unwrap();
        client_end.set_nonblocking(true).unwrap();

        let mut conn = Conn::new();
        conn.client_fd = 0;
        conn.state = ConnState::AppConnected;
        conn.transport = Some(crate::net::testing::transport_from(client_end));
        conn.send_buffer.write(b"backlog").unwrap();

        conn.maybe_send_ping().unwrap();
        assert!(
            conn.pending_pings.is_empty(),
            "unflushed ping must not start the RTT timeout"
        );
        assert!(conn.queued_ping.is_some());
        assert!(
            conn.last_ping_sent.is_none(),
            "ping interval must not advance until the ping is flushed"
        );

        conn.flush().unwrap();
        assert_eq!(conn.pending_pings.len(), 1);
        assert!(conn.queued_ping.is_none());
        assert!(conn.last_ping_sent.is_some());
    }

    #[test]
    fn commit_flushed_ping_waits_for_ping_bytes_not_later_media() {
        let mut conn = Conn::new();
        conn.client_fd = 0;
        conn.state = ConnState::AppConnected;
        conn.transport = None;
        conn.send_buffer.write(b"still queued").unwrap();
        conn.queued_ping = Some(QueuedPing {
            token: 1,
            queued_at: Instant::now(),
            bytes_until_flushed: conn.send_buffer.available(),
        });

        conn.flush().unwrap();
        assert!(
            conn.pending_pings.is_empty(),
            "ping must not be timed until its own queued bytes are flushed"
        );
        assert!(conn.queued_ping.is_some());

        if let Some(ref mut queued) = conn.queued_ping {
            queued.bytes_until_flushed = 0;
        }
        conn.flush().unwrap();
        assert_eq!(conn.pending_pings.len(), 1);
        assert!(conn.queued_ping.is_none());
    }

    #[test]
    fn commit_flushed_ping_does_not_wait_for_post_ping_media() {
        let mut conn = Conn::new();
        conn.client_fd = 0;
        conn.state = ConnState::AppConnected;
        conn.transport = None;
        conn.send_buffer.write(b"backlog").unwrap();

        conn.maybe_send_ping().unwrap();
        let bytes_through_ping = conn.queued_ping.as_ref().unwrap().bytes_until_flushed;
        conn.send_buffer.write(b"after-ping").unwrap();
        assert_eq!(
            bytes_through_ping,
            conn.send_buffer.available() - b"after-ping".len(),
            "flush target must exclude post-ping media appended afterward"
        );

        conn.send_buffer.drain(bytes_through_ping);
        if let Some(ref mut queued) = conn.queued_ping {
            queued.bytes_until_flushed = 0;
        }
        conn.flush().unwrap();

        assert_eq!(
            conn.pending_pings.len(),
            1,
            "ping RTT must start once the ping leaves the buffer, not after post-ping media"
        );
        assert!(conn.queued_ping.is_none());
        assert_eq!(conn.send_buffer.available(), b"after-ping".len());
        assert_eq!(conn.send_buffer.peek(), b"after-ping");
    }

    #[test]
    fn stale_queued_ping_closes_connection() {
        let mut conn = Conn::new();
        conn.client_fd = 0;
        conn.transport = None;
        conn.state = ConnState::AppConnected;
        conn.queued_ping = Some(QueuedPing {
            token: 7,
            queued_at: Instant::now() - PING_TIMEOUT - Duration::from_secs(1),
            bytes_until_flushed: 1,
        });

        assert!(
            matches!(conn.maybe_send_ping(), Err(ErrorCode::Protocol)),
            "unflushed ping stuck longer than PING_TIMEOUT must close the connection"
        );
    }

    #[test]
    fn media_frames_on_wrong_msg_stream_id_are_ignored() {
        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        if let Some(s) = conn.current_stream.as_mut() {
            s.is_publishing = true;
        }

        let payload = vec![0x17, 0x01, 0x00, 0x00, 0x00];
        conn.handle_media_frame(99, FrameType::Video, 0, &payload, None)
            .unwrap();
        assert!(conn.pending_relay.is_empty());
    }

    #[test]
    fn read_messages_respects_recv_level_message_budget() {
        use crate::chunk::writer::chunk_write;

        let mut conn = Conn::new();
        conn.state = ConnState::Connected;

        let mut wire = Buffer::new();
        for i in 0..300usize {
            let payload = [i as u8];
            let msg = ChunkMessage {
                csid: 2,
                fmt: 0,
                timestamp: 0,
                msg_length: 1,
                msg_type_id: 0x03,
                msg_stream_id: 0,
                is_complete: false,
            };
            chunk_write(&mut wire, &msg, &payload, 1, 128).unwrap();
        }
        conn.recv_buffer = wire;

        let mut budget = MAX_MESSAGES_PER_RECV;
        let _ = conn.read_messages(&mut budget);
        assert_eq!(budget, 0);
        assert!(conn.recv_buffer.available() > 0);
    }

    #[test]
    fn recv_rejects_recv_buffer_growth_past_cap() {
        let mut conn = Conn::new();
        conn.recv_buffer
            .write(&vec![0u8; MAX_RECV_BUFFER_BYTES])
            .unwrap();
        assert!(matches!(conn.recv(&[1]), Err(ErrorCode::Protocol)));
    }

    #[test]
    fn recv_staging_cap_tracks_a_raised_max_msg_length() {
        let mut conn = Conn::new();
        let default_cap = conn.recv_staging_cap();
        conn.chunk_reg.max_msg_length = RTMP_WIRE_MAX_MSG_LENGTH;
        assert!(
            conn.recv_staging_cap() > default_cap,
            "raising max_msg_length must raise the staging cap"
        );
    }

    #[test]
    fn multitrack_invokes_on_frame_cb_per_track() {
        use std::sync::{LazyLock, Mutex};

        static SEEN_TRACK_IDS: LazyLock<Mutex<Vec<u8>>> = LazyLock::new(|| Mutex::new(Vec::new()));

        fn record_track_id(frame: &Frame) {
            SEEN_TRACK_IDS.lock().unwrap().push(frame.track_id);
        }

        SEEN_TRACK_IDS.lock().unwrap().clear();
        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        if let Some(s) = conn.current_stream.as_mut() {
            s.is_publishing = true;
        }
        conn.on_frame_cb = Some(record_track_id);

        let payload = vec![
            0x86, 0x10, b'a', b'v', b'c', b'1', 0x00, 0x00, 0x00, 0x03, 0xAA, 0xBB, 0xCC, 0x01,
            0x00, 0x00, 0x02, 0xDD, 0xEE,
        ];
        conn.handle_media_frame(1, FrameType::Video, 0, &payload, None)
            .unwrap();

        assert_eq!(*SEEN_TRACK_IDS.lock().unwrap(), vec![0, 1]);
        assert_eq!(conn.pending_relay.len(), 1);
        assert_eq!(conn.pending_relay[0].payload, payload);
    }

    #[test]
    fn multitrack_codec_is_detected_before_authorization() {
        use std::sync::{LazyLock, Mutex};

        static SEEN_CODEC: LazyLock<Mutex<Option<String>>> = LazyLock::new(|| Mutex::new(None));
        fn allow_media(_: u64, _: FrameType, codec: Option<&str>) -> bool {
            *SEEN_CODEC.lock().unwrap() = codec.map(str::to_owned);
            true
        }

        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.current_stream.as_mut().unwrap().is_publishing = true;
        conn.on_media_cb = Some(allow_media);
        let payload = vec![0x86, 0x10, b'a', b'v', b'c', b'1', 0, 0, 0, 1, 0xAA];
        conn.handle_media_frame(1, FrameType::Video, 0, &payload, None)
            .unwrap();
        assert_eq!(SEEN_CODEC.lock().unwrap().as_deref(), Some("avc1"));
    }

    #[test]
    fn on_media_cb_authorizes_each_frame_codec_not_first_frame_pin() {
        fn allow_avc1_only(_: u64, frame_type: FrameType, codec: Option<&str>) -> bool {
            if frame_type == FrameType::Video {
                return codec == Some("avc1");
            }
            true
        }

        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.current_stream.as_mut().unwrap().is_publishing = true;
        conn.on_media_cb = Some(allow_avc1_only);

        let avc1_multitrack = vec![0x86, 0x10, b'a', b'v', b'c', b'1', 0, 0, 0, 1, 0xAA];
        conn.handle_media_frame(1, FrameType::Video, 0, &avc1_multitrack, None)
            .unwrap();
        assert_eq!(conn.pending_relay.len(), 1);

        let vp09 = vec![0x90, b'v', b'p', b'0', b'9'];
        assert_eq!(
            conn.handle_media_frame(1, FrameType::Video, 1, &vp09, None),
            Err(ErrorCode::Auth)
        );
        assert_eq!(conn.pending_relay.len(), 1);
    }

    #[test]
    fn on_media_cb_authorizes_every_track_in_many_codecs_container() {
        fn allow_avc1_only(_: u64, frame_type: FrameType, codec: Option<&str>) -> bool {
            if frame_type == FrameType::Video {
                return codec == Some("avc1");
            }
            true
        }

        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.current_stream.as_mut().unwrap().is_publishing = true;
        conn.on_media_cb = Some(allow_avc1_only);

        // ManyTracksManyCodecs container: first track is the allowed "avc1",
        // second track is the disallowed "vp09". Authorization must inspect
        // every track, not just the first, or a publisher could smuggle the
        // disallowed codec past `on_media_cb` by pairing it with an allowed
        // first track.
        let mixed_codec_frame = vec![
            0x86, 0x20, // multitrack video, type=ManyTracksManyCodecs
            b'a', b'v', b'c', b'1', 0x00, 0x00, 0x00, 0x01, 0xAA, // track 0: avc1
            b'v', b'p', b'0', b'9', 0x01, 0x00, 0x00, 0x01, 0xBB, // track 1: vp09
        ];
        assert_eq!(
            conn.handle_media_frame(1, FrameType::Video, 0, &mixed_codec_frame, None),
            Err(ErrorCode::Auth)
        );
        assert!(conn.pending_relay.is_empty());
    }

    #[test]
    fn on_media_cb_authorizes_shared_codec_in_many_tracks_container() {
        fn allow_avc1_only(_: u64, frame_type: FrameType, codec: Option<&str>) -> bool {
            if frame_type == FrameType::Video {
                return codec == Some("avc1");
            }
            true
        }

        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.current_stream.as_mut().unwrap().is_publishing = true;
        conn.on_media_cb = Some(allow_avc1_only);

        // ManyTracks container: both tracks share the disallowed "vp09"
        // codec. Even though every track carries the same codec here, this
        // container type still runs `foreach_track`/`media_allowed` rather
        // than the single-codec fast path, and must reject the frame.
        let shared_disallowed_codec_frame = vec![
            0x86, 0x10, // multitrack video, type=ManyTracks
            b'v', b'p', b'0', b'9', // shared fourcc: vp09
            0x00, 0x00, 0x00, 0x01, 0xAA, // track 0
            0x01, 0x00, 0x00, 0x01, 0xBB, // track 1
        ];
        assert_eq!(
            conn.handle_media_frame(1, FrameType::Video, 0, &shared_disallowed_codec_frame, None),
            Err(ErrorCode::Auth)
        );
        assert!(conn.pending_relay.is_empty());
    }

    #[test]
    fn on_media_cb_receives_hex_label_for_non_utf8_fourcc() {
        use std::sync::{LazyLock, Mutex};

        static SEEN_CODEC: LazyLock<Mutex<Option<String>>> = LazyLock::new(|| Mutex::new(None));
        fn record_codec(_: u64, _: FrameType, codec: Option<&str>) -> bool {
            *SEEN_CODEC.lock().unwrap() = codec.map(str::to_owned);
            true
        }

        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.current_stream.as_mut().unwrap().is_publishing = true;
        conn.on_media_cb = Some(record_codec);

        let non_utf8_fourcc = vec![0x90, 0x80, 0x80, 0x80, 0x80, 0x00, 0x00, 0x00, 0x01, 0xAA];
        conn.handle_media_frame(1, FrameType::Video, 0, &non_utf8_fourcc, None)
            .unwrap();
        assert_eq!(
            SEEN_CODEC.lock().unwrap().as_deref(),
            Some("fourcc:80808080")
        );
    }

    #[test]
    fn on_media_cb_deny_list_can_block_hex_fourcc_labels() {
        fn deny_hex_fourcc(_: u64, frame_type: FrameType, codec: Option<&str>) -> bool {
            if frame_type == FrameType::Video {
                return !codec.is_some_and(|c| c.starts_with("fourcc:"));
            }
            true
        }

        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.current_stream.as_mut().unwrap().is_publishing = true;
        conn.on_media_cb = Some(deny_hex_fourcc);

        let non_utf8_fourcc = vec![0x90, 0x80, 0x80, 0x80, 0x80, 0x00, 0x00, 0x00, 0x01, 0xAA];
        assert_eq!(
            conn.handle_media_frame(1, FrameType::Video, 0, &non_utf8_fourcc, None),
            Err(ErrorCode::Auth)
        );
        assert!(conn.pending_relay.is_empty());
    }

    #[test]
    fn on_media_cb_deny_list_observes_unknown_legacy_codec_nibble() {
        fn deny_legacy_vp6(_: u64, frame_type: FrameType, codec: Option<&str>) -> bool {
            if frame_type == FrameType::Video {
                return codec != Some("legacy:4");
            }
            true
        }

        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.current_stream.as_mut().unwrap().is_publishing = true;
        conn.on_media_cb = Some(deny_legacy_vp6);

        // Legacy FLV video with codec nibble 4 (VP6) must surface a stable
        // identity to `on_media_cb`, not `None`.
        let legacy_vp6 = vec![0x14, 0x01, 0xAA];
        assert_eq!(
            conn.handle_media_frame(1, FrameType::Video, 0, &legacy_vp6, None),
            Err(ErrorCode::Auth)
        );
        assert!(conn.pending_relay.is_empty());
    }

    #[test]
    fn modex_wrapper_cannot_bypass_codec_deny_list_without_caps_ex() {
        fn allow_avc1_only(_: u64, frame_type: FrameType, codec: Option<&str>) -> bool {
            frame_type == FrameType::Video && codec == Some("avc1")
        }

        let mut conn = Conn::new();
        conn.relay_enabled = true;
        // Legacy connect: negotiated_caps.caps_ex_mask stays 0.
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.current_stream.as_mut().unwrap().is_publishing = true;
        conn.on_media_cb = Some(allow_avc1_only);

        // Naive exvideo_parse reads bytes 1..5 as the FourCC on ModEx packets.
        // Craft those bytes as "avc1" while the peeled inner packet is vp09.
        let payload = vec![
            0x97, b'a', b'v', b'c', b'1', 0x02, 0, 1, 2, 0x01, 0x90, b'v', b'p', b'0', b'9', 0, 0,
            0, 0xBB,
        ];
        assert_eq!(
            conn.handle_media_frame(1, FrameType::Video, 0, &payload, None),
            Err(ErrorCode::Auth),
            "ModEx wrapper must not let publishers smuggle a disallowed inner codec \
             past on_media_cb when capsEx was not negotiated"
        );
        assert!(conn.pending_relay.is_empty());
    }

    #[test]
    fn excessive_modex_chain_cannot_bypass_codec_deny_list() {
        fn allow_avc1_only(_: u64, frame_type: FrameType, codec: Option<&str>) -> bool {
            frame_type == FrameType::Video && codec == Some("avc1")
        }

        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.negotiated_caps.has_caps_ex = true;
        conn.negotiated_caps.caps_ex_mask = CAPS_EX_MASK_MODEX;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.current_stream.as_mut().unwrap().is_publishing = true;
        conn.on_media_cb = Some(allow_avc1_only);

        let mut payload = vec![0x97, b'a', b'v', b'c', b'1'];
        for _ in 0..40 {
            payload.extend_from_slice(&[0x00, 0x00, 0x07]);
        }
        payload.extend_from_slice(&[0x90, b'v', b'p', b'0', b'9', 0, 0, 0, 0xBB]);
        assert_eq!(
            conn.handle_media_frame(1, FrameType::Video, 0, &payload, None),
            Err(ErrorCode::Auth),
            "unpeelable ModEx chains must not bypass codec-specific deny lists"
        );
        assert!(conn.pending_relay.is_empty());
    }

    #[test]
    fn modex_video_command_frame_cannot_bypass_codec_deny_list() {
        fn deny_hevc_and_av1(_: u64, frame_type: FrameType, codec: Option<&str>) -> bool {
            if frame_type == FrameType::Video {
                return !matches!(codec, Some("hvc1") | Some("av01"));
            }
            true
        }

        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.negotiated_caps.has_caps_ex = true;
        conn.negotiated_caps.caps_ex_mask = CAPS_EX_MASK_MODEX;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.current_stream.as_mut().unwrap().is_publishing = true;
        conn.on_media_cb = Some(deny_hevc_and_av1);

        // 0xD7 = IsExHeader | frame type 5 (VideoCommand) | packet type 7
        // (ModEx). The wrapper cannot be peeled here, so the frame type still
        // describes the *inner* packet: classifying it as an always-allowed
        // command frame would let the wrapped hvc1 pass the deny list.
        let mut payload = vec![0xD7, b'a', b'v', b'c', b'1'];
        for _ in 0..40 {
            payload.extend_from_slice(&[0x00, 0x00, 0x07]);
        }
        payload.extend_from_slice(&[0x90, b'h', b'v', b'c', b'1', 0xAA]);
        assert_eq!(
            conn.handle_media_frame(1, FrameType::Video, 0, &payload, None),
            Err(ErrorCode::Auth),
            "a ModEx wrapper carrying frame type 5 must not be classified as \
             a command frame and bypass a codec deny list"
        );
        assert!(conn.pending_relay.is_empty());
    }

    #[test]
    fn legacy_video_command_is_not_mistaken_for_avc_media() {
        fn deny_avc(_: u64, frame_type: FrameType, codec: Option<&str>) -> bool {
            frame_type != FrameType::Video || codec != Some("avc1")
        }

        // Legacy FLV frame type 5: the low nibble is a command byte, not an
        // AVC codec id. A policy that denies AVC must not deny or mislabel a
        // seek command (and a command must not be cached as a header).
        assert_eq!(
            detect_video_codec(&[0x57, 0x01]),
            Some(VIDEO_COMMAND_CODEC_LABEL.to_string())
        );

        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.current_stream.as_mut().unwrap().is_publishing = true;
        conn.on_media_cb = Some(deny_avc);
        assert_eq!(
            conn.handle_media_frame(1, FrameType::Video, 0, &[0x57, 0x01], None),
            Ok(())
        );
        assert!(conn.detected_video_codec.is_none());
    }

    #[test]
    fn audio_silence_is_not_mistaken_for_an_unknown_codec() {
        fn deny_aac(_: u64, frame_type: FrameType, codec: Option<&str>) -> bool {
            frame_type != FrameType::Audio || codec != Some("mp4a")
        }

        // A zero-length audio message is the RTMP/E-RTMP silence message: it
        // has no AudioTagHeader and therefore no codec. A codec deny list must
        // not auto-deny it and tear the publisher down.
        assert_eq!(
            detect_audio_codec(&[]),
            Some(AUDIO_SILENCE_CODEC_LABEL.to_string())
        );

        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.current_stream.as_mut().unwrap().is_publishing = true;
        conn.on_media_cb = Some(deny_aac);
        assert_eq!(
            conn.handle_media_frame(1, FrameType::Audio, 0, &[], None),
            Ok(())
        );
        assert!(conn.detected_audio_codec.is_none());
    }

    #[test]
    fn on_media_cb_deny_list_blocks_wildcard_enhanced_fourcc() {
        fn deny_hevc_and_av1(_: u64, frame_type: FrameType, codec: Option<&str>) -> bool {
            if frame_type == FrameType::Video {
                return !matches!(codec, Some("hvc1") | Some("av01"));
            }
            true
        }

        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.current_stream.as_mut().unwrap().is_publishing = true;
        conn.on_media_cb = Some(deny_hevc_and_av1);

        let hvc1 = vec![0x90, b'h', b'v', b'c', b'1', 0, 0, 0, 1, 0xAA];
        assert_eq!(
            conn.handle_media_frame(1, FrameType::Video, 0, &hvc1, None),
            Err(ErrorCode::Auth)
        );

        let wildcard = vec![0x90, b'*', b' ', b' ', b' ', 0, 0, 0, 1, 0xAA];
        assert_eq!(
            conn.handle_media_frame(1, FrameType::Video, 0, &wildcard, None),
            Err(ErrorCode::Auth),
            "wildcard media FourCC must not bypass codec-specific deny lists"
        );
        assert!(conn.pending_relay.is_empty());
    }

    #[test]
    fn evict_active_publish_route_clears_detected_codecs() {
        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.current_stream.as_mut().unwrap().is_publishing = true;
        let payload = vec![0x86, 0x10, b'a', b'v', b'c', b'1', 0, 0, 0, 1, 0xAA];
        conn.handle_media_frame(1, FrameType::Video, 0, &payload, None)
            .unwrap();
        assert_eq!(conn.detected_video_codec.as_deref(), Some("avc1"));

        conn.evict_active_publish_route();
        assert!(conn.detected_video_codec.is_none());
        assert!(conn.detected_audio_codec.is_none());
    }

    #[test]
    fn enhanced_video_metadata_frame_populates_detected_hdr_info() {
        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.current_stream.as_mut().unwrap().is_publishing = true;

        assert!(conn.detected_hdr_info.is_none());

        let mut amf = Buffer::new();
        crate::amf::amf0::write_object_begin(&mut amf).unwrap();
        crate::amf::amf0::write_object_key(&mut amf, "colorPrimaries").unwrap();
        crate::amf::amf0::write_number(&mut amf, 1.0).unwrap();
        crate::amf::amf0::write_object_key(&mut amf, "transferCharacteristics").unwrap();
        crate::amf::amf0::write_number(&mut amf, 2.0).unwrap();
        crate::amf::amf0::write_object_key(&mut amf, "matrixCoefficients").unwrap();
        crate::amf::amf0::write_number(&mut amf, 3.0).unwrap();
        crate::amf::amf0::write_object_end(&mut amf).unwrap();

        let mut payload = vec![0x94, b'h', b'v', b'c', b'1']; // ex-header, frame_type=1, packet_type=4 (Metadata)
        payload.extend_from_slice(amf.as_slice());
        conn.handle_media_frame(1, FrameType::Video, 0, &payload, None)
            .unwrap();

        let hdr = conn.detected_hdr_info.expect("colorInfo must be captured");
        assert_eq!(hdr.color_primaries, 1);
        assert_eq!(hdr.transfer_chars, 2);
        assert_eq!(hdr.matrix_coeffs, 3);

        conn.evict_active_publish_route();
        assert!(
            conn.detected_hdr_info.is_none(),
            "detected_hdr_info must be cleared alongside the other detected-* fields"
        );
    }

    #[test]
    fn inject_relay_frame_rejects_playing_only_connection() {
        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream {
            stream_id: 1,
            name: "cam".to_string(),
            is_publishing: false,
            is_playing: true,
            paused: false,
            receive_audio: true,
            receive_video: true,
        }));
        assert!(
            conn.inject_relay_frame(FrameType::Video, 0, &[0x17, 0x01, 0xAA])
                .is_err(),
            "playing-only connections must not inject publisher media"
        );
    }

    #[test]
    fn evict_active_publish_route_releases_idle_inject_claim() {
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};

        let routes = Arc::new(Mutex::new(HashMap::new()));
        let registry = PublishRouteRegistry::new(Arc::clone(&routes));
        let key = ("live".to_string(), "cam".to_string());

        let mut conn = Conn::new();
        conn.conn_id = 7;
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream {
            name: "cam".to_string(),
            ..Stream::new(1)
        }));
        conn.publish_routes = Some(registry);

        conn.inject_relay_frame(FrameType::Video, 0, &[0x17, 0x01, 0xAA])
            .unwrap();
        assert_eq!(routes.lock().unwrap().get(&key), Some(&7));

        // No publish/play command ever ran (current_stream.is_publishing is
        // still false), but a later createStream/play/teardown still calls
        // evict_active_publish_route(); the claim from the idle inject must
        // not survive it, or the route stays unavailable to a real publisher
        // until this connection closes.
        conn.evict_active_publish_route();
        assert!(
            routes.lock().unwrap().get(&key).is_none(),
            "route claimed by an idle inject must be released on stream replacement"
        );
    }

    #[test]
    fn inject_relay_frame_releases_fresh_claim_when_queueing_fails() {
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};

        let routes = Arc::new(Mutex::new(HashMap::new()));
        let registry = PublishRouteRegistry::new(Arc::clone(&routes));
        let key = ("live".to_string(), "cam".to_string());

        let mut conn = Conn::new();
        conn.conn_id = 7;
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream {
            name: "cam".to_string(),
            ..Stream::new(1)
        }));
        conn.publish_routes = Some(registry);
        conn.max_pending_relay_bytes = 0;

        assert!(
            conn.inject_relay_frame(FrameType::Video, 0, &[0x17, 0x01, 0xAA])
                .is_err(),
            "queueing must fail once the pending-relay byte budget is exhausted"
        );
        assert!(
            routes.lock().unwrap().get(&key).is_none(),
            "a claim taken only to service a rejected frame must not be left behind"
        );

        // A different connection must now be able to claim the route.
        let mut other = Conn::new();
        other.conn_id = 9;
        other.app = "live".to_string();
        other.current_stream = Some(Box::new(Stream {
            name: "cam".to_string(),
            ..Stream::new(1)
        }));
        other.publish_routes = Some(PublishRouteRegistry::new(Arc::clone(&routes)));
        assert!(
            other
                .inject_relay_frame(FrameType::Video, 0, &[0x17, 0x01, 0xAA])
                .is_ok(),
            "a rolled-back claim must not block a subsequent legitimate claim"
        );
    }

    fn allow_release_stream(_conn_id: u64, _app: &str, _stream_name: &str) -> bool {
        true
    }

    #[test]
    fn release_stream_force_releases_a_route_owned_by_another_connection_when_authorized() {
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};

        let routes = Arc::new(Mutex::new(HashMap::new()));
        let key = ("live".to_string(), "cam1".to_string());
        PublishRouteRegistry::new(Arc::clone(&routes)).claim(7, "live", "cam1");
        assert_eq!(routes.lock().unwrap().get(&key), Some(&7));

        let mut conn = Conn::new();
        conn.conn_id = 9;
        conn.app = "live".to_string();
        conn.publish_routes = Some(PublishRouteRegistry::new(Arc::clone(&routes)));
        conn.on_release_stream_cb = Some(allow_release_stream);

        let mut buf = Buffer::new();
        command::build_release_stream(&mut buf, "cam1").unwrap();
        conn.handle_command(buf.as_slice()).unwrap();

        assert!(
            routes.lock().unwrap().get(&key).is_none(),
            "releaseStream must force-clear a stale claim once the host authorizes it, so a \
             reconnecting encoder can republish"
        );
    }

    #[test]
    fn displaced_publisher_loses_the_publish_role_and_is_reaped_by_the_setup_timer() {
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};

        let routes = Arc::new(Mutex::new(HashMap::new()));
        PublishRouteRegistry::new(Arc::clone(&routes)).claim(9, "live", "cam1");

        let mut conn = Conn::new();
        conn.conn_id = 9;
        conn.app = "live".to_string();
        conn.publish_routes = Some(PublishRouteRegistry::new(Arc::clone(&routes)));
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.current_stream.as_mut().unwrap().is_publishing = true;
        conn.claimed_publish_route = Some("cam1".to_string());
        conn.relay_enabled = true;
        conn.media_bytes_received = 4096;
        conn.injected_media_bytes = 8192;
        conn.injected_media_bytes_total = 8192;

        conn.detach_lost_publish_route();

        assert!(!conn.relay_enabled);
        assert!(
            !conn.current_stream.as_ref().unwrap().is_publishing,
            "a displaced publisher must not keep the publish role"
        );
        assert!(!conn.session_setup_timed_out());
        conn.set_session_setup_started_for_test(
            Instant::now() - (RTMP_SESSION_SETUP_TIMEOUT + Duration::from_secs(1)),
        );
        assert!(
            conn.session_setup_timed_out(),
            "a displaced publisher that keeps sending must still be reaped"
        );
    }

    #[test]
    fn release_stream_without_a_callback_does_not_evict_another_connections_live_claim() {
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};

        let routes = Arc::new(Mutex::new(HashMap::new()));
        let key = ("live".to_string(), "cam1".to_string());
        PublishRouteRegistry::new(Arc::clone(&routes)).claim(7, "live", "cam1");

        let mut conn = Conn::new();
        conn.conn_id = 9;
        conn.app = "live".to_string();
        conn.publish_routes = Some(PublishRouteRegistry::new(Arc::clone(&routes)));
        // No on_release_stream_cb set -- must be a safe no-op by default.

        let mut buf = Buffer::new();
        command::build_release_stream(&mut buf, "cam1").unwrap();
        conn.handle_command(buf.as_slice()).unwrap();

        assert_eq!(
            routes.lock().unwrap().get(&key),
            Some(&7),
            "releaseStream must not evict another connection's active claim unless the host \
             explicitly authorizes it -- otherwise any peer could hijack another stream by name"
        );
    }

    #[test]
    fn release_stream_callback_denial_does_not_evict() {
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};

        fn deny_release_stream(_conn_id: u64, _app: &str, _stream_name: &str) -> bool {
            false
        }

        let routes = Arc::new(Mutex::new(HashMap::new()));
        let key = ("live".to_string(), "cam1".to_string());
        PublishRouteRegistry::new(Arc::clone(&routes)).claim(7, "live", "cam1");

        let mut conn = Conn::new();
        conn.conn_id = 9;
        conn.app = "live".to_string();
        conn.publish_routes = Some(PublishRouteRegistry::new(Arc::clone(&routes)));
        conn.on_release_stream_cb = Some(deny_release_stream);

        let mut buf = Buffer::new();
        command::build_release_stream(&mut buf, "cam1").unwrap();
        conn.handle_command(buf.as_slice()).unwrap();

        assert_eq!(routes.lock().unwrap().get(&key), Some(&7));
    }

    #[test]
    fn release_stream_on_an_unclaimed_route_is_a_no_op() {
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};

        let routes = Arc::new(Mutex::new(HashMap::new()));

        let mut conn = Conn::new();
        conn.conn_id = 9;
        conn.app = "live".to_string();
        conn.publish_routes = Some(PublishRouteRegistry::new(Arc::clone(&routes)));

        let mut buf = Buffer::new();
        command::build_release_stream(&mut buf, "cam1").unwrap();
        assert!(conn.handle_command(buf.as_slice()).is_ok());
    }

    #[test]
    fn inject_relay_frame_keeps_prior_claim_when_a_later_frame_is_rejected() {
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};

        let routes = Arc::new(Mutex::new(HashMap::new()));
        let registry = PublishRouteRegistry::new(Arc::clone(&routes));
        let key = ("live".to_string(), "cam".to_string());

        let mut conn = Conn::new();
        conn.conn_id = 7;
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream {
            name: "cam".to_string(),
            ..Stream::new(1)
        }));
        conn.publish_routes = Some(registry);

        conn.inject_relay_frame(FrameType::Video, 0, &[0x17, 0x01, 0xAA])
            .unwrap();
        assert_eq!(routes.lock().unwrap().get(&key), Some(&7));

        // Starve the budget so the next frame is rejected.
        conn.max_pending_relay_bytes = 0;
        assert!(
            conn.inject_relay_frame(FrameType::Video, 0, &[0x17, 0x01, 0xAA])
                .is_err()
        );

        // The connection already legitimately owned this route from the
        // first successful inject; a later rejected frame must not evict it.
        assert_eq!(
            routes.lock().unwrap().get(&key),
            Some(&7),
            "an already-owned route must survive a subsequent rejected frame"
        );
    }

    #[test]
    fn inject_relay_frame_restores_prior_claim_when_route_switch_queueing_fails() {
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};

        let routes = Arc::new(Mutex::new(HashMap::new()));
        let registry = PublishRouteRegistry::new(Arc::clone(&routes));
        let key_a = ("live".to_string(), "A".to_string());
        let key_b = ("live".to_string(), "B".to_string());

        let mut conn = Conn::new();
        conn.conn_id = 7;
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream {
            name: "A".to_string(),
            ..Stream::new(1)
        }));
        conn.publish_routes = Some(registry);

        conn.inject_relay_frame(FrameType::Video, 0, &[0x17, 0x01, 0xAA])
            .unwrap();
        assert_eq!(routes.lock().unwrap().get(&key_a), Some(&7));
        assert!(conn.pending_cache_evictions.is_empty());

        // Switch the public relay key, then reject the inject by exhausting
        // the pending budget. Claim/eviction for B must roll back to A.
        conn.relay_key = "B".to_string();
        conn.max_pending_relay_bytes = 0;
        assert!(
            conn.inject_relay_frame(FrameType::Video, 0, &[0x17, 0x01, 0xBB])
                .is_err()
        );
        assert_eq!(
            routes.lock().unwrap().get(&key_a),
            Some(&7),
            "failed route-switch inject must restore the previous claim"
        );
        assert!(
            routes.lock().unwrap().get(&key_b).is_none(),
            "rejected switch must not leave the new route claimed"
        );
        assert!(
            conn.pending_cache_evictions.is_empty(),
            "failed switch must not queue eviction of the restored route"
        );
        assert_eq!(conn.claimed_publish_route.as_deref(), Some("A"));
    }

    #[test]
    fn multitrack_on_frame_cb_scratch_retains_last_track_payload() {
        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        if let Some(s) = conn.current_stream.as_mut() {
            s.is_publishing = true;
        }
        conn.on_frame_cb = Some(|_| {});

        let payload = vec![
            0x86, 0x10, b'a', b'v', b'c', b'1', 0x00, 0x00, 0x00, 0x03, 0xAA, 0xBB, 0xCC, 0x01,
            0x00, 0x00, 0x02, 0xDD, 0xEE,
        ];
        conn.handle_media_frame(1, FrameType::Video, 0, &payload, None)
            .unwrap();

        assert_eq!(conn.frame_cb_scratch.as_slice(), &[0xDD, 0xEE]);
    }

    #[test]
    fn modex_is_normalized_for_callbacks_and_cache_but_relayed_opaque() {
        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.negotiated_caps.has_caps_ex = true;
        conn.negotiated_caps.caps_ex_mask = CAPS_EX_MASK_MODEX;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn.current_stream.as_mut().unwrap().is_publishing = true;
        conn.on_frame_cb = Some(|_| {});

        let payload = vec![
            0x97, 0x02, 0, 1, 2, 0x01, b'a', b'v', b'c', b'1', 0, 0, 0, 0xAA,
        ];
        conn.handle_media_frame(1, FrameType::Video, 0, &payload, None)
            .unwrap();

        assert_eq!(conn.pending_relay[0].payload, payload);
        assert_eq!(
            conn.pending_relay[0].cache_payload(),
            &[0x91, b'a', b'v', b'c', b'1', 0, 0, 0, 0xAA]
        );
        assert_eq!(
            conn.frame_cb_scratch,
            vec![0x91, b'a', b'v', b'c', b'1', 0, 0, 0, 0xAA]
        );
    }

    #[test]
    fn on_frame_cb_scratch_retains_payload_after_delivery() {
        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        if let Some(s) = conn.current_stream.as_mut() {
            s.is_publishing = true;
        }
        conn.on_frame_cb = Some(|_| {});

        let payload = vec![0x17, 0x42];
        conn.handle_media_frame(1, FrameType::Video, 0, &payload, None)
            .unwrap();
        assert_eq!(conn.frame_cb_scratch.as_slice(), payload.as_slice());
    }

    fn flv_subtag(tag_type: u8, timestamp: u32, data: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        v.push(tag_type);
        let len = data.len() as u32;
        v.extend_from_slice(&[(len >> 16) as u8, (len >> 8) as u8, len as u8]);
        v.extend_from_slice(&[
            (timestamp >> 16) as u8,
            (timestamp >> 8) as u8,
            timestamp as u8,
            (timestamp >> 24) as u8,
        ]);
        v.extend_from_slice(&[0, 0, 0]); // stream id (always 0 on the wire)
        v.extend_from_slice(data);
        let prev_tag_size = (11 + data.len()) as u32;
        v.extend_from_slice(&prev_tag_size.to_be_bytes());
        v
    }

    #[test]
    fn aggregate_audio_silence_subtag_is_accepted_and_relayed() {
        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        if let Some(s) = conn.current_stream.as_mut() {
            s.is_publishing = true;
        }

        // The RTMP audio-silence message is a zero-length audio payload. An
        // aggregate that carries it between normal sub-tags must not be
        // rejected as malformed (which used to close the publisher session).
        let mut aggregate = Vec::new();
        aggregate.extend(flv_subtag(0x08, 0, &[]));
        aggregate.extend(flv_subtag(0x08, 40, &[0xAF, 0x01, 0x21]));

        conn.handle_aggregate_for_test(1, 1000, &aggregate).unwrap();

        assert_eq!(conn.pending_relay.len(), 2);
        assert_eq!(conn.pending_relay[0].frame_type, FrameType::Audio);
        assert!(conn.pending_relay[0].payload.is_empty());
        assert_eq!(conn.pending_relay[1].timestamp, 1040);
        assert_eq!(conn.pending_relay[1].payload, vec![0xAF, 0x01, 0x21]);
        assert_eq!(conn.media_frames_received, 2);
    }

    #[test]
    fn aggregate_audio_silence_counts_as_publisher_activity() {
        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        if let Some(s) = conn.current_stream.as_mut() {
            s.is_publishing = true;
        }

        // A zero-length audio sub-tag carries no bytes but is valid media. It
        // must refresh publisher liveness, or the 2 s squat timer closes an
        // audio-only publisher that is sending silence.
        conn.handle_aggregate_for_test(1, 1000, &flv_subtag(0x08, 0, &[]))
            .unwrap();

        assert_eq!(conn.media_bytes_received, 0);
        assert_eq!(conn.media_frames_received, 1);
        assert!(conn.received_media_in_current_epoch());
        assert!(!conn.publish_media_squat_expired());
    }

    #[test]
    fn aggregate_message_unpacks_audio_and_video_subtags_into_relay() {
        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        if let Some(s) = conn.current_stream.as_mut() {
            s.is_publishing = true;
        }

        let audio_payload = vec![0xAF, 0x01, 0x11, 0x22];
        let video_payload = vec![0x17, 0x01, 0x00, 0x00, 0x00, 0xAA];
        let mut aggregate = Vec::new();
        aggregate.extend(flv_subtag(0x08, 100, &audio_payload));
        aggregate.extend(flv_subtag(0x09, 140, &video_payload));

        conn.handle_aggregate_for_test(1, 1000, &aggregate).unwrap();

        assert_eq!(conn.pending_relay.len(), 2);
        assert_eq!(conn.pending_relay[0].frame_type, FrameType::Audio);
        assert_eq!(conn.pending_relay[0].timestamp, 1000);
        assert_eq!(conn.pending_relay[0].payload, audio_payload);
        assert_eq!(conn.pending_relay[1].frame_type, FrameType::Video);
        // Second sub-tag's ts (140) is 40 past the first sub-tag's ts (100),
        // so its relayed timestamp is the aggregate's own timestamp (1000) + 40.
        assert_eq!(conn.pending_relay[1].timestamp, 1040);
        assert_eq!(conn.pending_relay[1].payload, video_payload);
    }

    #[test]
    fn multitrack_subtracks_do_not_consume_message_budget() {
        use std::sync::{LazyLock, Mutex};

        static CALLBACKS: LazyLock<Mutex<usize>> = LazyLock::new(|| Mutex::new(0));

        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        if let Some(s) = conn.current_stream.as_mut() {
            s.is_publishing = true;
        }
        conn.max_pending_relay_bytes = usize::MAX;
        *CALLBACKS.lock().unwrap() = 0;
        conn.on_frame_cb = Some(|_| {
            *CALLBACKS.lock().unwrap() += 1;
        });

        let mut payload = vec![0x86, 0x10, b'a', b'v', b'c', b'1'];
        for id in 0..8u8 {
            payload.push(id);
            payload.extend_from_slice(&[0x00, 0x00, 0x01]);
            payload.push(0xAA);
        }

        // `handle_message()` charges one unit for the outer RTMP message; its
        // sub-tracks are not charged, so a wide container cannot exhaust the
        // per-recv budget.
        let mut messages_budget = 2;
        conn.handle_media_frame(1, FrameType::Video, 0, &payload, Some(&mut messages_budget))
            .unwrap();

        assert_eq!(messages_budget, 2);
        assert_eq!(*CALLBACKS.lock().unwrap(), 8);
    }

    #[test]
    fn multitrack_on_media_cb_authorization_leaves_message_budget_untouched() {
        use std::sync::{LazyLock, Mutex};

        static CALLBACKS: LazyLock<Mutex<usize>> = LazyLock::new(|| Mutex::new(0));

        fn allow_all(_: u64, _: FrameType, _: Option<&str>) -> bool {
            *CALLBACKS.lock().unwrap() += 1;
            true
        }

        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        if let Some(s) = conn.current_stream.as_mut() {
            s.is_publishing = true;
        }
        conn.on_media_cb = Some(allow_all);
        *CALLBACKS.lock().unwrap() = 0;

        let mut payload = vec![0x86, 0x10, b'a', b'v', b'c', b'1'];
        for id in 0..8u8 {
            payload.push(id);
            payload.extend_from_slice(&[0x00, 0x00, 0x01]);
            payload.push(0xAA);
        }

        let mut messages_budget = 2;
        assert_eq!(
            conn.handle_media_frame(1, FrameType::Video, 0, &payload, Some(&mut messages_budget)),
            Ok(())
        );

        // Authorization completes for every track and never touches the
        // per-recv message budget (the outer message is charged once), so a
        // wide container cannot abort the connection.
        assert_eq!(messages_budget, 2);
        assert_eq!(*CALLBACKS.lock().unwrap(), 8);
    }

    #[test]
    fn wide_multitrack_container_never_fails_the_connection_on_budget() {
        use std::sync::{LazyLock, Mutex};

        static CALLBACKS: LazyLock<Mutex<usize>> = LazyLock::new(|| Mutex::new(0));

        fn allow_all(_: u64, _: FrameType, _: Option<&str>) -> bool {
            *CALLBACKS.lock().unwrap() += 1;
            true
        }

        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        if let Some(s) = conn.current_stream.as_mut() {
            s.is_publishing = true;
        }
        conn.on_media_cb = Some(allow_all);
        *CALLBACKS.lock().unwrap() = 0;

        // One valid container with 300 tracks (well under the 4096
        // MAX_MULTITRACK_SUBTRACKS cap, but more track charges than a fresh
        // per-recv MAX_MESSAGES_PER_RECV budget) exhausts that budget on its
        // own.
        let tracks = 300u16;
        let mut payload = vec![0x86, 0x10, b'a', b'v', b'c', b'1'];
        for id in 0..tracks {
            payload.push((id & 0xFF) as u8);
            payload.extend_from_slice(&[0x00, 0x00, 0x01]);
            payload.push(0xAA);
        }

        let mut messages_budget = MAX_MESSAGES_PER_RECV;
        assert_eq!(
            conn.handle_media_frame(1, FrameType::Video, 0, &payload, Some(&mut messages_budget)),
            Ok(())
        );
        assert_eq!(messages_budget, MAX_MESSAGES_PER_RECV);
        assert_eq!(*CALLBACKS.lock().unwrap(), tracks as usize);
        // The frame's track work is charged against the separate per-recv
        // bound, not the message budget.
        assert_eq!(
            conn.recv_track_budget,
            MAX_TRACKS_PER_RECV - tracks as usize
        );
    }

    #[test]
    fn read_messages_rearms_the_track_budget_for_a_direct_host_call() {
        // An embedding host may drive the state machine through this public
        // method instead of `recv`. A depleted budget must start a new batch
        // rather than stopping inbound processing permanently.
        let mut conn = Conn::new();
        conn.recv_track_budget = 0;
        conn.budget_exhausted = true;
        let mut budget = MAX_MESSAGES_PER_RECV;
        let _ = conn.read_messages(&mut budget);
        assert_eq!(conn.recv_track_budget, MAX_TRACKS_PER_RECV);
        assert!(!conn.budget_exhausted);
        assert!(
            !conn.has_buffered_messages(),
            "a direct batch must not leave the buffered-work flag set"
        );
    }

    #[test]
    fn multitrack_dispatch_without_an_auth_callback_charges_the_track_budget() {
        // `on_media_cb` is the authorization hook, so without it the auth
        // pass charges one unit per message. `on_frame_cb` still visits every
        // track; the dispatch pass must charge that work too, or one 4 MiB
        // aggregate runs >1e6 track callbacks inside a single recv batch.
        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        if let Some(s) = conn.current_stream.as_mut() {
            s.is_publishing = true;
        }
        conn.on_frame_cb = Some(|_| {});

        let tracks = 300u16;
        let mut payload = vec![0x86, 0x10, b'a', b'v', b'c', b'1'];
        for id in 0..tracks {
            payload.push((id & 0xFF) as u8);
            payload.extend_from_slice(&[0x00, 0x00, 0x01]);
            payload.push(0xAA);
        }

        let mut messages_budget = MAX_MESSAGES_PER_RECV;
        assert_eq!(
            conn.handle_media_frame(1, FrameType::Video, 0, &payload, Some(&mut messages_budget)),
            Ok(())
        );
        assert_eq!(messages_budget, MAX_MESSAGES_PER_RECV);
        assert_eq!(
            conn.recv_track_budget,
            MAX_TRACKS_PER_RECV - tracks as usize
        );
    }

    #[test]
    fn publish_rename_rejects_when_pending_cache_evictions_cap_reached() {
        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream::new(1)));
        if let Some(s) = conn.current_stream.as_mut() {
            s.is_publishing = true;
            s.name = "route-a".to_string();
        }
        conn.claimed_publish_route = Some("route-a".to_string());
        conn.pending_cache_evictions = (0..MAX_PENDING_CACHE_EVICTIONS)
            .map(|i| ("live".to_string(), format!("stale-{i}")))
            .collect();

        let mut buf = Buffer::with_capacity(256);
        command::build_publish(&mut buf, "route-b", "live").unwrap();
        conn.handle_command(buf.as_slice()).unwrap();
        assert_eq!(
            conn.pending_cache_evictions.len(),
            MAX_PENDING_CACHE_EVICTIONS
        );
        assert_eq!(conn.claimed_publish_route.as_deref(), Some("route-a"));
    }

    #[test]
    fn abandoned_relay_route_markers_keep_the_newest_at_capacity() {
        let mut conn = Conn::new();
        for i in 0..MAX_PENDING_CACHE_EVICTIONS {
            conn.note_abandoned_relay_route("live".to_string(), format!("old-{i}"));
        }
        conn.note_abandoned_relay_route("live".to_string(), "newest".to_string());

        assert_eq!(
            conn.abandoned_relay_routes.len(),
            MAX_PENDING_CACHE_EVICTIONS,
            "the marker set must stay bounded"
        );
        assert!(
            conn.relay_route_abandoned("live", "newest"),
            "the most recent abandonment must survive a full marker set"
        );
        assert!(
            !conn.relay_route_abandoned("live", "old-0"),
            "the oldest marker must be the one evicted"
        );
        assert!(conn.relay_route_abandoned("live", "old-1"));

        // Re-noting a route already marked must move it to the newest slot
        // instead of growing the set or leaving a duplicate behind.
        conn.note_abandoned_relay_route("live".to_string(), "old-1".to_string());
        assert_eq!(
            conn.abandoned_relay_routes.len(),
            MAX_PENDING_CACHE_EVICTIONS
        );
        assert_eq!(
            conn.abandoned_relay_routes
                .back()
                .map(|(_, route)| route.as_str()),
            Some("old-1")
        );
    }

    #[test]
    fn cache_eviction_at_capacity_evicts_the_oldest_queued_key() {
        let mut conn = Conn::new();
        conn.pending_cache_evictions = (0..MAX_PENDING_CACHE_EVICTIONS)
            .map(|i| ("live".to_string(), format!("stale-{i}")))
            .collect();

        conn.try_push_pending_cache_eviction("live".to_string(), "final".to_string());

        assert_eq!(
            conn.pending_cache_evictions.len(),
            MAX_PENDING_CACHE_EVICTIONS,
            "the eviction queue must stay bounded"
        );
        assert_eq!(
            conn.pending_cache_evictions
                .last()
                .map(|(_, route)| route.as_str()),
            Some("final"),
            "the newest eviction must always be queued"
        );
        assert!(
            conn.relay_route_abandoned("live", "stale-0"),
            "the displaced oldest eviction must be marked abandoned"
        );
        assert!(!conn.relay_route_abandoned("live", "final"));
    }

    #[test]
    fn aggregate_dispatches_every_subtag_within_one_message_budget() {
        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        if let Some(s) = conn.current_stream.as_mut() {
            s.is_publishing = true;
        }
        conn.max_pending_relay_bytes = usize::MAX;

        let audio_payload = vec![0xAF, 0x01];
        let mut aggregate = Vec::new();
        for i in 0..300 {
            aggregate.extend(flv_subtag(0x08, i, &audio_payload));
        }
        let msg = ChunkMessage {
            csid: 6,
            fmt: 0,
            timestamp: 0,
            msg_length: aggregate.len() as u32,
            msg_type_id: msg_dispatch::RTMP_MSG_AGGREGATE,
            msg_stream_id: 1,
            is_complete: true,
        };

        let mut messages_budget = MAX_MESSAGES_PER_RECV;
        conn.handle_message(&msg, &aggregate, &mut messages_budget)
            .unwrap();

        assert_eq!(
            conn.pending_relay.len(),
            300,
            "an aggregate wider than the per-recv message budget must not lose its tail"
        );
        assert_eq!(
            messages_budget,
            MAX_MESSAGES_PER_RECV - 1,
            "the aggregate itself is charged once, not once per sub-tag"
        );
    }

    #[test]
    fn aggregate_unknown_subtags_are_skipped_without_budget_charge() {
        let mut conn = Conn::new();
        let filler = [0x00];
        let mut aggregate = Vec::new();
        for i in 0..10 {
            aggregate.extend(flv_subtag(0x01, i, &filler));
        }
        let msg = ChunkMessage {
            csid: 6,
            fmt: 0,
            timestamp: 0,
            msg_length: aggregate.len() as u32,
            msg_type_id: msg_dispatch::RTMP_MSG_AGGREGATE,
            msg_stream_id: 1,
            is_complete: true,
        };

        let mut messages_budget = 3;
        conn.handle_message(&msg, &aggregate, &mut messages_budget)
            .unwrap();

        assert_eq!(messages_budget, 2);
        assert!(conn.pending_relay.is_empty());
    }

    #[test]
    fn aggregate_tail_is_kept_when_the_relay_queue_is_full() {
        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        if let Some(s) = conn.current_stream.as_mut() {
            s.is_publishing = true;
        }
        conn.max_pending_relay_bytes = usize::MAX;

        let audio_payload = vec![0xAF, 0x01];
        let mut aggregate = Vec::new();
        for i in 0..(MAX_PENDING_RELAY_FRAMES + 76) {
            aggregate.extend(flv_subtag(0x08, i as u32, &audio_payload));
        }
        let msg = ChunkMessage {
            csid: 6,
            fmt: 0,
            timestamp: 0,
            msg_length: aggregate.len() as u32,
            msg_type_id: msg_dispatch::RTMP_MSG_AGGREGATE,
            msg_stream_id: 1,
            is_complete: true,
        };

        let mut messages_budget = MAX_MESSAGES_PER_RECV;
        conn.handle_message(&msg, &aggregate, &mut messages_budget)
            .unwrap();

        assert_eq!(conn.pending_relay.len(), MAX_PENDING_RELAY_FRAMES);
        assert!(conn.pending_aggregate.is_some());

        conn.pending_relay.clear();
        conn.resume_pending_aggregate().unwrap();

        assert_eq!(conn.pending_relay.len(), 76);
        assert!(conn.pending_aggregate.is_none());
    }

    #[test]
    fn aggregate_tail_is_kept_when_the_relay_byte_budget_is_full() {
        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream::new(1)));
        if let Some(s) = conn.current_stream.as_mut() {
            s.is_publishing = true;
            s.name = "cam".to_string();
        }
        conn.max_pending_relay_bytes = 2500;

        let audio_payload = vec![0xAF, 0x01];
        let mut aggregate = Vec::new();
        for i in 0..300 {
            aggregate.extend(flv_subtag(0x08, i as u32, &audio_payload));
        }
        let msg = ChunkMessage {
            csid: 6,
            fmt: 0,
            timestamp: 0,
            msg_length: aggregate.len() as u32,
            msg_type_id: msg_dispatch::RTMP_MSG_AGGREGATE,
            msg_stream_id: 1,
            is_complete: true,
        };

        let mut messages_budget = MAX_MESSAGES_PER_RECV;
        conn.handle_message(&msg, &aggregate, &mut messages_budget)
            .unwrap();

        assert!(
            conn.pending_aggregate.is_some(),
            "the next frame must be deferred before queue_relay_frame rejects it"
        );
        assert!(conn.pending_relay.len() < 300);
    }

    #[test]
    fn empty_recv_resumes_a_pending_aggregate() {
        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.state = ConnState::Publishing;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        if let Some(s) = conn.current_stream.as_mut() {
            s.is_publishing = true;
        }
        conn.max_pending_relay_bytes = usize::MAX;

        let audio_payload = vec![0xAF, 0x01];
        let mut aggregate = Vec::new();
        for i in 0..(MAX_PENDING_RELAY_FRAMES + 76) {
            aggregate.extend(flv_subtag(0x08, i as u32, &audio_payload));
        }
        let msg = ChunkMessage {
            csid: 6,
            fmt: 0,
            timestamp: 0,
            msg_length: aggregate.len() as u32,
            msg_type_id: msg_dispatch::RTMP_MSG_AGGREGATE,
            msg_stream_id: 1,
            is_complete: true,
        };
        let mut messages_budget = MAX_MESSAGES_PER_RECV;
        conn.handle_message(&msg, &aggregate, &mut messages_budget)
            .unwrap();
        assert!(conn.pending_aggregate.is_some());

        // The host drained the relay queue: an empty recv must resume the
        // tail, because no more bytes are coming from the publisher.
        conn.pending_relay.clear();
        assert!(conn.has_buffered_messages());
        conn.recv(&[]).unwrap();

        assert_eq!(conn.pending_relay.len(), 76);
        assert!(conn.pending_aggregate.is_none());
    }

    fn pending_audio_aggregate(payload_len: usize) -> PendingAggregate {
        PendingAggregate {
            msg_stream_id: 1,
            base_timestamp: 0,
            remaining: flv_subtag(0x08, 0, &vec![0xAF; payload_len]),
            have_base: false,
            sub_base_ts: 0,
            subtags: 0,
        }
    }

    fn queued_relay_frame(payload_len: usize) -> RelayFrame {
        RelayFrame {
            frame_type: FrameType::Audio,
            timestamp: 0,
            payload: vec![0; payload_len],
            cache_payload: None,
            app: String::new(),
            stream_name: String::new(),
            publisher_conn_id: 1,
        }
    }

    #[test]
    fn a_pending_aggregate_reports_work_when_only_the_track_budget_blocked() {
        let mut conn = Conn::new();
        conn.pending_aggregate = Some(pending_audio_aggregate(100));
        conn.max_pending_relay_bytes = usize::MAX;
        // `recv` re-arms the track budget, so this is resumable work.
        conn.recv_track_budget = 0;

        assert!(conn.has_buffered_messages());
    }

    #[test]
    fn a_pending_aggregate_reports_no_work_when_the_byte_cap_blocks_the_next_sub_tag() {
        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.pending_aggregate = Some(pending_audio_aggregate(100));
        conn.pending_relay.push(queued_relay_frame(1000));

        // Size the cap so the queued frame fits but the next sub-tag does not:
        // a partly filled budget, not a full queue.
        let used = conn.pending_relay_bytes();
        let next_retained = 100 * 2 + conn.app.len() + conn.relay_route_key_str().len() + 32;
        conn.max_pending_relay_bytes = used + next_retained - 1;

        assert!(!conn.relay_full(), "the queue itself is not full");
        assert!(!conn.has_buffered_messages());

        conn.max_pending_relay_bytes = used + next_retained;
        assert!(conn.has_buffered_messages());
    }

    #[test]
    fn a_pending_aggregate_reports_work_only_while_the_relay_queue_has_room() {
        let mut conn = Conn::new();
        conn.budget_exhausted = true;
        assert!(conn.has_buffered_messages());

        conn.budget_exhausted = false;
        conn.pending_aggregate = Some(pending_audio_aggregate(0));
        assert!(conn.has_buffered_messages());

        // No relay budget left: another pass would stop without progress.
        conn.max_pending_relay_bytes = 0;
        assert!(!conn.has_buffered_messages());
    }

    #[test]
    fn aggregate_non_media_subtags_consume_the_track_budget() {
        let mut conn = Conn::new();
        conn.recv_track_budget = 3;
        let filler = [0x00];
        let mut aggregate = Vec::new();
        for i in 0..10 {
            aggregate.extend(flv_subtag(0x01, i, &filler));
        }

        conn.handle_aggregate_for_test(1, 0, &aggregate).unwrap();

        assert_eq!(conn.recv_track_budget, 0);
        assert!(conn.pending_aggregate.is_some());
    }

    #[test]
    fn aggregate_rejects_zero_size_non_audio_subtags() {
        // Zero-length audio is the RTMP silence message (accepted and covered
        // by aggregate_audio_silence_subtag_is_accepted_and_relayed). Other
        // empty sub-tags are not valid messages.
        for tag_type in [0x09u8, 0x01] {
            let mut conn = Conn::new();
            let aggregate = flv_subtag(tag_type, 0, &[]);

            assert_eq!(
                conn.handle_aggregate_for_test(1, 0, &aggregate),
                Err(ErrorCode::Protocol)
            );
        }
    }

    #[test]
    fn aggregate_message_rejects_subtag_size_overrunning_payload() {
        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        if let Some(s) = conn.current_stream.as_mut() {
            s.is_publishing = true;
        }

        // Claims a data_size far larger than the bytes actually present.
        let mut aggregate = vec![0x08, 0xFF, 0xFF, 0xFF];
        aggregate.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0]);
        aggregate.extend_from_slice(b"short");

        assert_eq!(
            conn.handle_aggregate_for_test(1, 0, &aggregate),
            Err(ErrorCode::Protocol)
        );
    }

    #[test]
    fn aggregate_dispatch_reaches_handle_aggregate_via_handle_message() {
        let mut conn = Conn::new();
        conn.relay_enabled = true;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        if let Some(s) = conn.current_stream.as_mut() {
            s.is_publishing = true;
        }

        let video_payload = vec![0x17, 0x01, 0x00, 0x00, 0x00, 0xBB];
        let aggregate = flv_subtag(0x09, 0, &video_payload);
        let msg = ChunkMessage {
            csid: 6,
            fmt: 0,
            timestamp: 500,
            msg_length: aggregate.len() as u32,
            msg_type_id: msg_dispatch::RTMP_MSG_AGGREGATE,
            msg_stream_id: 1,
            is_complete: true,
        };

        conn.handle_message_for_test(&msg, &aggregate).unwrap();

        assert_eq!(conn.pending_relay.len(), 1);
        assert_eq!(conn.pending_relay[0].frame_type, FrameType::Video);
        assert_eq!(conn.pending_relay[0].timestamp, 500);
        assert_eq!(conn.pending_relay[0].payload, video_payload);
    }

    #[test]
    fn amf3_shared_object_dispatch_reaches_callback() {
        use crate::message::shared_object::{SharedObjectEvent, SharedObjectEventType};
        use std::sync::{LazyLock, Mutex};

        static SEEN: LazyLock<Mutex<Option<(u64, String, usize)>>> =
            LazyLock::new(|| Mutex::new(None));

        fn record_so(conn_id: u64, so: &SharedObjectMessage) {
            *SEEN.lock().unwrap() = Some((conn_id, so.name.clone(), so.events.len()));
        }

        *SEEN.lock().unwrap() = None;
        let mut conn = Conn::new();
        conn.conn_id = 42;
        conn.state = ConnState::AppConnected;
        conn.on_shared_object_cb = Some(record_so);

        let so = SharedObjectMessage {
            name: "chat".to_string(),
            version: 1,
            flags: 0,
            events: vec![SharedObjectEvent {
                event_type: SharedObjectEventType::Use,
                data: Vec::new(),
            }],
        };
        let mut amf_buf = Buffer::with_capacity(64);
        shared_object::write(&so, &mut amf_buf).unwrap();
        let mut payload = vec![0x00];
        payload.extend_from_slice(amf_buf.as_slice());

        let msg = ChunkMessage {
            csid: 3,
            fmt: 0,
            timestamp: 0,
            msg_length: payload.len() as u32,
            msg_type_id: msg_dispatch::RTMP_MSG_AMF3_SHARED_OBJECT,
            msg_stream_id: 0,
            is_complete: true,
        };
        conn.handle_message_for_test(&msg, &payload).unwrap();

        assert_eq!(
            *SEEN.lock().unwrap(),
            Some((42, "chat".to_string(), 1)),
            "on_shared_object_cb must fire with the parsed envelope"
        );
    }

    #[test]
    fn amf3_shared_object_dropped_when_publish_auth_configured_without_so_auth() {
        use crate::message::shared_object::{SharedObjectEvent, SharedObjectEventType};
        use std::sync::{LazyLock, Mutex};

        static SEEN: LazyLock<Mutex<bool>> = LazyLock::new(|| Mutex::new(false));

        fn record_so(_conn_id: u64, _so: &SharedObjectMessage) {
            *SEEN.lock().unwrap() = true;
        }

        *SEEN.lock().unwrap() = false;
        let mut conn = Conn::new();
        conn.conn_id = 42;
        conn.state = ConnState::AppConnected;
        conn.on_publish_cb = Some(|_, _, _| true);
        conn.on_shared_object_cb = Some(record_so);

        let so = SharedObjectMessage {
            name: "chat".to_string(),
            version: 1,
            flags: 0,
            events: vec![SharedObjectEvent {
                event_type: SharedObjectEventType::Change,
                data: b"evil".to_vec(),
            }],
        };
        let mut amf_buf = Buffer::with_capacity(64);
        shared_object::write(&so, &mut amf_buf).unwrap();
        let mut payload = vec![0x00];
        payload.extend_from_slice(amf_buf.as_slice());
        let msg = ChunkMessage {
            csid: 3,
            fmt: 0,
            timestamp: 0,
            msg_length: payload.len() as u32,
            msg_type_id: msg_dispatch::RTMP_MSG_AMF3_SHARED_OBJECT,
            msg_stream_id: 0,
            is_complete: true,
        };
        conn.handle_message_for_test(&msg, &payload).unwrap();
        assert!(
            !*SEEN.lock().unwrap(),
            "shared objects must not bypass publish/play auth hooks"
        );
    }

    #[test]
    fn amf3_shared_object_dropped_when_only_on_media_cb_configured() {
        use crate::message::shared_object::{SharedObjectEvent, SharedObjectEventType};
        use std::sync::{LazyLock, Mutex};

        static SEEN: LazyLock<Mutex<bool>> = LazyLock::new(|| Mutex::new(false));

        fn record_so(_conn_id: u64, _so: &SharedObjectMessage) {
            *SEEN.lock().unwrap() = true;
        }

        *SEEN.lock().unwrap() = false;
        let mut conn = Conn::new();
        conn.conn_id = 42;
        conn.state = ConnState::AppConnected;
        conn.on_media_cb = Some(|_, _, _| true);
        conn.on_shared_object_cb = Some(record_so);

        let so = SharedObjectMessage {
            name: "chat".to_string(),
            version: 1,
            flags: 0,
            events: vec![SharedObjectEvent {
                event_type: SharedObjectEventType::Change,
                data: b"evil".to_vec(),
            }],
        };
        let mut amf_buf = Buffer::with_capacity(64);
        shared_object::write(&so, &mut amf_buf).unwrap();
        let mut payload = vec![0x00];
        payload.extend_from_slice(amf_buf.as_slice());
        let msg = ChunkMessage {
            csid: 3,
            fmt: 0,
            timestamp: 0,
            msg_length: payload.len() as u32,
            msg_type_id: msg_dispatch::RTMP_MSG_AMF3_SHARED_OBJECT,
            msg_stream_id: 0,
            is_complete: true,
        };
        conn.handle_message_for_test(&msg, &payload).unwrap();
        assert!(
            !*SEEN.lock().unwrap(),
            "shared objects must not bypass media-only auth configuration"
        );
    }

    #[test]
    fn amf3_shared_object_dropped_when_only_on_frame_cb_configured() {
        use crate::message::shared_object::{SharedObjectEvent, SharedObjectEventType};
        use std::sync::{LazyLock, Mutex};

        static SEEN: LazyLock<Mutex<bool>> = LazyLock::new(|| Mutex::new(false));

        fn record_so(_conn_id: u64, _so: &SharedObjectMessage) {
            *SEEN.lock().unwrap() = true;
        }

        *SEEN.lock().unwrap() = false;
        let mut conn = Conn::new();
        conn.conn_id = 42;
        conn.state = ConnState::AppConnected;
        conn.on_frame_cb = Some(|_| {});
        conn.on_shared_object_cb = Some(record_so);

        let so = SharedObjectMessage {
            name: "chat".to_string(),
            version: 1,
            flags: 0,
            events: vec![SharedObjectEvent {
                event_type: SharedObjectEventType::Change,
                data: b"evil".to_vec(),
            }],
        };
        let mut amf_buf = Buffer::with_capacity(64);
        shared_object::write(&so, &mut amf_buf).unwrap();
        let mut payload = vec![0x00];
        payload.extend_from_slice(amf_buf.as_slice());
        let msg = ChunkMessage {
            csid: 3,
            fmt: 0,
            timestamp: 0,
            msg_length: payload.len() as u32,
            msg_type_id: msg_dispatch::RTMP_MSG_AMF3_SHARED_OBJECT,
            msg_stream_id: 0,
            is_complete: true,
        };
        conn.handle_message_for_test(&msg, &payload).unwrap();
        assert!(
            !*SEEN.lock().unwrap(),
            "shared objects must not bypass frame-only auth configuration"
        );
    }

    #[test]
    fn amf3_shared_object_delivered_when_only_on_connect_cb_configured() {
        use crate::message::shared_object::{SharedObjectEvent, SharedObjectEventType};
        use std::sync::{LazyLock, Mutex};

        static SEEN: LazyLock<Mutex<bool>> = LazyLock::new(|| Mutex::new(false));

        fn record_so(_conn_id: u64, _so: &SharedObjectMessage) {
            *SEEN.lock().unwrap() = true;
        }

        *SEEN.lock().unwrap() = false;
        let mut conn = Conn::new();
        conn.conn_id = 42;
        conn.state = ConnState::AppConnected;
        conn.on_connect_cb = Some(|| {});
        conn.on_shared_object_cb = Some(record_so);

        let so = SharedObjectMessage {
            name: "chat".to_string(),
            version: 1,
            flags: 0,
            events: vec![SharedObjectEvent {
                event_type: SharedObjectEventType::Change,
                data: b"evil".to_vec(),
            }],
        };
        let mut amf_buf = Buffer::with_capacity(64);
        shared_object::write(&so, &mut amf_buf).unwrap();
        let mut payload = vec![0x00];
        payload.extend_from_slice(amf_buf.as_slice());
        let msg = ChunkMessage {
            csid: 3,
            fmt: 0,
            timestamp: 0,
            msg_length: payload.len() as u32,
            msg_type_id: msg_dispatch::RTMP_MSG_AMF3_SHARED_OBJECT,
            msg_stream_id: 0,
            is_complete: true,
        };
        conn.handle_message_for_test(&msg, &payload).unwrap();
        assert!(
            *SEEN.lock().unwrap(),
            "connect callback is an observer and must not require shared-object auth"
        );
    }

    #[test]
    fn amf3_shared_object_dropped_when_only_on_release_stream_cb_configured() {
        use crate::message::shared_object::{SharedObjectEvent, SharedObjectEventType};
        use std::sync::{LazyLock, Mutex};

        static SEEN: LazyLock<Mutex<bool>> = LazyLock::new(|| Mutex::new(false));

        fn record_so(_conn_id: u64, _so: &SharedObjectMessage) {
            *SEEN.lock().unwrap() = true;
        }

        *SEEN.lock().unwrap() = false;
        let mut conn = Conn::new();
        conn.conn_id = 42;
        conn.state = ConnState::AppConnected;
        conn.on_release_stream_cb = Some(|_, _, _| true);
        conn.on_shared_object_cb = Some(record_so);

        let so = SharedObjectMessage {
            name: "chat".to_string(),
            version: 1,
            flags: 0,
            events: vec![SharedObjectEvent {
                event_type: SharedObjectEventType::Change,
                data: b"evil".to_vec(),
            }],
        };
        let mut amf_buf = Buffer::with_capacity(64);
        shared_object::write(&so, &mut amf_buf).unwrap();
        let mut payload = vec![0x00];
        payload.extend_from_slice(amf_buf.as_slice());
        let msg = ChunkMessage {
            csid: 3,
            fmt: 0,
            timestamp: 0,
            msg_length: payload.len() as u32,
            msg_type_id: msg_dispatch::RTMP_MSG_AMF3_SHARED_OBJECT,
            msg_stream_id: 0,
            is_complete: true,
        };
        conn.handle_message_for_test(&msg, &payload).unwrap();
        assert!(
            !*SEEN.lock().unwrap(),
            "shared objects must not bypass release-stream-only auth configuration"
        );
    }

    #[test]
    fn amf3_shared_object_dropped_when_only_on_publish_auth_cb_configured() {
        use crate::message::shared_object::{SharedObjectEvent, SharedObjectEventType};
        use std::sync::{LazyLock, Mutex};

        static SEEN: LazyLock<Mutex<bool>> = LazyLock::new(|| Mutex::new(false));

        fn record_so(_conn_id: u64, _so: &SharedObjectMessage) {
            *SEEN.lock().unwrap() = true;
        }

        *SEEN.lock().unwrap() = false;
        let mut conn = Conn::new();
        conn.conn_id = 42;
        conn.state = ConnState::AppConnected;
        // A peer using only the new async auth callback (no legacy
        // on_publish_cb/on_play_cb, no dedicated on_shared_object_auth_cb)
        // must still be fail-closed for shared objects.
        conn.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 1 });
        conn.on_shared_object_cb = Some(record_so);

        let so = SharedObjectMessage {
            name: "chat".to_string(),
            version: 1,
            flags: 0,
            events: vec![SharedObjectEvent {
                event_type: SharedObjectEventType::Change,
                data: b"evil".to_vec(),
            }],
        };
        let mut amf_buf = Buffer::with_capacity(64);
        shared_object::write(&so, &mut amf_buf).unwrap();
        let mut payload = vec![0x00];
        payload.extend_from_slice(amf_buf.as_slice());
        let msg = ChunkMessage {
            csid: 3,
            fmt: 0,
            timestamp: 0,
            msg_length: payload.len() as u32,
            msg_type_id: msg_dispatch::RTMP_MSG_AMF3_SHARED_OBJECT,
            msg_stream_id: 0,
            is_complete: true,
        };
        conn.handle_message_for_test(&msg, &payload).unwrap();
        assert!(
            !*SEEN.lock().unwrap(),
            "shared objects must not bypass a publish-auth-only configuration"
        );
    }

    #[test]
    fn amf3_shared_object_honors_on_shared_object_auth_cb() {
        use crate::message::shared_object::{SharedObjectEvent, SharedObjectEventType};
        use std::sync::{LazyLock, Mutex};

        static SEEN: LazyLock<Mutex<bool>> = LazyLock::new(|| Mutex::new(false));

        fn record_so(_conn_id: u64, _so: &SharedObjectMessage) {
            *SEEN.lock().unwrap() = true;
        }

        fn allow_chat(_conn_id: u64, so: &SharedObjectMessage) -> bool {
            so.name == "chat"
        }

        *SEEN.lock().unwrap() = false;
        let mut conn = Conn::new();
        conn.conn_id = 42;
        conn.state = ConnState::AppConnected;
        conn.on_shared_object_auth_cb = Some(allow_chat);
        conn.on_shared_object_cb = Some(record_so);

        let denied = SharedObjectMessage {
            name: "admin".to_string(),
            version: 1,
            flags: 0,
            events: vec![SharedObjectEvent {
                event_type: SharedObjectEventType::Change,
                data: b"nope".to_vec(),
            }],
        };
        let mut denied_buf = Buffer::with_capacity(64);
        shared_object::write(&denied, &mut denied_buf).unwrap();
        let mut denied_payload = vec![0x00];
        denied_payload.extend_from_slice(denied_buf.as_slice());
        let denied_msg = ChunkMessage {
            csid: 3,
            fmt: 0,
            timestamp: 0,
            msg_length: denied_payload.len() as u32,
            msg_type_id: msg_dispatch::RTMP_MSG_AMF3_SHARED_OBJECT,
            msg_stream_id: 0,
            is_complete: true,
        };
        conn.handle_message_for_test(&denied_msg, &denied_payload)
            .unwrap();
        assert!(
            !*SEEN.lock().unwrap(),
            "denied shared object must not fire callback"
        );

        let allowed = SharedObjectMessage {
            name: "chat".to_string(),
            version: 1,
            flags: 0,
            events: vec![SharedObjectEvent {
                event_type: SharedObjectEventType::Use,
                data: Vec::new(),
            }],
        };
        let mut allowed_buf = Buffer::with_capacity(64);
        shared_object::write(&allowed, &mut allowed_buf).unwrap();
        let mut allowed_payload = vec![0x00];
        allowed_payload.extend_from_slice(allowed_buf.as_slice());
        let allowed_msg = ChunkMessage {
            csid: 3,
            fmt: 0,
            timestamp: 0,
            msg_length: allowed_payload.len() as u32,
            msg_type_id: msg_dispatch::RTMP_MSG_AMF3_SHARED_OBJECT,
            msg_stream_id: 0,
            is_complete: true,
        };
        conn.handle_message_for_test(&allowed_msg, &allowed_payload)
            .unwrap();
        assert!(
            *SEEN.lock().unwrap(),
            "authorized shared object must reach on_shared_object_cb"
        );
    }

    #[test]
    fn malformed_amf3_shared_object_is_dropped_without_error() {
        let mut conn = Conn::new();
        conn.state = ConnState::AppConnected;
        let payload = vec![0x00, 0xFF, 0xFF]; // truncated name length, no body
        let msg = ChunkMessage {
            csid: 3,
            fmt: 0,
            timestamp: 0,
            msg_length: payload.len() as u32,
            msg_type_id: msg_dispatch::RTMP_MSG_AMF3_SHARED_OBJECT,
            msg_stream_id: 0,
            is_complete: true,
        };
        assert!(conn.handle_message_for_test(&msg, &payload).is_ok());
    }

    #[test]
    fn amf3_shared_object_before_connect_does_not_reach_callback() {
        use crate::message::shared_object::{SharedObjectEvent, SharedObjectEventType};
        use std::sync::{LazyLock, Mutex};

        static SEEN: LazyLock<Mutex<bool>> = LazyLock::new(|| Mutex::new(false));

        fn record_so(_conn_id: u64, _so: &SharedObjectMessage) {
            *SEEN.lock().unwrap() = true;
        }

        *SEEN.lock().unwrap() = false;
        let mut conn = Conn::new();
        conn.conn_id = 42;
        conn.on_shared_object_cb = Some(record_so);
        // conn.state defaults to a pre-connect state (e.g. TcpAccepted or
        // Handshake) -- self.app is still empty here.

        let so = SharedObjectMessage {
            name: "chat".to_string(),
            version: 1,
            flags: 0,
            events: vec![SharedObjectEvent {
                event_type: SharedObjectEventType::Use,
                data: Vec::new(),
            }],
        };
        let mut amf_buf = Buffer::with_capacity(64);
        shared_object::write(&so, &mut amf_buf).unwrap();
        let mut payload = vec![0x00];
        payload.extend_from_slice(amf_buf.as_slice());

        let msg = ChunkMessage {
            csid: 3,
            fmt: 0,
            timestamp: 0,
            msg_length: payload.len() as u32,
            msg_type_id: msg_dispatch::RTMP_MSG_AMF3_SHARED_OBJECT,
            msg_stream_id: 0,
            is_complete: true,
        };
        conn.handle_message_for_test(&msg, &payload).unwrap();

        assert!(
            !*SEEN.lock().unwrap(),
            "shared objects must be rejected before connect completes"
        );
    }

    #[test]
    fn send_shared_object_round_trips_through_parse() {
        use crate::message::shared_object::{SharedObjectEvent, SharedObjectEventType};

        let mut conn = Conn::new();
        let so = SharedObjectMessage {
            name: "scoreboard".to_string(),
            version: 2,
            flags: 2,
            events: vec![SharedObjectEvent {
                event_type: SharedObjectEventType::Change,
                data: vec![1, 2, 3],
            }],
        };
        conn.send_shared_object(&so).unwrap();

        let mut reg = ChunkRegistry::new();
        let mut out_msg = ChunkMessage::default();
        let (status, payload) = chunk_read_owned(&mut conn.send_buffer, &mut reg, &mut out_msg)
            .expect("wire bytes from send_shared_object must decode as a valid chunk message");
        assert_eq!(status, 1);
        assert!(out_msg.is_complete);
        assert_eq!(
            out_msg.msg_type_id,
            msg_dispatch::RTMP_MSG_AMF3_SHARED_OBJECT
        );
        assert_eq!(payload[0], 0x00);
        let parsed = shared_object::parse(&payload[1..]).unwrap();
        assert_eq!(parsed.name, "scoreboard");
        assert_eq!(parsed.version, 2);
        assert!(parsed.is_persistent());
        assert_eq!(parsed.events.len(), 1);
    }

    fn amf0_string(s: &str) -> Vec<u8> {
        let mut buf = Buffer::with_capacity(64);
        crate::amf::amf0::write_string(&mut buf, s).unwrap();
        buf.as_slice().to_vec()
    }

    fn amf0_object_end() -> [u8; 3] {
        [0, 0, 0x09]
    }

    fn publishing_conn(stream_id: u32) -> Conn {
        let mut conn = Conn::new();
        conn.current_stream = Some(Box::new(Stream::new(stream_id)));
        if let Some(s) = conn.current_stream.as_mut() {
            s.is_publishing = true;
        }
        conn
    }

    fn build_on_metadata_payload(
        with_set_data_frame: bool,
        entries: &[(&str, f64)],
        extra: &[(&str, bool)],
    ) -> Vec<u8> {
        let mut payload = Vec::new();
        if with_set_data_frame {
            payload.extend(amf0_string("@setDataFrame"));
        }
        payload.extend(amf0_string("onMetaData"));
        payload.push(crate::amf::amf0::Amf0Type::Object as u8);
        for (key, value) in entries {
            let mut buf = Buffer::with_capacity(32);
            crate::amf::amf0::write_object_key(&mut buf, key).unwrap();
            crate::amf::amf0::write_number(&mut buf, *value).unwrap();
            payload.extend_from_slice(buf.as_slice());
        }
        for (key, value) in extra {
            let mut buf = Buffer::with_capacity(32);
            crate::amf::amf0::write_object_key(&mut buf, key).unwrap();
            crate::amf::amf0::write_boolean(&mut buf, *value).unwrap();
            payload.extend_from_slice(buf.as_slice());
        }
        payload.extend_from_slice(&amf0_object_end());
        payload
    }

    #[test]
    fn on_metadata_is_queued_for_relay_while_publishing() {
        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.relay_enabled = true;
        conn.current_stream = Some(Box::new(Stream::new(1)));
        if let Some(ref mut stream) = conn.current_stream {
            stream.is_publishing = true;
            stream.name = "stream".to_string();
        }
        let payload = build_on_metadata_payload(false, &[("width", 1920.0)], &[]);
        conn.handle_publisher_data_message(1, 9000, &payload)
            .unwrap();
        assert_eq!(conn.pending_relay.len(), 1);
        assert_eq!(conn.pending_relay[0].frame_type, FrameType::Script);
        assert_eq!(conn.pending_relay[0].timestamp, 9000);
        assert_eq!(conn.pending_relay[0].payload, payload);
    }

    #[test]
    fn on_metadata_relay_honors_on_media_cb() {
        fn deny_all(_: u64, _: FrameType, _: Option<&str>) -> bool {
            false
        }

        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.relay_enabled = true;
        conn.on_media_cb = Some(deny_all);
        conn.current_stream = Some(Box::new(Stream::new(1)));
        if let Some(ref mut stream) = conn.current_stream {
            stream.is_publishing = true;
            stream.name = "stream".to_string();
        }
        let payload = build_on_metadata_payload(false, &[("width", 1920.0)], &[]);
        assert_eq!(
            conn.handle_publisher_data_message(1, 9000, &payload),
            Err(ErrorCode::Auth)
        );
        assert!(conn.pending_relay.is_empty());
        assert_eq!(conn.detected_video_width, None);
    }

    #[test]
    fn connect_rejects_empty_app_name() {
        let mut conn = Conn::new();
        let mut buf = Buffer::with_capacity(256);
        command::build_connect(
            &mut buf,
            "",
            "rtmp://host/live",
            "",
            "",
            "FMLE/3.0",
            0,
            0,
            None,
        )
        .unwrap();
        conn.handle_command(buf.as_slice()).unwrap();
        assert!(conn.app.is_empty());
        assert_eq!(conn.state, ConnState::TcpAccepted);
        assert!(
            conn.send_buffer
                .peek()
                .windows(b"_error".len())
                .any(|window| window == b"_error")
        );
    }

    #[test]
    fn publish_rejects_empty_stream_name() {
        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream::new(1)));
        let mut buf = Buffer::with_capacity(128);
        command::build_publish(&mut buf, "", "live").unwrap();
        conn.handle_command(buf.as_slice()).unwrap();
        assert!(!conn.current_stream.as_ref().unwrap().is_publishing);
        assert!(
            conn.send_buffer
                .peek()
                .windows(b"BadName".len())
                .any(|window| window == b"BadName")
        );
    }

    #[test]
    fn bytes_received_ack_uses_u64_after_u32_wrap() {
        let mut conn = Conn::new();
        conn.state = ConnState::Connected;
        conn.window_ack_size = 1024;
        conn.bytes_received = u32::MAX as u64;
        conn.bytes_at_last_ack = u32::MAX as u64;
        conn.recv(&[0u8; 2048]).unwrap();
        assert_eq!(conn.bytes_received, u32::MAX as u64 + 2048);
        assert_eq!(conn.bytes_at_last_ack, conn.bytes_received);
    }

    #[test]
    fn play_route_changes_are_init_replay_rate_limited() {
        use std::time::{Duration, Instant};

        let mut conn = Conn::new();
        conn.current_stream = Some(Box::new(Stream::new(1)));

        let play = |conn: &mut Conn, stream_name: &str| {
            let mut buf = Buffer::new();
            crate::amf::amf0::write_string(&mut buf, "play").unwrap();
            crate::amf::amf0::write_number(&mut buf, 1.0).unwrap();
            crate::amf::amf0::write_null(&mut buf).unwrap();
            crate::amf::amf0::write_string(&mut buf, stream_name).unwrap();
            conn.handle_command(buf.as_slice()).unwrap();
        };

        play(&mut conn, "room-a");
        assert!(conn.needs_init_frames);
        conn.needs_init_frames = false;

        play(&mut conn, "room-b");
        assert!(
            !conn.needs_init_frames,
            "rapid play-route changes must not request another cached replay"
        );

        conn.last_init_replay_request =
            Some(Instant::now() - INIT_REPLAY_COOLDOWN - Duration::from_millis(1));
        play(&mut conn, "room-c");
        assert!(
            conn.needs_init_frames,
            "a route change after the cooldown should request cached init frames"
        );
    }

    #[test]
    fn new_play_and_unpause_clear_relay_congestion() {
        let congested = || {
            Some(RelayCongestion {
                min_backlog: 1,
                last_progress: Instant::now(),
            })
        };
        let mut conn = Conn::new();
        conn.relay_congestion = congested();
        conn.complete_play_authorized("other".to_string()).unwrap();
        assert!(conn.relay_congestion.is_none(), "new play");

        conn.relay_congestion = congested();
        let mut buf = Buffer::with_capacity(128);
        crate::message::command::build_pause(&mut buf, false).unwrap();
        conn.handle_command(buf.as_slice()).unwrap();
        assert!(conn.relay_congestion.is_none(), "unpause");
    }

    #[test]
    fn repeated_play_on_same_stream_does_not_request_init_replay() {
        let mut conn = Conn::new();
        conn.current_stream = Some(Box::new(Stream::new(1)));
        {
            let stream = conn.current_stream.as_mut().unwrap();
            stream.is_playing = true;
            stream.name = "room".to_string();
        }
        conn.needs_init_frames = false;

        let mut buf = Buffer::new();
        crate::amf::amf0::write_string(&mut buf, "play").unwrap();
        crate::amf::amf0::write_number(&mut buf, 1.0).unwrap();
        crate::amf::amf0::write_null(&mut buf).unwrap();
        crate::amf::amf0::write_string(&mut buf, "room").unwrap();
        conn.handle_command(buf.as_slice()).unwrap();

        assert!(!conn.needs_init_frames);
    }

    #[test]
    fn receive_video_reenable_does_not_request_cached_replay() {
        let mut conn = Conn::new();
        conn.current_stream = Some(Box::new(Stream::new(1)));
        {
            let stream = conn.current_stream.as_mut().unwrap();
            stream.is_playing = true;
            stream.receive_video = false;
        }
        conn.needs_init_frames = false;

        let mut buf = Buffer::new();
        crate::amf::amf0::write_string(&mut buf, "receiveVideo").unwrap();
        crate::amf::amf0::write_number(&mut buf, 1.0).unwrap();
        crate::amf::amf0::write_null(&mut buf).unwrap();
        crate::amf::amf0::write_boolean(&mut buf, true).unwrap();
        conn.handle_command(buf.as_slice()).unwrap();

        assert!(conn.current_stream.as_ref().unwrap().receive_video);
        assert!(
            !conn.needs_init_frames,
            "receiveAudio/receiveVideo toggles must not schedule init-cache replay"
        );
    }

    #[test]
    fn malformed_pause_command_leaves_stream_unpaused() {
        let mut conn = Conn::new();
        conn.current_stream = Some(Box::new(Stream::new(1)));
        if let Some(ref mut stream) = conn.current_stream {
            stream.is_playing = true;
            stream.paused = false;
        }

        let mut buf = Buffer::new();
        crate::amf::amf0::write_string(&mut buf, "pause").unwrap();
        crate::amf::amf0::write_number(&mut buf, 1.0).unwrap();
        // Missing null + boolean: parse must fail without forcing paused=true.
        assert!(conn.handle_command(buf.as_slice()).is_ok());
        assert!(!conn.current_stream.as_ref().unwrap().paused);
    }

    #[test]
    fn on_metadata_populates_conn_fields() {
        let mut conn = Conn::new();
        let payload = build_on_metadata_payload(
            false,
            &[
                ("width", 1920.0),
                ("height", 1080.0),
                ("framerate", 30.0),
                ("audiosamplerate", 48000.0),
                ("audiochannels", 2.0),
            ],
            &[],
        );
        conn.handle_data_message(&payload).unwrap();
        assert_eq!(conn.detected_video_width, Some(1920));
        assert_eq!(conn.detected_video_height, Some(1080));
        assert_eq!(conn.detected_video_framerate, Some(30.0));
        assert_eq!(conn.detected_audio_sample_rate, Some(48000));
        assert_eq!(conn.detected_audio_channels, Some(2));
    }

    #[test]
    fn on_metadata_with_set_data_frame_prefix() {
        let mut conn = Conn::new();
        let payload = build_on_metadata_payload(
            true,
            &[
                ("width", 1280.0),
                ("height", 720.0),
                ("videoframerate", 60.0),
            ],
            &[("stereo", true)],
        );
        conn.handle_data_message(&payload).unwrap();
        assert_eq!(conn.detected_video_width, Some(1280));
        assert_eq!(conn.detected_video_height, Some(720));
        assert_eq!(conn.detected_video_framerate, Some(60.0));
        assert_eq!(conn.detected_audio_channels, Some(2));
        assert_eq!(conn.detected_audio_sample_rate, None);
    }

    #[test]
    fn on_metadata_missing_keys_leave_fields_none() {
        let mut conn = Conn::new();
        let payload = build_on_metadata_payload(false, &[("width", 640.0)], &[]);
        conn.handle_data_message(&payload).unwrap();
        assert_eq!(conn.detected_video_width, Some(640));
        assert_eq!(conn.detected_video_height, None);
        assert_eq!(conn.detected_video_framerate, None);
        assert_eq!(conn.detected_audio_sample_rate, None);
        assert_eq!(conn.detected_audio_channels, None);
    }

    #[test]
    fn on_metadata_skips_unknown_extra_keys() {
        let mut conn = Conn::new();
        let mut payload = amf0_string("onMetaData");
        payload.push(crate::amf::amf0::Amf0Type::Object as u8);
        let mut width = Buffer::with_capacity(32);
        crate::amf::amf0::write_object_key(&mut width, "width").unwrap();
        crate::amf::amf0::write_number(&mut width, 800.0).unwrap();
        payload.extend_from_slice(width.as_slice());
        let mut unknown = Buffer::with_capacity(64);
        crate::amf::amf0::write_object_key(&mut unknown, "customTag").unwrap();
        crate::amf::amf0::write_string(&mut unknown, "ignored").unwrap();
        payload.extend_from_slice(unknown.as_slice());
        payload.extend_from_slice(&amf0_object_end());

        conn.handle_data_message(&payload).unwrap();
        assert_eq!(conn.detected_video_width, Some(800));
    }

    #[test]
    fn on_metadata_rejects_out_of_range_dimensions() {
        let mut conn = Conn::new();
        let payload = build_on_metadata_payload(
            false,
            &[("width", -1.0), ("height", (u32::MAX as f64) + 1.0)],
            &[],
        );
        conn.handle_data_message(&payload).unwrap();
        assert_eq!(conn.detected_video_width, None);
        assert_eq!(conn.detected_video_height, None);
    }

    #[test]
    fn amf3_data_message_strips_leading_zero_byte() {
        let mut conn = publishing_conn(1);
        let mut body =
            build_on_metadata_payload(false, &[("width", 1024.0), ("height", 576.0)], &[]);
        let mut payload = vec![0x00];
        payload.append(&mut body);
        let msg = ChunkMessage {
            csid: 4,
            fmt: 0,
            timestamp: 0,
            msg_length: payload.len() as u32,
            msg_type_id: msg_dispatch::RTMP_MSG_AMF3_DATA,
            msg_stream_id: 1,
            is_complete: true,
        };
        conn.handle_message_for_test(&msg, &payload).unwrap();
        assert_eq!(conn.detected_video_width, Some(1024));
        assert_eq!(conn.detected_video_height, Some(576));
    }

    #[test]
    fn on_metadata_ignores_oversized_leading_event_name() {
        let mut conn = Conn::new();
        let long_name = "x".repeat(65);
        let mut payload = amf0_string(&long_name);
        payload.push(crate::amf::amf0::Amf0Type::Object as u8);
        payload.extend_from_slice(&amf0_object_end());

        conn.handle_data_message(&payload).unwrap();
        assert_eq!(conn.detected_video_width, None);
    }

    #[test]
    fn on_metadata_ignores_oversized_set_data_frame_inner_name() {
        let mut conn = Conn::new();
        let long_name = "y".repeat(65);
        let mut payload = amf0_string("@setDataFrame");
        payload.extend(amf0_string(&long_name));
        payload.push(crate::amf::amf0::Amf0Type::Object as u8);
        payload.extend_from_slice(&amf0_object_end());

        conn.handle_data_message(&payload).unwrap();
        assert_eq!(conn.detected_video_width, None);
    }

    #[test]
    fn on_metadata_keeps_partial_fields_when_unknown_value_cannot_be_skipped() {
        let mut conn = Conn::new();
        let mut payload = amf0_string("onMetaData");
        payload.push(crate::amf::amf0::Amf0Type::Object as u8);
        let mut width = Buffer::with_capacity(32);
        crate::amf::amf0::write_object_key(&mut width, "width").unwrap();
        crate::amf::amf0::write_number(&mut width, 1280.0).unwrap();
        payload.extend_from_slice(width.as_slice());
        let mut unknown = Buffer::with_capacity(8);
        crate::amf::amf0::write_object_key(&mut unknown, "vendor").unwrap();
        unknown
            .write(&[crate::amf::amf0::Amf0Type::Recordset as u8])
            .unwrap();
        payload.extend_from_slice(unknown.as_slice());
        payload.extend_from_slice(&amf0_object_end());

        conn.handle_data_message(&payload).unwrap();
        assert_eq!(conn.detected_video_width, Some(1280));
    }

    #[test]
    fn on_metadata_ignored_while_not_publishing() {
        let mut conn = Conn::new();
        let payload = build_on_metadata_payload(false, &[("width", 1920.0)], &[]);
        let msg = ChunkMessage {
            csid: 4,
            fmt: 0,
            timestamp: 0,
            msg_length: payload.len() as u32,
            msg_type_id: msg_dispatch::RTMP_MSG_AMF0_DATA,
            msg_stream_id: 1,
            is_complete: true,
        };
        conn.handle_message_for_test(&msg, &payload).unwrap();
        assert_eq!(conn.detected_video_width, None);
    }

    #[test]
    fn on_metadata_ignored_on_wrong_stream_id() {
        let mut conn = publishing_conn(1);
        let payload = build_on_metadata_payload(false, &[("width", 1920.0)], &[]);
        let msg = ChunkMessage {
            csid: 4,
            fmt: 0,
            timestamp: 0,
            msg_length: payload.len() as u32,
            msg_type_id: msg_dispatch::RTMP_MSG_AMF0_DATA,
            msg_stream_id: 99,
            is_complete: true,
        };
        conn.handle_message_for_test(&msg, &payload).unwrap();
        assert_eq!(conn.detected_video_width, None);
    }

    #[test]
    fn later_on_metadata_replaces_stale_values() {
        let mut conn = publishing_conn(1);
        let first = build_on_metadata_payload(false, &[("width", 1920.0), ("height", 1080.0)], &[]);
        let second = build_on_metadata_payload(false, &[("width", 1280.0), ("height", 720.0)], &[]);
        conn.handle_data_message(&first).unwrap();
        conn.handle_data_message(&second).unwrap();
        assert_eq!(conn.detected_video_width, Some(1280));
        assert_eq!(conn.detected_video_height, Some(720));
    }

    #[test]
    fn aggregate_script_subtag_populates_metadata() {
        let mut conn = publishing_conn(1);
        let metadata =
            build_on_metadata_payload(false, &[("width", 720.0), ("height", 480.0)], &[]);
        let aggregate = flv_subtag(msg_dispatch::RTMP_MSG_AMF0_DATA, 0, &metadata);
        conn.handle_aggregate_for_test(1, 0, &aggregate).unwrap();
        assert_eq!(conn.detected_video_width, Some(720));
        assert_eq!(conn.detected_video_height, Some(480));
    }

    #[test]
    fn on_metadata_tolerates_excess_keys() {
        let mut conn = publishing_conn(1);
        let mut payload = amf0_string("onMetaData");
        payload.push(crate::amf::amf0::Amf0Type::Object as u8);
        let mut width = Buffer::with_capacity(32);
        crate::amf::amf0::write_object_key(&mut width, "width").unwrap();
        crate::amf::amf0::write_number(&mut width, 800.0).unwrap();
        payload.extend_from_slice(width.as_slice());
        for i in 0..crate::amf::amf0::MAX_OBJECT_KEYS {
            let mut entry = Buffer::with_capacity(32);
            crate::amf::amf0::write_object_key(&mut entry, &format!("k{i}")).unwrap();
            crate::amf::amf0::write_null(&mut entry).unwrap();
            payload.extend_from_slice(entry.as_slice());
        }
        payload.extend_from_slice(&amf0_object_end());

        conn.handle_data_message(&payload).unwrap();
        assert_eq!(conn.detected_video_width, Some(800));
    }

    // â”€â”€ Asynchronous publish/play authorization (AuthorizationResult) â”€â”€

    fn app_conn() -> Conn {
        let mut conn = Conn::new();
        conn.app = "live".to_string();
        conn.current_stream = Some(Box::new(Stream::new(1)));
        conn
    }

    fn publish_buf(stream_name: &str) -> Buffer {
        let mut buf = Buffer::with_capacity(128);
        command::build_publish(&mut buf, stream_name, "live").unwrap();
        buf
    }

    fn play_buf(stream_name: &str) -> Buffer {
        let mut buf = Buffer::with_capacity(128);
        command::build_play(&mut buf, stream_name).unwrap();
        buf
    }

    #[test]
    fn publish_auth_immediate_allow() {
        let mut conn = app_conn();
        conn.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Allow);
        conn.handle_command(publish_buf("s").as_slice()).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_publishing);
        assert!(!conn.has_pending_authorization());
    }

    #[test]
    fn publish_auth_immediate_deny() {
        let mut conn = app_conn();
        conn.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Deny);
        conn.handle_command(publish_buf("s").as_slice()).unwrap();
        assert!(!conn.current_stream.as_ref().unwrap().is_publishing);
        assert!(!conn.has_pending_authorization());
    }

    #[test]
    fn c_publish_auth_allow_and_deny_control_publish() {
        let mut allowed = app_conn();
        allowed.c_publish_auth.callback = Some(c_allow);
        allowed
            .handle_command(publish_buf("allowed").as_slice())
            .unwrap();
        assert!(allowed.current_stream.as_ref().unwrap().is_publishing);

        let mut denied = app_conn();
        denied.c_publish_auth.callback = Some(c_deny);
        denied
            .handle_command(publish_buf("denied").as_slice())
            .unwrap();
        assert!(!denied.current_stream.as_ref().unwrap().is_publishing);
    }

    #[test]
    fn c_auth_cross_gates_require_the_other_role_callback() {
        // A play callback alone makes publish explicitly unauthorized.
        let mut play_only = app_conn();
        play_only.c_play_auth.callback = Some(c_allow);
        play_only.handle_command(play_buf("p").as_slice()).unwrap();
        assert!(play_only.current_stream.as_ref().unwrap().is_playing);
        play_only
            .handle_command(publish_buf("p").as_slice())
            .unwrap();
        assert!(!play_only.current_stream.as_ref().unwrap().is_publishing);

        // A publish callback alone makes play explicitly unauthorized.
        let mut publish_only = app_conn();
        publish_only.c_publish_auth.callback = Some(c_allow);
        publish_only
            .handle_command(publish_buf("p").as_slice())
            .unwrap();
        assert!(publish_only.current_stream.as_ref().unwrap().is_publishing);
        publish_only
            .handle_command(play_buf("p").as_slice())
            .unwrap();
        assert!(!publish_only.current_stream.as_ref().unwrap().is_playing);
    }

    #[test]
    fn c_play_auth_allow_and_deny_control_play() {
        let mut allowed = app_conn();
        allowed.c_play_auth.callback = Some(c_allow);
        allowed
            .handle_command(play_buf("allowed").as_slice())
            .unwrap();
        assert!(allowed.current_stream.as_ref().unwrap().is_playing);

        let mut denied = app_conn();
        denied.c_play_auth.callback = Some(c_deny);
        denied
            .handle_command(play_buf("denied").as_slice())
            .unwrap();
        assert!(!denied.current_stream.as_ref().unwrap().is_playing);
    }

    #[test]
    fn play_auth_immediate_allow() {
        let mut conn = app_conn();
        conn.on_play_auth_cb = Some(|_, _, _| AuthorizationResult::Allow);
        conn.handle_command(play_buf("s").as_slice()).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_playing);
        assert!(!conn.has_pending_authorization());
    }

    #[test]
    fn play_auth_immediate_deny() {
        let mut conn = app_conn();
        conn.on_play_auth_cb = Some(|_, _, _| AuthorizationResult::Deny);
        conn.handle_command(play_buf("s").as_slice()).unwrap();
        assert!(!conn.current_stream.as_ref().unwrap().is_playing);
        assert!(!conn.has_pending_authorization());
    }

    #[test]
    fn publish_auth_pending_then_allow() {
        let mut conn = app_conn();
        conn.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 1 });
        conn.handle_command(publish_buf("s").as_slice()).unwrap();
        assert!(
            !conn.current_stream.as_ref().unwrap().is_publishing,
            "must not publish while authorization is pending"
        );
        assert!(conn.has_pending_authorization());
        assert!(!conn.relay_enabled);

        conn.complete_publish_authorization(1, true).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_publishing);
        assert_eq!(conn.state, ConnState::Publishing);
        assert!(!conn.has_pending_authorization());
    }

    #[test]
    fn publish_auth_pending_then_deny() {
        let mut conn = app_conn();
        conn.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 1 });
        conn.handle_command(publish_buf("s").as_slice()).unwrap();
        assert!(conn.has_pending_authorization());

        conn.complete_publish_authorization(1, false).unwrap();
        assert!(!conn.current_stream.as_ref().unwrap().is_publishing);
        assert!(!conn.has_pending_authorization());
    }

    #[test]
    fn play_auth_pending_then_allow() {
        let mut conn = app_conn();
        conn.on_play_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 1 });
        conn.handle_command(play_buf("s").as_slice()).unwrap();
        assert!(
            !conn.current_stream.as_ref().unwrap().is_playing,
            "must not play while authorization is pending"
        );
        assert!(conn.has_pending_authorization());

        conn.complete_play_authorization(1, true).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_playing);
        assert_eq!(conn.state, ConnState::Playing);
        assert!(!conn.has_pending_authorization());
    }

    #[test]
    fn play_auth_pending_then_deny() {
        let mut conn = app_conn();
        conn.on_play_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 1 });
        conn.handle_command(play_buf("s").as_slice()).unwrap();
        assert!(conn.has_pending_authorization());

        conn.complete_play_authorization(1, false).unwrap();
        assert!(!conn.current_stream.as_ref().unwrap().is_playing);
        assert!(!conn.has_pending_authorization());
    }

    #[test]
    fn publish_grant_withdraws_an_in_flight_play_decision() {
        let mut conn = app_conn();
        conn.on_play_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 1 });
        conn.handle_command(play_buf("s").as_slice()).unwrap();
        assert!(conn.has_pending_play_authorization());

        // A publish decision that allows on the same connection supersedes the
        // in-flight play request and takes the session over.
        conn.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Allow);
        conn.handle_command(publish_buf("s").as_slice()).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_publishing);
        assert!(!conn.current_stream.as_ref().unwrap().is_playing);

        // The stale play completion must be inert rather than evicting the
        // publish route and flipping the connection into Playing.
        conn.complete_play_authorization(1, true).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_publishing);
        assert!(
            !conn.current_stream.as_ref().unwrap().is_playing,
            "a stale play completion must not evict a live publish into Playing"
        );
        assert_eq!(conn.state, ConnState::Publishing);
    }

    /// True if any decoded outbound command payload carries `code` (onStatus
    /// codes travel as an AMF0 string inside the command message).
    fn outbound_has_status_code(decoded: &[(u8, u32, u32, Vec<u8>)], code: &str) -> bool {
        decoded
            .iter()
            .any(|(_, _, _, payload)| payload.windows(code.len()).any(|w| w == code.as_bytes()))
    }

    #[test]
    fn publish_grant_answers_a_withdrawn_play_request() {
        let mut conn = app_conn();
        conn.on_play_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 7 });
        conn.handle_command(play_buf("cam").as_slice()).unwrap();
        assert!(conn.has_pending_play_authorization());

        // Granting publish takes the session over and withdraws the pending
        // play request. The peer is waiting for an answer to its play
        // transaction, so it must receive a terminal rejection instead of
        // being left blocked forever.
        conn.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Allow);
        conn.handle_command(publish_buf("cam").as_slice()).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_publishing);
        assert!(!conn.has_pending_authorization());

        let decoded = decode_wire(&mut conn.send_buffer);
        assert!(
            outbound_has_status_code(&decoded, "NetStream.Play.Failed"),
            "the withdrawn play request must be answered with a rejection"
        );
        assert!(outbound_has_status_code(
            &decoded,
            "NetStream.Publish.Start"
        ));

        // The host's later completion for the withdrawn transaction is the
        // documented no-op: it neither flips the connection into Playing nor
        // evicts the live publish route.
        conn.complete_play_authorization(7, true).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_publishing);
        assert!(!conn.current_stream.as_ref().unwrap().is_playing);
        assert_eq!(conn.state, ConnState::Publishing);
    }

    #[test]
    fn play_grant_answers_a_withdrawn_publish_request() {
        let mut conn = app_conn();
        conn.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 9 });
        conn.handle_command(publish_buf("cam").as_slice()).unwrap();
        assert!(conn.has_pending_publish_authorization());

        conn.on_play_auth_cb = Some(|_, _, _| AuthorizationResult::Allow);
        conn.handle_command(play_buf("cam").as_slice()).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_playing);
        assert!(!conn.has_pending_authorization());

        let decoded = decode_wire(&mut conn.send_buffer);
        assert!(
            outbound_has_status_code(&decoded, "NetStream.Publish.BadName"),
            "the withdrawn publish request must be answered with a rejection"
        );
        assert!(outbound_has_status_code(&decoded, "NetStream.Play.Start"));

        conn.complete_publish_authorization(9, true).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_playing);
        assert!(!conn.current_stream.as_ref().unwrap().is_publishing);
        assert_eq!(conn.state, ConnState::Playing);
    }

    #[test]
    fn play_grant_withdraws_an_in_flight_publish_decision() {
        let mut conn = app_conn();
        conn.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 1 });
        conn.handle_command(publish_buf("s").as_slice()).unwrap();
        assert!(conn.has_pending_publish_authorization());

        conn.on_play_auth_cb = Some(|_, _, _| AuthorizationResult::Allow);
        conn.handle_command(play_buf("s").as_slice()).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_playing);
        assert!(!conn.current_stream.as_ref().unwrap().is_publishing);

        // Symmetric guard: the stale publish completion must not flip the
        // player back into Publishing.
        conn.complete_publish_authorization(1, true).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_playing);
        assert!(
            !conn.current_stream.as_ref().unwrap().is_publishing,
            "a stale publish completion must not steal the session from the player"
        );
        assert_eq!(conn.state, ConnState::Playing);
    }

    #[test]
    fn pending_play_does_not_freeze_an_active_publisher() {
        let mut conn = app_conn();
        conn.handle_command(publish_buf("s").as_slice()).unwrap();
        assert!(conn.is_active_publisher_stream(1));

        conn.on_play_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 1 });
        conn.handle_command(play_buf("other").as_slice()).unwrap();
        assert!(conn.has_pending_authorization());

        assert!(
            conn.is_active_publisher_stream(1),
            "a pending play decision must not stop the authorized publisher's media"
        );
        conn.handle_media_frame(1, FrameType::Video, 0, &[0x17, 0, 0, 0, 0], None)
            .unwrap();
        assert_eq!(
            conn.pending_relay.len(),
            1,
            "publisher media must keep relaying while only a play decision is pending"
        );
    }

    #[test]
    fn pending_publish_media_is_dropped_until_authorized() {
        let mut conn = app_conn();
        conn.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 1 });
        conn.handle_command(publish_buf("s").as_slice()).unwrap();

        // Media sent while pending must not be relayed -- is_publishing is
        // still false, so handle_media_frame's is_active_publisher_stream
        // gate silently drops it rather than erroring.
        conn.handle_media_frame(1, FrameType::Video, 0, &[0x17, 0, 0, 0, 0], None)
            .unwrap();
        assert!(conn.pending_relay.is_empty());

        conn.complete_publish_authorization(1, true).unwrap();
        conn.handle_media_frame(1, FrameType::Video, 0, &[0x17, 0, 0, 0, 0], None)
            .unwrap();
        assert_eq!(conn.pending_relay.len(), 1);
    }

    #[test]
    fn deferred_relay_publisher_media_counts_for_squat_deadline() {
        use std::time::{Duration, Instant};

        let mut conn = app_conn();
        conn.defer_media_relay = true;
        conn.handle_command(publish_buf("s").as_slice()).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_publishing);
        assert!(
            !conn.relay_enabled,
            "defer_media_relay must leave relay off"
        );

        // Media is not relayed while relay is deferred, but it must still
        // count toward the publish-media squat deadline.
        let payload = [0xAF, 0x00];
        conn.handle_media_frame(1, FrameType::Audio, 0, &payload, None)
            .unwrap();
        assert!(conn.pending_relay.is_empty());
        assert_eq!(conn.media_bytes_received, payload.len() as u64);

        conn.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(3));
        assert!(
            !conn.session_setup_timed_out(),
            "an actively-streaming deferred-relay publisher must not be reaped as a squatter"
        );
    }

    #[test]
    fn disconnect_during_pending_publish_auth_is_safe() {
        // A dropped Conn (simulating TCP disconnect while authorization is
        // still pending) must not panic and leaves nothing to clean up --
        // no route was ever claimed for a request that never got Allow.
        let mut conn = app_conn();
        conn.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 1 });
        conn.handle_command(publish_buf("s").as_slice()).unwrap();
        assert!(conn.has_pending_authorization());
        drop(conn);
    }

    #[test]
    fn duplicate_publish_authorization_completion_is_harmless() {
        let mut conn = app_conn();
        conn.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 1 });
        conn.handle_command(publish_buf("s").as_slice()).unwrap();

        conn.complete_publish_authorization(1, true).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_publishing);
        // Second completion for the same (now-resolved) request is a no-op,
        // not a panic or a state change (e.g. it must not re-deny an already
        // -allowed publish).
        conn.complete_publish_authorization(1, false).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_publishing);
    }

    #[test]
    fn multiple_concurrent_pending_connections_are_independent() {
        let mut a = app_conn();
        let mut b = app_conn();
        a.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 1 });
        b.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 1 });
        a.handle_command(publish_buf("stream-a").as_slice())
            .unwrap();
        b.handle_command(publish_buf("stream-b").as_slice())
            .unwrap();
        assert!(a.has_pending_authorization());
        assert!(b.has_pending_authorization());

        a.complete_publish_authorization(1, true).unwrap();
        assert!(a.current_stream.as_ref().unwrap().is_publishing);
        assert!(
            !b.current_stream.as_ref().unwrap().is_publishing,
            "resolving one connection's pending auth must not affect another's"
        );
        assert!(b.has_pending_authorization());

        b.complete_publish_authorization(1, true).unwrap();
        assert!(b.current_stream.as_ref().unwrap().is_publishing);
    }

    #[test]
    fn pending_publish_auth_times_out_and_denies() {
        let mut conn = app_conn();
        conn.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 1 });
        conn.handle_command(publish_buf("s").as_slice()).unwrap();
        assert!(conn.has_pending_authorization());

        assert!(
            !conn.reap_timed_out_pending_auth(Duration::from_secs(30)),
            "a request inside its timeout must not report itself reaped"
        );
        assert!(
            conn.has_pending_authorization(),
            "must not deny before the timeout elapses"
        );

        // Backdate the request instead of sleeping in the test.
        if let Some(pending) = conn.pending_publish_auth.as_mut() {
            pending.requested_at = Instant::now() - Duration::from_secs(60);
        }
        assert!(
            conn.reap_timed_out_pending_auth(Duration::from_secs(30)),
            "the timed-out request must report itself reaped"
        );
        assert!(!conn.has_pending_authorization());
        assert!(!conn.current_stream.as_ref().unwrap().is_publishing);
    }

    #[test]
    fn second_publish_while_pending_does_not_overwrite_first_request() {
        let mut conn = app_conn();
        conn.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 1 });
        conn.handle_command(publish_buf("first").as_slice())
            .unwrap();
        assert!(conn.has_pending_authorization());

        // A second publish sent while the first decision is still in flight
        // must be rejected outright, not silently replace
        // `pending_publish_auth` -- otherwise the completion that eventually
        // arrives for the first request would authorize whichever stream
        // name is currently stored instead.
        conn.handle_command(publish_buf("second").as_slice())
            .unwrap();

        conn.complete_publish_authorization(1, true).unwrap();
        assert_eq!(
            conn.current_stream.as_ref().unwrap().name,
            "first",
            "the rejected second request must not hijack the first request's authorization"
        );
    }

    #[test]
    fn second_play_while_pending_does_not_overwrite_first_request() {
        let mut conn = app_conn();
        conn.on_play_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 1 });
        conn.handle_command(play_buf("first").as_slice()).unwrap();
        assert!(conn.has_pending_authorization());

        conn.handle_command(play_buf("second").as_slice()).unwrap();

        conn.complete_play_authorization(1, true).unwrap();
        assert_eq!(
            conn.current_stream.as_ref().unwrap().name,
            "first",
            "the rejected second request must not hijack the first request's authorization"
        );
    }

    #[test]
    fn teardown_discards_an_in_flight_authorization() {
        // Regression: a publish left Pending must not stay grantable after
        // the client abandons the stream it was requested for. The
        // FCUnpublish/deleteStream, closeStream and replacing createStream
        // teardown paths drop the in-flight request (remembering its id), so a
        // late completion resolves nothing and can never grant.
        fn pending_publish(conn: &mut Conn, cb: fn(u64, &str, &str) -> AuthorizationResult) {
            conn.on_publish_auth_cb = Some(cb);
            conn.handle_command(publish_buf("s").as_slice()).unwrap();
            assert!(conn.has_pending_authorization());
        }
        fn pending_id_1(_: u64, _: &str, _: &str) -> AuthorizationResult {
            AuthorizationResult::Pending { request_id: 1 }
        }
        fn pending_id_2(_: u64, _: &str, _: &str) -> AuthorizationResult {
            AuthorizationResult::Pending { request_id: 2 }
        }
        fn pending_id_3(_: u64, _: &str, _: &str) -> AuthorizationResult {
            AuthorizationResult::Pending { request_id: 3 }
        }

        let mut conn = app_conn();

        pending_publish(&mut conn, pending_id_1);
        let mut unpublish = Buffer::with_capacity(128);
        command::build_fcunpublish(&mut unpublish, "s").unwrap();
        conn.handle_command(unpublish.as_slice()).unwrap();
        // The slot is freed right away: the request is gone, and only its id is
        // remembered, so a fresh request need not wait for the stale decision.
        assert!(!conn.has_pending_authorization());
        conn.complete_publish_authorization(1, true).unwrap();
        assert!(!conn.has_pending_authorization());
        assert!(!conn.current_stream.as_ref().unwrap().is_publishing);

        pending_publish(&mut conn, pending_id_2);
        let mut close = Buffer::with_capacity(128);
        crate::amf::amf0::write_string(&mut close, "closeStream").unwrap();
        crate::amf::amf0::write_number(&mut close, 2.0).unwrap();
        crate::amf::amf0::write_null(&mut close).unwrap();
        conn.handle_command(close.as_slice()).unwrap();
        assert!(!conn.has_pending_authorization());
        conn.complete_publish_authorization(2, true).unwrap();
        assert!(!conn.has_pending_authorization());
        assert!(!conn.current_stream.as_ref().unwrap().is_publishing);

        conn.state = ConnState::AppConnected;
        pending_publish(&mut conn, pending_id_3);
        let mut create = Buffer::with_capacity(128);
        command::build_create_stream(&mut create, 2.0).unwrap();
        conn.handle_command(create.as_slice()).unwrap();
        assert!(!conn.has_pending_authorization());
        conn.complete_publish_authorization(3, true).unwrap();
        assert!(!conn.has_pending_authorization());
        assert!(!conn.current_stream.as_ref().unwrap().is_publishing);
    }

    #[test]
    fn a_discarded_request_cannot_authorize_its_replacement() {
        // Regression (review: Codex/CodeRabbit/PR Lens): a completion used to
        // be keyed only by `conn_id`, so after a teardown the freed slot had to
        // stay occupied by a tombstone -- a new request taking its place could
        // otherwise be authorized by the stale decision. The request id now
        // separates the two: the slot is free for a replacement whose decision
        // is its own, and the stale completion matches neither.
        fn pending_publish(conn: &mut Conn, cb: fn(u64, &str, &str) -> AuthorizationResult) {
            conn.on_publish_auth_cb = Some(cb);
            conn.handle_command(publish_buf("s").as_slice()).unwrap();
            assert!(conn.has_pending_authorization());
        }
        fn pending_id_1(_: u64, _: &str, _: &str) -> AuthorizationResult {
            AuthorizationResult::Pending { request_id: 1 }
        }
        fn pending_id_2(_: u64, _: &str, _: &str) -> AuthorizationResult {
            AuthorizationResult::Pending { request_id: 2 }
        }

        let mut conn = app_conn();
        pending_publish(&mut conn, pending_id_1);
        let mut unpublish = Buffer::with_capacity(128);
        command::build_fcunpublish(&mut unpublish, "s").unwrap();
        conn.handle_command(unpublish.as_slice()).unwrap();

        // A replacement request with its own id is admitted immediately, so a
        // teardown no longer costs the next request a full timeout.
        pending_publish(&mut conn, pending_id_2);

        // The stale completion for the discarded request resolves nothing...
        conn.complete_publish_authorization(1, true).unwrap();
        assert!(
            !conn.current_stream.as_ref().unwrap().is_publishing,
            "a completion for the discarded request must not grant the replacement"
        );
        assert!(
            conn.has_pending_authorization(),
            "the replacement's own decision is still owed"
        );

        // ...and the replacement's own completion is what grants.
        conn.complete_publish_authorization(2, true).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_publishing);
    }

    #[test]
    fn a_request_reusing_an_answered_id_is_refused() {
        // A request reusing an id this connection already answered cannot be
        // told apart from the completion still owed for the earlier one, so it
        // is refused instead of risking that stale decision.
        let mut conn = app_conn();
        conn.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 7 });
        conn.handle_command(publish_buf("first").as_slice())
            .unwrap();
        conn.complete_publish_authorization(7, true).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_publishing);

        // Same id: refused, and no pending slot is opened for it.
        conn.handle_command(publish_buf("reused").as_slice())
            .unwrap();
        assert!(
            !conn.has_pending_authorization(),
            "a reused request id must not open a new pending slot"
        );
        assert_eq!(conn.current_stream.as_ref().unwrap().name, "first");

        // A fresh id is fine.
        conn.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 8 });
        conn.handle_command(publish_buf("fresh").as_slice())
            .unwrap();
        assert!(conn.has_pending_authorization());
        conn.complete_publish_authorization(8, true).unwrap();
        assert_eq!(conn.current_stream.as_ref().unwrap().name, "fresh");
    }

    #[test]
    fn a_reaped_request_cannot_authorize_its_replacement() {
        // Regression: the reap answers the pending request itself, so its id is
        // remembered as answered. A completion for it resolves nothing even if
        // the slot were refilled, and the seal keeps the slot closed anyway --
        // otherwise a grant the host made for an earlier stream could be
        // applied to a stream it never decided on.
        let mut conn = app_conn();
        conn.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 1 });
        conn.handle_command(publish_buf("first").as_slice())
            .unwrap();
        assert!(conn.has_pending_authorization());

        // Backdate the request instead of sleeping in the test.
        if let Some(pending) = conn.pending_publish_auth.as_mut() {
            pending.requested_at = Instant::now() - Duration::from_secs(60);
        }
        assert!(
            conn.reap_timed_out_pending_auth(Duration::from_secs(30)),
            "the timed-out request must report itself reaped"
        );
        assert!(!conn.has_pending_authorization());

        // While the reap's seal holds, a replacement request is denied
        // outright instead of claiming the freed slot.
        conn.handle_command(publish_buf("replacement").as_slice())
            .unwrap();
        assert!(
            !conn.has_pending_authorization(),
            "the sealed slot must not be refillable"
        );
        assert!(!conn.current_stream.as_ref().unwrap().is_publishing);

        // The stale completion for the reaped request stays inert: it must not
        // authorize the replacement that tried to take its place...
        conn.complete_publish_authorization(1, true).unwrap();
        assert!(!conn.current_stream.as_ref().unwrap().is_publishing);

        // ...and must not lift the seal either: the reap is terminal for this
        // connection, so even a genuinely fresh request is still denied.
        assert!(
            conn.publish_auth_sealed,
            "a late completion must not clear the reap's seal"
        );
        conn.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Allow);
        conn.handle_command(publish_buf("replacement").as_slice())
            .unwrap();
        assert!(
            !conn.current_stream.as_ref().unwrap().is_publishing,
            "a reaped connection must never admit a new publish"
        );
        assert!(conn.publish_auth_sealed);
    }

    #[test]
    fn a_late_completion_after_the_reap_does_not_unseal_the_slot() {
        // Rewritten (round 9): the reap is terminal for the connection, so the
        // host's late answer for a reaped request applies to nothing and leaves
        // the seal set -- the slot stays closed for the rest of this
        // connection's life instead of being reopened for a fresh decision.
        let mut conn = app_conn();
        conn.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 1 });
        conn.handle_command(publish_buf("s").as_slice()).unwrap();
        if let Some(pending) = conn.pending_publish_auth.as_mut() {
            pending.requested_at = Instant::now() - Duration::from_secs(60);
        }
        conn.reap_timed_out_pending_auth(Duration::from_secs(30));
        assert!(!conn.has_pending_authorization());

        conn.complete_publish_authorization(1, false).unwrap();
        assert!(!conn.current_stream.as_ref().unwrap().is_publishing);
        assert!(
            conn.publish_auth_sealed,
            "a late completion after the reap must not lift the seal"
        );

        conn.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Allow);
        conn.handle_command(publish_buf("s").as_slice()).unwrap();
        assert!(
            !conn.current_stream.as_ref().unwrap().is_publishing,
            "no new publish may be admitted after the reap"
        );
    }

    #[test]
    fn a_late_play_completion_after_the_reap_does_not_unseal_the_slot() {
        // Play-side mirror of the test above.
        let mut conn = app_conn();
        conn.on_play_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 1 });
        conn.handle_command(play_buf("s").as_slice()).unwrap();
        if let Some(pending) = conn.pending_play_auth.as_mut() {
            pending.requested_at = Instant::now() - Duration::from_secs(60);
        }
        assert!(
            conn.reap_timed_out_pending_auth(Duration::from_secs(30)),
            "the timed-out play request must report itself reaped"
        );
        assert!(!conn.has_pending_authorization());
        assert!(!conn.current_stream.as_ref().unwrap().is_playing);

        conn.complete_play_authorization(1, true).unwrap();
        assert!(
            conn.play_auth_sealed && !conn.current_stream.as_ref().unwrap().is_playing,
            "a late completion after the reap must not lift the play seal"
        );

        conn.on_play_auth_cb = Some(|_, _, _| AuthorizationResult::Allow);
        conn.handle_command(play_buf("s").as_slice()).unwrap();
        assert!(
            !conn.current_stream.as_ref().unwrap().is_playing,
            "no new play may be admitted after the reap"
        );
    }

    #[test]
    fn duplicate_completion_without_a_reap_stays_a_harmless_no_op() {
        // The reap's terminal seal must not leak into a connection the reap
        // never touched: a duplicate completion stays the documented no-op and
        // the slot remains usable for a fresh decision.
        let mut conn = app_conn();
        conn.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 1 });
        conn.handle_command(publish_buf("first").as_slice())
            .unwrap();

        conn.complete_publish_authorization(1, true).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_publishing);
        conn.complete_publish_authorization(1, false).unwrap();
        assert!(
            conn.current_stream.as_ref().unwrap().is_publishing,
            "a duplicate completion must not re-deny an allowed publish"
        );
        assert!(!conn.publish_auth_sealed);

        conn.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 2 });
        conn.handle_command(publish_buf("second").as_slice())
            .unwrap();
        assert!(
            conn.has_pending_authorization(),
            "without a reap, a new request must still start a fresh decision"
        );
        conn.complete_publish_authorization(2, true).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_publishing);

        conn.on_play_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 1 });
        conn.handle_command(play_buf("s").as_slice()).unwrap();
        conn.complete_play_authorization(1, true).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_playing);
        conn.complete_play_authorization(1, false).unwrap();
        assert!(
            conn.current_stream.as_ref().unwrap().is_playing,
            "a duplicate play completion must not re-deny an allowed play"
        );
        assert!(!conn.play_auth_sealed);
    }

    #[test]
    fn media_stops_flowing_while_a_republish_is_pending() {
        let mut conn = app_conn();
        conn.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Allow);
        conn.handle_command(publish_buf("first").as_slice())
            .unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_publishing);

        conn.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 1 });
        conn.handle_command(publish_buf("second").as_slice())
            .unwrap();
        assert!(conn.has_pending_authorization());
        assert!(
            conn.current_stream.as_ref().unwrap().is_publishing,
            "is_publishing is left set from the prior Allow while the rename is pending"
        );

        conn.handle_media_frame(1, FrameType::Video, 0, &[0x17, 0, 0, 0, 0], None)
            .unwrap();
        assert!(
            conn.pending_relay.is_empty(),
            "media must not relay while a re-authorization decision is in flight"
        );

        conn.complete_publish_authorization(1, true).unwrap();
        conn.handle_media_frame(1, FrameType::Video, 0, &[0x17, 0, 0, 0, 0], None)
            .unwrap();
        assert_eq!(conn.pending_relay.len(), 1);
    }

    #[test]
    fn metadata_stops_relaying_while_a_republish_is_pending() {
        fn on_metadata() -> Vec<u8> {
            let mut buf = crate::buffer::Buffer::new();
            crate::amf::amf0::write_string(&mut buf, "onMetaData").unwrap();
            buf.as_slice().to_vec()
        }

        let mut conn = app_conn();
        conn.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Allow);
        conn.handle_command(publish_buf("first").as_slice())
            .unwrap();

        let payload = on_metadata();
        conn.handle_publisher_data_message(1, 0, &payload).unwrap();
        assert_eq!(
            conn.pending_relay.len(),
            1,
            "baseline: onMetaData relays on the authorized route"
        );

        conn.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 1 });
        conn.handle_command(publish_buf("second").as_slice())
            .unwrap();
        assert!(conn.has_pending_authorization());

        let before = conn.pending_relay.len();
        conn.handle_publisher_data_message(1, 0, &payload).unwrap();
        assert_eq!(
            conn.pending_relay.len(),
            before,
            "onMetaData must not relay under the old route while a rename is pending -- \
             every audio/video frame on that route is already dropped"
        );

        conn.complete_publish_authorization(1, true).unwrap();
        conn.handle_publisher_data_message(1, 0, &payload).unwrap();
        assert_eq!(
            conn.pending_relay.len(),
            before + 1,
            "relaying resumes once the new decision resolves"
        );
    }

    #[test]
    fn session_setup_timeout_exempts_pending_authorization() {
        let mut conn = app_conn();
        conn.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Pending { request_id: 1 });
        conn.handle_command(publish_buf("s").as_slice()).unwrap();
        assert!(conn.has_pending_authorization());

        conn.set_session_setup_started_for_test(Instant::now() - Duration::from_secs(20));
        assert!(
            !conn.session_setup_timed_out(),
            "a pending decision must not be reaped by the shorter generic setup timeout -- \
             reap_timed_out_pending_auth's own (longer) timeout governs it instead"
        );

        conn.complete_publish_authorization(1, false).unwrap();
        assert!(
            conn.session_setup_timed_out(),
            "once resolved, the normal setup timeout applies again"
        );
    }

    #[test]
    fn publish_auth_cb_takes_priority_over_legacy_bool_cb() {
        // When both the new and legacy callbacks are set, the three-state
        // callback decides -- a legacy `false` must not leak through once
        // the auth callback allows.
        let mut conn = app_conn();
        conn.on_publish_cb = Some(|_, _, _| false);
        conn.on_publish_auth_cb = Some(|_, _, _| AuthorizationResult::Allow);
        conn.handle_command(publish_buf("s").as_slice()).unwrap();
        assert!(conn.current_stream.as_ref().unwrap().is_publishing);
    }

    #[test]
    fn redact_url_query_hides_credentials_in_app_and_tc_url() {
        assert_eq!(redact_url_query("live?token=secret"), "live?<redacted>");
        assert_eq!(
            redact_url_query("rtmp://host/live?token=secret"),
            "rtmp://host/live?<redacted>"
        );
        assert_eq!(redact_url_query("live"), "live");
    }
}
