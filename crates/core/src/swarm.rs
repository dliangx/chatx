use crate::identity::DeviceIdentity;
use crate::message::{
    AudioPayload, ChatRequest, ChatResponse, FileAck, FileRequest, ImageAck, ImageRequest,
    VoiceAck, VoiceRequest,
};
use crate::moment::{PostRequest, PostResponse};
use anyhow::Result;
use libp2p::futures::StreamExt as _;
pub use libp2p::gossipsub::IdentTopic;
use libp2p::request_response::cbor::{self, Behaviour as Blob};
use libp2p::request_response::json::Behaviour as Chat;
use libp2p::request_response::{
    Config as RrConfig, Event as RrEvent, Message as RrMessage, ProtocolSupport, ResponseChannel,
};
use libp2p::swarm::NetworkBehaviour;
use libp2p::swarm::{StreamProtocol, SwarmEvent};
use libp2p::upnp::tokio::Behaviour as Upnp;
use libp2p::{Multiaddr, PeerId, Swarm, SwarmBuilder};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};

pub const TEXT_PROTOCOL: StreamProtocol = StreamProtocol::new("/chatx/text/1");
pub const MOMENT_PROTOCOL: StreamProtocol = StreamProtocol::new("/chatx/moment/1");
/// Binary (CBOR) voice-message transport. The CBOR codec serializes the
/// raw PCM payload as a compact byte-string — no base64 expansion, no JSON
/// envelope — so the on-wire size equals the clip size.
pub const VOICE_PROTOCOL: StreamProtocol = StreamProtocol::new("/chatx/voice/1");

/// TTL for cached peer multiaddrs (see [`KnownAddr`]). Generous relative to
/// the online-TTL (`ONLINE_TTL_MS` = 30s): a NAT mapping stays alive far
/// longer than the "is peer online" heuristic. 10 minutes is enough to ride
/// out a transient network blip and a typical app re-launch cycle, while
/// still forcing a directory re-resolve for genuinely stale mappings.
pub const ADDR_CACHE_TTL_MS: u64 = 10 * 60 * 1000;

/// Binary (CBOR) photo-message transport — raw image bytes as a byte-string.
pub const IMAGE_PROTOCOL: StreamProtocol = StreamProtocol::new("/chatx/image/1");

/// Binary (CBOR) document-file transport — raw file bytes (pdf/docx/xlsx/pptx) + sender basename as a byte-string.
pub const FILE_PROTOCOL: StreamProtocol = StreamProtocol::new("/chatx/file/1");

/// Hard ceiling for a single inbound (or outbound) voice request. ~64 MiB
/// covers the 5-minute capture cap (`MAX_FRAMES`, ~4.9 MB raw) with wide
/// margin while still bounding the receiver's read buffer.
const VOICE_REQ_MAX: u64 = 32 * 1024 * 1024;

/// Ceiling for a single inbound photo request. The app caps outbound images
/// at 50 MiB (`CHAT_IMAGE_MAX_BYTES`), so this must be larger to leave room
/// for CBOR framing — mirrors `FILE_REQ_MAX` (64 MiB) > `CHAT_FILE_MAX_BYTES` (50 MiB).
const IMAGE_REQ_MAX: u64 = 64 * 1024 * 1024;

/// Ceiling for one inbound document-file request (app-side caps picked files well below this; mirrors the wasm sandbox's `MAX_FILE_BYTES`).
const FILE_REQ_MAX: u64 = 64 * 1024 * 1024;

pub fn group_topic_name(group_id: &str) -> String {
    format!("/chatx/group/{}", group_id)
}

pub fn topic_to_group_id(topic: &str) -> Option<String> {
    let prefix = "/chatx/group/";
    topic
        .strip_prefix(prefix)
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
}

type AckWaker = oneshot::Sender<anyhow::Result<()>>;
type AckTable = std::collections::HashMap<u64, AckWaker>;
type AckPeers = std::collections::HashMap<PeerId, std::collections::HashSet<u64>>;

/// Insert an in-flight ack waiter keyed by `id` for `peer`. Caller already
/// holds both locks; this just keeps the two maps in sync.
fn ack_register(table: &mut AckTable, peers: &mut AckPeers, peer: PeerId, id: u64, tx: AckWaker) {
    table.insert(id, tx);
    peers.entry(peer).or_default().insert(id);
}

/// Remove a waiter by `id` on the success path. The caller resolves on the
/// response path (the receiver acking) where the peer is not needed. The
/// peer-index entry is left in place here and pruned lazily by
/// `ack_fail_peer`; the id is gone from `table` (the authoritative map) so a
/// stale index entry can never double-fire.
fn ack_remove(table: &mut AckTable, id: u64) -> Option<AckWaker> {
    table.remove(&id)
}

/// Fail every waiter addressed to `peer` in one sweep (transport teardown).
/// O(k) in the number of in-flight sends for that single peer — the whole
/// point of the peer index: previously the caller scanned the entire `table`
/// (O(total in-flight)) on every `OutboundFailure` event. Also prunes the
/// peer's index set in the same pass. `reason` is the human-readable why
/// (already formatted with the libp2p `error: Debug`) that every waiter in
/// the fan-out sees.
fn ack_fail_peer(
    table: &mut AckTable,
    peers: &mut AckPeers,
    peer: PeerId,
    reason: String,
) -> u32 {
    let ids = peers.remove(&peer).unwrap_or_default();
    let mut n = 0u32;
    for id in ids {
        if let Some(tx) = table.remove(&id) {
            let _ = tx.send(Err(anyhow::anyhow!("{reason}")));
            n += 1;
        }
    }
    n
}

#[derive(NetworkBehaviour)]
#[behaviour(prelude = "libp2p::swarm::derive_prelude")]
pub struct Net {
    pub upnp: Upnp,
    pub relay: libp2p::relay::client::Behaviour,
    /// `identify` exchanges observed local and external addresses with every
    /// connected peer on both the direct and relay transports. Critical for
    /// (a) the §A escalation path (`NewExternalAddrOfPeer` events fire when
    /// a peer advertises a new direct address) and (b) DCUtR, which needs to
    /// learn the peer's *observed public address* before it can coordinate
    /// a simultaneous QUIC open. Without `identify`, a peer on the other side
    /// of a NAT has no way for us to learn its public endpoint, so the
    /// relay→direct promotion paths can only fire once a heartbeat re-announce
    /// lands in the directory — which is why the chat app falls back to the
    /// relay and stays there.
    pub identify: libp2p::identify::Behaviour,
    /// DCUtR — coordinates relay→direct hole-punching. Once the relay
    /// circuit is up, `/libp2p/dcutr` runs over it: peers exchange observed
    /// public addresses (CONNECT) and clock offsets (SYNC), then dial each
    /// other's public UDP simultaneously (QUIC simultaneous-open does the
    /// actual punching). On success the connection is demoted from
    /// `/p2p-circuit` to a direct QUIC address automatically.
    pub dcutr: libp2p::dcutr::Behaviour,
    /// AutoNAT — dial-back probes to peer nodes that answer "can you see me?"
    /// with the address they actually connected on. Ground-truth reachability
    /// verdict: `Public(addr)` means an outside node dialed our advertised
    /// candidate successfully (EIM-friendly NAT / UPnP / public), `Private`
    /// means every probe was refused (symmetric NAT, UDP blocked, CGNAT).
    /// Combined with the dual-socket STUN fingerprint in [`crate::stun`] this
    /// tells the caller which hole-punching matrix cell it sits in — see
    /// `endpoints_with_egress` for how the two signals are fused.
    pub autonat: libp2p::autonat::Behaviour,
    pub chat: Chat<ChatRequest, ChatResponse>,
    pub group: libp2p::gossipsub::Behaviour,
    // libp2p ping keeps the muxed TCP connection alive across idle periods:
    // a ping sub-stream is exchanged every 15s on every established connection,
    // so NAT / host firewalls don't time out a dormant yamux session. Without
    // it, an otherwise-idle P2P session gets reaped by the peer's NAT after a
    // few seconds — the exact "CONNECTED then DISCONNECTED" symptom we fixed.
    pub ping: libp2p::ping::Behaviour,
    /// Binary (CBOR) post-sync channel — carries raw image bytes and small
    /// request/response frames (see `moment.rs`). Uses libp2p's built-in CBOR
    /// codec so `Vec<u8>` serializes as a compact byte-string (no base64).
    pub blob: Blob<PostRequest, PostResponse>,
    /// Binary (CBOR) voice-message channel — carries the raw s16le PCM clip as
    /// a compact byte-string. Kept separate from `blob` (moment sync) so the
    /// codec type parameters and per-protocol size limits stay distinct.
    pub voice: Blob<VoiceRequest, VoiceAck>,
    /// Binary (CBOR) photo-message channel — carries raw image bytes.
    pub image: Blob<ImageRequest, ImageAck>,
    /// Binary (CBOR) document-file channel — carries raw file bytes + name.
    pub file: Blob<FileRequest, FileAck>,
}

#[derive(Debug, Clone)]
pub enum ChatEvent {
    Text {
        peer: PeerId,
        req: ChatRequest,
    },

    Audio {
        peer: PeerId,
        rate: u32,
        ch: u32,
        data: Vec<u8>,
    },

    /// Persistent voice message received from a peer. The application layer is
    /// expected to write `data` (s16le PCM) to disk and then call
    /// [`crate::Client::persist_voice`] to record it into the chat store.
    Voice {
        peer: PeerId,
        rate: u32,
        ch: u32,
        data: Vec<u8>,
        duration_ms: u64,
        /// Sender-local stable message id (the `messages.id`) — for
        /// receiver-side dedup of re-sends (mirrors text's `client_id`).
        client_id: Option<u64>,
    },

    /// Persistent photo message received from a peer. The application layer is
    /// expected to write `data` (image bytes) to disk and call
    /// [`crate::Client::persist_image`] to record it into the chat store, and
    /// only **then** call [`crate::Client::ack_image`] so the sender's "sent"
    /// badge is confirmed after the photo is durably persisted. `id` tags this
    /// inbound message — pair it with the sender to send the acknowledgement.
    Image {
        peer: PeerId,
        data: Vec<u8>,
        id: u64,
        /// Sender-local stable message id — for receiver-side dedup.
        client_id: Option<u64>,
    },

    /// Persistent document file (pdf/docx/xlsx/pptx) received from a peer; `name` = sender's basename — the app writes `data` to disk and records the row via [`crate::Client::persist_file`].
    File {
        peer: PeerId,
        name: String,
        data: Vec<u8>,
        /// Sender-local stable message id — for receiver-side dedup.
        client_id: Option<u64>,
    },

    Webrtc {
        peer: PeerId,
        json: String,
    },
    Acked {
        id: u64,
        e2e: String,
    },
    Discovered {
        peer: PeerId,
        addr: Multiaddr,
    },
    SendFailed {
        peer: PeerId,
        reason: String,
    },
    Connected(PeerId),
    Disconnected(PeerId),
    /// A dial for `peer` was just issued. The app can flip the chat status
    /// dot to "dialing" (grey + pulsing) immediately, instead of waiting for
    /// the eventual `Connected` / `DialFailed` (which may take seconds).
    Dialing(PeerId),
    /// A previously-issued dial for `peer` definitively failed (all
    /// candidate addrs exhausted, transport error, handshake timeout…). The
    /// dot should drop out of "dialing" back to `""` (red) / `relay` /
    /// `direct` as appropriate.
    DialFailed(PeerId),
    Listening(Multiaddr),
    /// An external (NAT-traversable) address has been confirmed for this
    /// device — e.g. a UPnP-mapped public IP, or a reserved relay-circuit
    /// address. The application should re-announce endpoints to the directory
    /// (heartbeat) now so remote peers can dial it.
    ExternalAddrConfirmed {
        address: Multiaddr,
    },
    /// AutoNAT flipped its reachability verdict. `Public(addr)` means an
    /// outside node dialed us back successfully; `Private` means every probe
    /// was refused. The app can flip the NAT badge on settings / log an
    /// informational line. `addr` is `None` for Private.
    NatStatus {
        public: Option<Multiaddr>,
    },
    GroupPacket {
        topic: String,
        from: PeerId,
        data: Vec<u8>,
    },

    GroupMail {
        topic: String,
        from: PeerId,
        data: Vec<u8>,
        seq: u64,
    },
    GroupPeerSubscribed {
        peer: PeerId,
        topic: String,
    },
    GroupPeerUnsubscribed {
        peer: PeerId,
        topic: String,
    },
    /// A friend-related event fanned out from the signaling server via the
    /// long-poll `Notice` channel. `from_peer` is the acting device (or the
    /// *counterparty's* device for `fr_accept`/`fr_reject` — the recipient of
    /// the long-poll must map this back to themselves via the `kind` and
    /// `peer` username resolution); `kind` is one of `"fr_inquire"`,
    /// `"fr_accept"`, `"fr_reject"`; `payload` is the raw JSON `Value` from
    /// the server, with at least an `actor_user` key (the counter-party's
    /// username). The UI layer owns the state update — this crate simply
    /// forwards the notice.
    FriendAction {
        from_peer: String,
        kind: String,
        payload: serde_json::Value,
    },
    /// A user's profile (nickname / bio / research / avatar) has changed.
    /// The application should fetch the latest profile from the directory
    /// (via `dir().fetch_profile(&user)`) and refresh any contact / group /
    /// chat-header views that display it. `user` is the counterparty's
    /// username (the account id, 1:1 with the user).
    ProfileUpdate {
        user: String,
    },
    /// A group's metadata (display name and/or member in-group nicknames)
    /// changed. The application should re-pull the group via
    /// `dir().resolve_group(&group_id)` and refresh the chat-list title +
    /// group member list. `group_id` is the group's id.
    GroupMetaChanged {
        group_id: String,
    },
}

pub enum Cmd {
    /// Send a moment/post frame over the binary CBOR channel and wait for
    /// the matching `PostResponse` (resolved by `id`). The serving side is
    /// handled directly by this crate's `swarm_loop` (serving its own
    /// `social_posts` + local media files), so the app layer never touches
    /// the wire.
    SendBlob {
        peer: PeerId,
        req: crate::moment::PostRequest,
        ack_tx: oneshot::Sender<anyhow::Result<crate::moment::PostResponse>>,
    },
    Connect {
        peer: PeerId,
        addr: Multiaddr,
    },
    /// Register every candidate address for a peer and issue a single
    /// `swarm.dial(peer)`; libp2p then dials the candidates **in parallel**
    /// (multi-addr failover) and reports `ConnectionEstablished` for whichever
    /// one wins. Used by the DM send path so the worst case is one dial+send
    /// window (~6 + 8 s) instead of N×(dial+send) windows as when callers
    /// used to issue `Connect` + `SendText` per candidate address.
    Dial {
        peer: PeerId,
        addrs: Vec<Multiaddr>,
    },
    SendText {
        peer: PeerId,
        from: String,
        e2e: String,
        text: String,
        ack_tx: Option<oneshot::Sender<anyhow::Result<()>>>,
        /// Stable sender-local message id, carried on the wire for receiver-side
        /// dedup of redeliveries. `None` = not dedup-eligible (legacy / fire-and-forget).
        client_id: Option<u64>,
    },
    SendAudio {
        peer: PeerId,
        from: String,
        e2e: String,
        rate: u32,
        ch: u32,
        data: Vec<u8>,
    },
    /// Send a persistent voice *message*. The peer responds with the standard
    /// chat ack (resolved via `ack_tx`). The sender is expected to have
    /// already written the clip to local disk before calling this — the
    /// network only carries the PCM bytes.
    SendVoice {
        peer: PeerId,
        from: String,
        e2e: String,
        rate: u32,
        ch: u32,
        duration_ms: u64,
        data: Vec<u8>,
        ack_tx: Option<oneshot::Sender<anyhow::Result<()>>>,
        /// Stable sender-local message id for receiver-side dedup (mirrors
        /// `SendText::client_id`). `None` = not dedup-eligible (legacy).
        client_id: Option<u64>,
    },
    /// Send a persistent photo *message*. The peer responds with the standard
    /// ack (resolved via `ack_tx`). The sender writes the image to local disk
    /// before calling this — the network carries the raw image bytes.
    SendImage {
        peer: PeerId,
        from: String,
        data: Vec<u8>,
        ack_tx: Option<oneshot::Sender<anyhow::Result<()>>>,
        /// Stable sender-local message id for receiver-side dedup.
        client_id: Option<u64>,
    },
    /// Acknowledge an inbound photo: the app has durably written the image and
    /// persisted its row, so we may now tell the sender it is "sent". Replies
    /// the `ImageAck` on the retained inbound channel (see
    /// [`Running::pending_inbound_image`]).
    AckImage {
        peer: PeerId,
        id: u64,
    },
    /// Send a document file (pdf/docx/xlsx/pptx); `name` = sender's basename (persisted/shown at the receiver); same peer-ack lifecycle as [`Cmd::SendImage`].
    SendFile {
        peer: PeerId,
        from: String,
        name: String,
        data: Vec<u8>,
        ack_tx: Option<oneshot::Sender<anyhow::Result<()>>>,
        /// Stable sender-local message id for receiver-side dedup.
        client_id: Option<u64>,
    },
    SendWebrtc {
        peer: PeerId,
        from: String,
        e2e: String,
        payload: String,
    },
    GroupKeyDirect {
        peer: PeerId,
        from: String,
        e2e: String,
        group_id: String,
        sealed: String,
        /// Optional ack waiter. When set, the `Response` for our request id
        /// resolves this on the libp2p request/response channel (same mechanism
        /// as `Cmd::SendText`). Needed so the group-key inviter can wait for
        /// the recipient to actually receive the invite — the pre-fix
        /// fire-and-forget race against `Cmd::Dial` meant a device that hadn't
        /// finished dialing yet silently lost the invite.
        ack_tx: Option<oneshot::Sender<anyhow::Result<()>>>,
    },
    GroupSubscribe {
        group_id: String,
    },
    GroupUnsubscribe {
        group_id: String,
    },
    GroupPublish {
        topic: IdentTopic,
        data: Vec<u8>,
    },
    ReserveRelay {
        relay_peer: PeerId,
        relay_addr: Multiaddr,
    },
    /// Tear down every connection to this peer (and drop the ping handler
    /// that was keeping those conns alive). Used when a user leaves a group
    /// chat after the "grace" period, so we stop maintaining NAT mappings
    /// for members we no longer need to reach.
    Disconnect {
        peer: PeerId,
    },
}

#[derive(Clone)]
pub struct Running {
    pub cmd_tx: mpsc::UnboundedSender<Cmd>,
    pub listen_addrs: Arc<Mutex<Vec<Multiaddr>>>,
    pub my_peer_id: PeerId,
    pub     pending_acks: Arc<Mutex<HashMap<u64, oneshot::Sender<anyhow::Result<()>>>>>,
    /// Index on `pending_acks` keyed by `PeerId` → request ids in flight.
    /// `OutboundFailure { peer }` needs to fail *every* waiter addressed to
    /// that peer in one sweep. Without this index we would scan the whole
    /// ack map on every transport failure (O(total-in-flight) per event);
    /// with the index the sweep is O(k) where k is the number of in-flight
    /// sends on *that* peer — usually 1. Insert/remove must keep both maps in
    /// sync; see the `SendText`/`SendVoice`/... cmd handlers and the matching
    /// `Response`/`OutboundFailure` arms below.
    pub pending_ack_peers: Arc<Mutex<HashMap<PeerId, std::collections::HashSet<u64>>>>,
    /// Inbound photo channels awaiting the app's "ack after persist" reply.
    /// Keyed by inbound `ImageRequest::id` -> `(sender, channel, received_at)`.
    /// The channel is kept (not acked on receipt) so the app can send the
    /// `ImageAck` only once the image + its row are durably persisted. Entries
    /// expire so a crashed app can't leak channels — the sender then times out.
    pub pending_inbound_image:
        Arc<Mutex<HashMap<u64, (PeerId, ResponseChannel<ImageAck>, std::time::Instant)>>>,
    /// In-flight binary (moment) request waiters, keyed by `PostRequest::id`.
    pub pending_blobs: Arc<Mutex<HashMap<u64, (PeerId, oneshot::Sender<anyhow::Result<crate::moment::PostResponse>>)>>>,
    /// Shared pool over the local SQLite db, used by the serving side of the
    /// moment channel to read our own `social_posts` on inbound requests.
    pub pool: Option<sqlx::SqlitePool>,
    pub connected: Arc<Mutex<HashMap<PeerId, u32>>>,
    pub dial_backoff: Arc<Mutex<HashMap<String, (u64, u32)>>>,
    pub dial_fail_log: Arc<Mutex<HashMap<String, u64>>>,
    /// Last relay->direct escalation attempt per peer (ms since epoch). Cooldown
    /// guard so a flapping peer isn't re-dialed on every connection event.
    pub escalation_last: Arc<Mutex<HashMap<PeerId, u64>>>,
    pub relays: Arc<Mutex<Vec<(PeerId, Multiaddr)>>>,
    /// Cached peer multiaddrs (keyed by `PeerId`). Written whenever a
    /// `ConnectionEstablished` or `NewExternalAddrOfPeer` event fires for a
    /// peer; read synchronously by `try_send_dm_once` to skip the
    /// `GET /v1/devices/{id}` directory round-trip. Entries expire via
    /// `ADDR_CACHE_TTL_MS`; lazy-evicted on read (no background reaper).
    pub known_addrs: Arc<Mutex<HashMap<PeerId, KnownAddr>>>,
    pub injected: mpsc::UnboundedSender<ChatEvent>,
    /// Live direct-transport connections (QUIC/TCP LAN/internet) per peer,
    /// counted from `ConnectionEstablished`/`ConnectionClosed` events — the
    /// `endpoint` field on each event is the actual path that connection runs
    /// over, which is the only unambiguous classifier (libp2p dials many
    /// addresses in parallel for one peer, so "the address we tried to dial"
    /// does not say which one carried the traffic). A non-zero count means at
    /// least one direct link is up → the chat dot is green.
    pub link_direct: Arc<Mutex<HashMap<PeerId, u32>>>,
    /// Live relay-circuit connections per peer — same classification source as
    /// `link_direct`. A non-zero count (with zero direct) means the peer is
    /// reachable but only via the relay → the chat dot is yellow.
    pub link_relay: Arc<Mutex<HashMap<PeerId, u32>>>,
    /// Consecutive ping timeouts per live connection (`ConnectionId` → count).
    /// libp2p 0.56's ping behaviour does NOT drop a failing connection — it
    /// only emits a `Failure` per timeout — so we track the run here and
    /// `close_connection` once it crosses `PING_FAIL_DROP_THRESHOLD`. The
    /// matching `ConnectionClosed` then clears the stale `connected` /
    /// `link_*` counts that otherwise keep the status dot green/blue on a
    /// half-open (zombie) link, and `dial_and_wait` is no longer short-circuited.
    pub ping_fails: Arc<Mutex<HashMap<libp2p::swarm::ConnectionId, u32>>>,
    /// Consecutive send-ack failures per peer. The ping probe (`ping_fails`
    /// above) is the passive backstop; this is the *active* fast path — if the
    /// peer claims to be connected (green/blue dot) but our sends keep timing
    /// out without an ack, the link is wedged and `dial_and_wait` keeps
    /// short-circuiting on the stale `connected` count. Once this crosses
    /// `SEND_FAIL_RESET_THRESHOLD` the DM path issues `Cmd::Disconnect` + clears
    /// the `known_addrs` cache so the next send tears the zombie down and
    /// redials fresh from the directory. Reset to zero on any successful ack.
    pub send_fails: Arc<Mutex<HashMap<PeerId, u32>>>,
    /// Live AutoNAT reachability verdict (`true` = outside node dialed us,
    /// `false` = private/blocked/unknown). Written from `swarm_loop` on
    /// `Autonat(StatusChanged)` events, read synchronously by the directory
    /// announce path (`endpoints_with_egress`) to decide whether our STUN
    /// public-IP candidate is *trustworthy* — a symmetric NAT also produces a
    /// public IP via STUN, but peers can never dial it.
    pub nat_public: Arc<std::sync::atomic::AtomicBool>,
    /// Peers with a dial in flight (a `swarm.dial` issued but not yet
    /// established or failed). Presence == "connecting / hole-punching in
    /// progress" (grey + pulsing dot). Added in `Cmd::Connect`, cleared once the
    /// connection is established or the dial errors out.
    pub dialing: Arc<Mutex<std::collections::HashSet<PeerId>>>,
    /// Confirmed-Approved peers, in the sense of "we have (had) a live P2P
    /// connection with them whose E2E handshake completed". This is a *sufficient*
    /// proxy for "directory-Approved": the only way to complete the E2E
    /// handshake and bring a stream up against a peer is for both sides to have
    /// mutually approved each other (the receiver-side friend-approval gate
    /// rejects peers that aren't in their approved set, and the handshake
    /// would not otherwise complete with a fresh keypair).
    ///
    /// Written from `ConnectionEstablished` (add on every event — the set is
    /// monotone within a process lifetime). The `local_dm_devices` hot path
    /// uses it as the local filter: `local_devices ∩ Approved ∩ (live or not)`
    /// gives us a "guaranteed Approved, zero HTTP" fan-out list.
    ///
    /// Monotone-by-design (no removal) so a peer that is currently offline is
    /// still deliverable via the offline redelivery path.
    pub approved: Arc<Mutex<std::collections::HashSet<PeerId>>>,
    /// In-flight marks for a media (voice/image/file) send, keyed
    /// `(msg_id, peer_base58)` → `Instant` of when the live send started.
    /// Primary guard against the "media received twice" race: while a live
    /// `send_*_cmd` + `media_delivered` pair is in flight for this (msg, peer),
    /// the background redelivery loop MUST defer — firing the same payload to
    /// the same device again would be a real duplicate bubble (image's ack is
    /// deferred by the receiver's "persist-then-ack_image" pattern, so the
    /// live send is in flight for seconds; file/voice ack immediately).
    ///
    /// A timestamp on each entry means a panicked task (which skips the
    /// `media_release`) can't wedged the pair forever: the redelivery loop
    /// treats entries older than `MEDIA_CLAIM_TTL` as stale and re-dispatches,
    /// at which point the receiver-side dedup (a backstop, see
    /// `media_inbound_fresh`) drops any true duplicate.
    pub media_inflight: Arc<Mutex<std::collections::HashMap<(i64, String), std::time::Instant>>>,
}

/// True if `addr` is a local/loopback endpoint or one of our own advertised
/// listen addresses (e.g. a sibling device on this host, or a stale self
/// endpoint left in the directory) — dialing it would loop back to ourselves.
fn is_own_address(addr: &Multiaddr, running: &Running) -> bool {
    use libp2p::multiaddr::Protocol;
    for p in addr.iter() {
        match p {
            Protocol::Ip4(ip) => {
                if ip.is_loopback() {
                    return true;
                }
            }
            Protocol::Ip6(ip) => {
                if ip.is_loopback() {
                    return true;
                }
            }
            _ => {}
        }
    }
    running
        .listen_addrs
        .lock()
        .unwrap()
        .iter()
        .any(|a| a == addr)
}

/// True when `addr` carries a `/p2p-circuit` segment — i.e. it is a
/// relay-tunneled route rather than a direct transport path.
fn is_relayed(addr: &Multiaddr) -> bool {
    addr.iter()
        .any(|c| matches!(c, libp2p::multiaddr::Protocol::P2pCircuit))
}

/// Classify a [`libp2p::core::connection::ConnectedPoint`] from a swarm event:
/// `true` means the live transport is a relay circuit, `false` means a direct
/// transport.
fn is_endpoint_relayed(endpoint: &libp2p::core::connection::ConnectedPoint) -> bool {
    use libp2p::core::connection::ConnectedPoint;
    match endpoint {
        ConnectedPoint::Dialer { address, .. } => is_relayed(address),
        ConnectedPoint::Listener {
            local_addr,
            send_back_addr,
        } => is_relayed(local_addr) || is_relayed(send_back_addr),
    }
}

/// Where a known peer address came from. Useful for logs + future policy
/// (e.g. we may later prefer `Dialed` over `Advertised`, or vice versa).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddrSource {
    /// We dialed the peer using this address and got a working connection —
    /// strongest confidence.
    Dialed,
    /// The peer advertised this address to us (identify / mDNS / hole-punch
    /// escalation). Slightly less proven, but often fresher.
    Advertised,
}

/// A peer's known-reachable multiaddr (with the trailing `/p2p/<id>`
/// component stripped, so the value can be handed straight back to
/// `swarm.dial`). Cached in [`Running::known_addrs`] so subsequent DM
/// deliveries skip the `GET /v1/devices/{id}` directory round-trip.
///
/// See `lib.rs`: `try_send_dm_once` reads this first and only falls through
/// to an HTTP directory resolve on a miss (or TTL expiry).
#[derive(Debug, Clone)]
pub struct KnownAddr {
    /// Base multiaddr, e.g. `/ip4/1.2.3.4/tcp/4001` or
    /// `/ip4/1.2.3.4/tcp/4001/quic-v1`. No trailing `/p2p/<peer_id>` —
    /// `libp2p::swarm::dial` re-appends it for us.
    pub addr: Multiaddr,
    /// Wall-clock (ms since epoch) when the address was learned. Compared
    /// against `ADDR_CACHE_TTL_MS` on read.
    pub at_ms: u64,
    pub source: AddrSource,
}

/// Split `full` at the first `/p2p/<peer>` segment, returning `(base, peer)`.
/// `base` is everything *before* that segment (a valid, dialable multiaddr);
/// `peer` is the peer id. When `full` has no `/p2p` component, the original
/// address is returned as the base and `peer` is `None`.
///
/// Splitting at the *first* `/p2p/` (rather than the last) is important for
/// relay circuit addresses like
/// `/ip4/relay/tcp/1883/p2p/<relay_peer>/p2p-circuit/p2p/<me>`: the dialable
/// base is the relay host — `/ip4/relay/tcp/1883` — and the rest is the
/// circuit reservation path we do not want to retain.
pub fn strip_p2p_suffix(full: &Multiaddr) -> (Multiaddr, Option<PeerId>) {
    let mut base = Multiaddr::empty();
    for p in full.iter() {
        match p {
            libp2p::multiaddr::Protocol::P2p(id) => return (base, Some(id)),
            other => base.push(other),
        }
    }
    (base, None)
}

pub fn split_relay_addr(full: &Multiaddr) -> Option<(PeerId, Multiaddr)> {
    let mut base = Multiaddr::empty();
    for p in full.iter() {
        match p {
            libp2p::multiaddr::Protocol::P2p(peer) => return Some((peer, base)),
            other => base.push(other),
        }
    }
    None
}

/// Parse a list of full relay multiaddr strings (as returned by the
/// directory's `GET /v1/relays`, or the `CHATX_RELAYS` env var) into
/// `(relay_peer_id, dialable_base)` pairs. Malformed or non-relay entries
/// are skipped with a debug log.
pub fn parse_relay_strings(specs: &[String]) -> Vec<(PeerId, Multiaddr)> {
    let mut out = Vec::new();
    for s in specs {
        match s.parse::<Multiaddr>() {
            Ok(addr) => match split_relay_addr(&addr) {
                Some(pair) => out.push(pair),
                None => tracing::debug!("[relay] {:?} has no /p2p/... component; ignored", s),
            },
            Err(e) => tracing::debug!("[relay] {s:?}: {e}"),
        }
    }
    out
}

fn parse_relay_env() -> Vec<(PeerId, Multiaddr)> {
    let spec: std::collections::BTreeSet<String> = std::env::var("CHATX_RELAYS")
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let mut out = Vec::new();
    for s in spec {
        match s.parse::<Multiaddr>() {
            Ok(addr) => match split_relay_addr(&addr) {
                Some(pair) => out.push(pair),
                None => tracing::debug!("[relay] {s} has no /p2p/.../ component; ignored"),
            },
            Err(e) => tracing::debug!("[relay] {s}: {e}"),
        }
    }
    out
}

pub const MAX_DIALS_PER_TICK: usize = 64;
pub const DIAL_BACKOFF_BASE_MS: u64 = 10_000;
pub const DIAL_BACKOFF_MAX_MS: u64 = 300_000;
pub const FAIL_LOG_REPEAT_MS: u64 = 60_000;
// DM-specific reconnection backoff. The group-dial backoff above (base 10s) is
// deliberate for chatty fan-out, but for a pair of actively-interacting users a
// 10s no-retry window is user-visible, so reconnection of a dropped DM peer
// uses a smaller base / cap (exponential: 2s, 4s, 8s, ... capped at 60s).
// `DIAL_BACKOFF_DUR` is the per-attempt window a single dial must outlive: it
// covers libp2p's internal multi-addr failover (~5s) so an in-flight dial isn't
// abandoned before its handshake lands (was 6000ms inline, now a shared const).
pub const DM_RECONNECT_BASE_MS: u64 = 2_000;
pub const DM_RECONNECT_MAX_MS: u64 = 60_000;
pub const DIAL_BACKOFF_DUR: std::time::Duration = std::time::Duration::from_secs(6);
/// Consecutive ping timeouts on a single connection before we declare it a
/// zombie (half-open: the kernel thinks it's up but no packets get through).
/// libp2p 0.56's ping behaviour does NOT auto-drop a failing connection — it
/// only emits a `Failure` per timeout — so we track the run here and
/// `close_connection` ourselves once it crosses this threshold. Two failures
/// × 20 s timeout ≈ 40 s of liveness before we tear the link down; the matching
/// `ConnectionClosed` then clears the stale `connected` / `link_*` counts that
/// otherwise keep the status dot green/blue on a dead link.
pub const PING_FAIL_DROP_THRESHOLD: u32 = 2;
/// Consecutive send-ack failures (peer "connected" per the count, but no ack)
/// before the DM path force-resets: `Cmd::Disconnect` + `known_addrs` clear, so
/// the next send tears the zombie link down and redials from the directory.
/// Three failures × 8 s ack timeout ≈ 24 s of a genuinely dead link before we
/// escalate — low enough to unstick the user quickly, high enough that a single
/// transient network blip does not nuke a healthy connection.
pub const SEND_FAIL_RESET_THRESHOLD: u32 = 3;

pub type EventRx = mpsc::UnboundedReceiver<ChatEvent>;

pub async fn boot(
    device: &DeviceIdentity,
    pool: Option<sqlx::SqlitePool>,
) -> Result<(Arc<Running>, mpsc::UnboundedReceiver<ChatEvent>)> {
    let my_peer = device.peer_id();
    let gossip_cfg = libp2p::gossipsub::ConfigBuilder::default()
        .allow_self_origin(true)
        // Group voice clips / photos travel on the gossipsub group topic; the
        // stock 1 MiB cap would reject them. Match the DM voice/photo channel
        // budget so a clip/image that fits a DM also fits a group broadcast.
        .max_transmit_size(IMAGE_REQ_MAX as usize)
        .build()
        .map_err(|e| anyhow::anyhow!("gossipsub config: {e}"))?;
    // JSON channel is for small control frames (text / webrtc / realtime audio)
    // — its stock 1 MiB request cap is plenty, so we keep the default codec.
    // Large voice clips travel on the dedicated binary (CBOR) `voice` channel
    // below, whose request cap is raised to fit a full clip.
    let chat: Chat<ChatRequest, ChatResponse> = Chat::new(
        [(TEXT_PROTOCOL, ProtocolSupport::Full)],
        RrConfig::default(),
    );
    // Binary (CBOR) moment channel. The stock codec caps requests at 1 MiB and
    // responses at 10 MiB, and `read_response` truncates silently at the cap —
    // a post image larger than the cap arrives truncated and fails to decode
    // (`Eof { name: "u64" }` on every endpoint, deterministically). Post photos
    // can be as large as chat photos (the app caps those at 50 MiB), so raise
    // both caps to IMAGE_REQ_MAX (64 MiB) — mirroring the DM image channel —
    // and give large uploads a generous round-trip budget like the file channel
    // (the stock 10 s request timeout trips on slow/relay paths).
    let blob: Blob<PostRequest, PostResponse> = {
        let codec = cbor::codec::Codec::<PostRequest, PostResponse>::default()
            .set_request_size_maximum(IMAGE_REQ_MAX)
            .set_response_size_maximum(IMAGE_REQ_MAX);
        let cfg = RrConfig::default().with_request_timeout(std::time::Duration::from_secs(120));
        Blob::with_codec(codec, [(MOMENT_PROTOCOL, ProtocolSupport::Full)], cfg)
    };
    // Binary (CBOR) voice channel. `Vec<u8>` serializes as a compact byte-string
    // (no base64 / JSON), and we raise the request cap to fit a full clip — the
    // stock 1 MiB default would truncate longer recordings and drop the stream.
    let voice: Blob<VoiceRequest, VoiceAck> = {
        let codec = cbor::codec::Codec::<VoiceRequest, VoiceAck>::default()
            .set_request_size_maximum(VOICE_REQ_MAX)
            .set_response_size_maximum(10 * 1024 * 1024);
        Blob::with_codec(codec, [(VOICE_PROTOCOL, ProtocolSupport::Full)], RrConfig::default())
    };
    // Binary (CBOR) photo channel — raw image bytes, capped like voice.
    let image: Blob<ImageRequest, ImageAck> = {
        let codec = cbor::codec::Codec::<ImageRequest, ImageAck>::default()
            .set_request_size_maximum(IMAGE_REQ_MAX)
            .set_response_size_maximum(10 * 1024 * 1024);
        Blob::with_codec(codec, [(IMAGE_PROTOCOL, ProtocolSupport::Full)], RrConfig::default())
    };
    // Binary (CBOR) document-file channel — raw file bytes + name. Files can be
    // large and peers may relay, so allow a generous 120s for the request→ack
    // round trip (the rr default is 10s, which trips on slow/relay paths).
    let file: Blob<FileRequest, FileAck> = {
        let codec = cbor::codec::Codec::<FileRequest, FileAck>::default()
            .set_request_size_maximum(FILE_REQ_MAX)
            .set_response_size_maximum(10 * 1024 * 1024);
        let cfg = RrConfig::default().with_request_timeout(std::time::Duration::from_secs(120));
        Blob::with_codec(codec, [(FILE_PROTOCOL, ProtocolSupport::Full)], cfg)
    };
    let group: libp2p::gossipsub::Behaviour = libp2p::gossipsub::Behaviour::new(
        libp2p::gossipsub::MessageAuthenticity::Signed(device.keypair()),
        gossip_cfg,
    )
    .map_err(|e| anyhow::anyhow!("gossipsub init: {e}"))?;
    let ping: libp2p::ping::Behaviour = libp2p::ping::Behaviour::new(
        libp2p::ping::Config::new()
            .with_interval(std::time::Duration::from_secs(15))
            .with_timeout(std::time::Duration::from_secs(20)),
    );

    // AutoNAT probe config — defaults are tuned for "eventually figure out
    // whether I'm reachable"; we want a verdict *fast* enough (within one or
    // two boot delay windows) that the first directory heartbeat already
    // reflects it. `use_connected: false` keeps the probe scope tight: we
    // explicitly add the relay as a fixed server (it's the one peer we're
    // guaranteed to reach through every network), and don't want any
    // connected peer silently becoming a probe server (that would turn every
    // DM into an autonat dial-back request).
    let autonat_cfg = libp2p::autonat::Config {
        boot_delay: std::time::Duration::from_secs(6),
        retry_interval: std::time::Duration::from_secs(30),
        refresh_interval: std::time::Duration::from_secs(15 * 60),
        // We explicitly add the relay as a fixed server (`add_server` bypasses
        // this check) — disable the connected-peer path so we don't turn
        // every DM into an auto-nat dial-back request.
        use_connected: false,
        // We have exactly one probe server (the relay). The default
        // `throttle_server_period` (90s) is longer than `retry_interval` (30s),
        // so after every successful probe the sole server sits in the
        // throttled list for the whole retry window and the next two probes
        // report `OutboundProbeError::NoServer`. Keep the throttle well below
        // `retry_interval` so the relay is always eligible when we probe.
        throttle_server_period: std::time::Duration::from_secs(10),
        ..libp2p::autonat::Config::default()
    };
    let mut swarm = SwarmBuilder::with_existing_identity(device.keypair())
        .with_tokio()
        .with_tcp(
            Default::default(),
            libp2p::noise::Config::new,
            libp2p::yamux::Config::default,
        )
        .expect("tcp+noise+yamux")
        .with_quic()
        .with_relay_client(libp2p::noise::Config::new, libp2p::yamux::Config::default)?
        .with_behaviour(move |k, relay| {
            let my_peer = libp2p::PeerId::from_public_key(&k.public());
            let autonat = libp2p::autonat::Behaviour::new(my_peer, autonat_cfg);
            let identify = libp2p::identify::Behaviour::new(
                libp2p::identify::Config::new(
                    "chatx/0.1".into(),
                    k.public(),
                ),
            );
            Net {
            upnp: Upnp::default(),
            relay,
            identify,
            dcutr: libp2p::dcutr::Behaviour::new(my_peer),
            autonat,
            chat,
            blob,
            voice,
            image,
            file,
            group,
            ping,
            }
        })?
        .build();

    let tcp0: Multiaddr = "/ip4/0.0.0.0/tcp/0".parse().unwrap();
    swarm
        .listen_on(tcp0)
        .map_err(|e| anyhow::anyhow!("listen tcp: {e}"))?;
    let udp0: Multiaddr = "/ip4/0.0.0.0/udp/0/quic-v1".parse().unwrap();
    swarm
        .listen_on(udp0)
        .map_err(|e| anyhow::anyhow!("listen quic: {e}"))?;
    // IPv6 — best-effort: many LAN hosts (especially behind CGNAT) have no
    // outbound IPv6 and the kernel refuses the bind with
    // `AddressFamilyNotSupported` or `AddressNotAvailable`. On such hosts we
    // stay v4-only and the STUN fingerprint will also report no v6 profile;
    // on dual-stack hosts this yields both an `/ip6/::` listener in
    // `listen_addrs` (and thereby a v6 endpoint in the directory) and a STUN
    // IPv6 profile.
    let tcp6: Multiaddr = "/ip6/::/tcp/0".parse().unwrap();
    match swarm.listen_on(tcp6) {
        Ok(_) => tracing::debug!("[swarm] ipv6 listener bound (tcp)"),
        Err(e) => tracing::debug!("[swarm] ipv6 tcp listener unavailable: {e}"),
    }
    let udp6: Multiaddr = "/ip6/::/udp/0/quic-v1".parse().unwrap();
    match swarm.listen_on(udp6) {
        Ok(_) => tracing::debug!("[swarm] ipv6 listener bound (quic)"),
        Err(e) => tracing::debug!("[swarm] ipv6 quic listener unavailable: {e}"),
    }

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (evt_tx, evt_rx) = mpsc::unbounded_channel();
    let (injected_tx, injected_rx) = mpsc::unbounded_channel();
    let listen_addrs: Arc<Mutex<Vec<Multiaddr>>> = Arc::new(Mutex::new(Vec::new()));
    let pending_acks = Arc::new(Mutex::new(HashMap::new()));
    let pending_ack_peers: Arc<Mutex<HashMap<PeerId, std::collections::HashSet<u64>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let pending_inbound_image:
        Arc<Mutex<HashMap<u64, (PeerId, ResponseChannel<ImageAck>, std::time::Instant)>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let pending_blobs = Arc::new(Mutex::new(HashMap::new()));
    let connected = Arc::new(Mutex::new(HashMap::new()));
    let dial_backoff = Arc::new(Mutex::new(HashMap::new()));
    let dial_fail_log = Arc::new(Mutex::new(HashMap::new()));
    let escalation_last = Arc::new(Mutex::new(HashMap::new()));
    let relays = Arc::new(Mutex::new(parse_relay_env()));
    let link_direct: Arc<Mutex<HashMap<PeerId, u32>>> = Arc::new(Mutex::new(HashMap::new()));
    let link_relay: Arc<Mutex<HashMap<PeerId, u32>>> = Arc::new(Mutex::new(HashMap::new()));
    let known_addrs: Arc<Mutex<HashMap<PeerId, KnownAddr>>> = Arc::new(Mutex::new(HashMap::new()));
    let ping_fails: Arc<Mutex<HashMap<libp2p::swarm::ConnectionId, u32>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let send_fails: Arc<Mutex<HashMap<PeerId, u32>>> = Arc::new(Mutex::new(HashMap::new()));
    let dialing: Arc<Mutex<std::collections::HashSet<PeerId>>> = Arc::new(Mutex::new(std::collections::HashSet::new()));
    let approved: Arc<Mutex<std::collections::HashSet<PeerId>>> = Arc::new(Mutex::new(std::collections::HashSet::new()));
    // Start UNKNOWN (false) — the heartbeat NAT diagnostic treats `false` as
    // the conservative "can't prove reachability yet" state. Flipped by the
    // first `StatusChanged` event once the relay probe has an answer.
    let nat_public: Arc<std::sync::atomic::AtomicBool> = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let me = *swarm.local_peer_id();
    for (peer, base) in relays.lock().unwrap().iter().cloned() {
        let circuit = base
            .clone()
            .with(libp2p::multiaddr::Protocol::P2p(peer))
            .with(libp2p::multiaddr::Protocol::P2pCircuit)
            .with(libp2p::multiaddr::Protocol::P2p(me));
        match swarm.listen_on(circuit.clone()) {
            Ok(_) => tracing::debug!("[swarm] reserving relay slot on {circuit}"),
            Err(e) => tracing::warn!("reserve relay {peer}: {e}"),
        }
        // Register the relay as a fixed AutoNAT probe server. The relay is
        // the one peer every client is *guaranteed* to be able to reach
        // (outbound TCP/QUIC, or the very circuit we just reserved over), so
        // its dial-back answer is the most trustworthy reachability verdict we
        // can get behind any NAT — no third-party node needed. Passing the
        // base address lets autonat dial the relay directly on the first probe
        // without waiting on the (separate) relay-client address book; the
        // relay must *answer* autonat dial-back requests (see
        // `signaling/src/relay.rs` — `with_autonat_server`).
        let has_ip = base.iter().any(|c| matches!(
            c,
            libp2p::multiaddr::Protocol::Ip4(_) | libp2p::multiaddr::Protocol::Ip6(_)
        ));
        if has_ip {
            swarm.behaviour_mut().autonat.add_server(peer, Some(base.clone()));
        } else {
            tracing::debug!(%base, "autonat server {peer}: no IP in base; relying on address book only");
            swarm.behaviour_mut().autonat.add_server(peer, None);
        }
    }

    let running = Arc::new(Running {
        cmd_tx: cmd_tx.clone(),
        listen_addrs: Arc::clone(&listen_addrs),
        my_peer_id: my_peer,
        pending_acks: Arc::clone(&pending_acks),
        pending_ack_peers: Arc::clone(&pending_ack_peers),
        pending_inbound_image: Arc::clone(&pending_inbound_image),
        pending_blobs: Arc::clone(&pending_blobs),
        pool: pool.clone(),
        connected: Arc::clone(&connected),
        dial_backoff: Arc::clone(&dial_backoff),
        dial_fail_log: Arc::clone(&dial_fail_log),
        escalation_last: Arc::clone(&escalation_last),
        relays: Arc::clone(&relays),
        known_addrs: Arc::clone(&known_addrs),
        injected: injected_tx.clone(),
        link_direct: Arc::clone(&link_direct),
        link_relay: Arc::clone(&link_relay),
        ping_fails: Arc::clone(&ping_fails),
        send_fails: Arc::clone(&send_fails),
        dialing: Arc::clone(&dialing),
        approved: Arc::clone(&approved),
        nat_public: Arc::clone(&nat_public),
        media_inflight: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
    });

    // Fan injected (server-fanout / B-mode) events into the app event stream.
    let ev_fan = evt_tx.clone();
    tokio::spawn(async move {
        let mut rx = injected_rx;
        while let Some(evt) = rx.recv().await {
            if ev_fan.send(evt).is_err() {
                break;
            }
        }
    });

    tokio::spawn(swarm_loop(swarm, cmd_rx, evt_tx, running.clone()));

    Ok((running, evt_rx))
}

async fn swarm_loop(
    mut swarm: Swarm<Net>,
    mut cmd_rx: mpsc::UnboundedReceiver<Cmd>,
    ev: mpsc::UnboundedSender<ChatEvent>,
    running: Arc<Running>,
) {
    let pending_acks = running.pending_acks.clone();
    let pending_ack_peers = running.pending_ack_peers.clone();
    let pending_blobs = running.pending_blobs.clone();
    loop {
        tokio::select! {
            maybe_cmd = cmd_rx.recv() => match maybe_cmd {
                Some(Cmd::SendBlob { peer, req, ack_tx }) => {
                    let id = req.id;
                    running
                        .pending_blobs
                        .lock()
                        .unwrap()
                        .insert(id, (peer.clone(), ack_tx));
                    let _rid = swarm.behaviour_mut().blob.send_request(&peer, req);
                    tracing::debug!("[swarm] SEND BLOB id={id} peer={peer}");
                }
                Some(Cmd::Connect { peer, addr }) => {
                    let own = is_own_address(&addr, &running);
                    if peer == *swarm.local_peer_id() {
                        tracing::debug!("[swarm] DIAL SKIPPED self peer={peer} addr={addr}");
                    } else if own {
                        // Dialing one of our own listen / confirmed-external
                        // addresses (e.g. a sibling device on this host, or a
                        // stale self endpoint in the directory) — skip.
                        tracing::debug!("[swarm] DIAL SKIPPED own addr={addr} peer={peer}");
                    } else {
                        tracing::debug!("[swarm] DIAL peer={peer} addr={addr}");
                        // Fresh endpoint comes from the directory (i.e. the peer
                        // just reported a possibly-changed NAT mapping). Reset
                        // our local dial backoff so we actually try — otherwise
                        // a stale `dial_backoff` entry pins us off the peer
                        // forever, which is the "A/B disconnect and can never
                        // reconnect" bug.
                        running
                            .dial_backoff
                            .lock()
                            .unwrap()
                            .remove(&peer.to_base58());
                        swarm.add_peer_address(peer, addr.clone());
                        running.dialing.lock().unwrap().insert(peer);
                        let _ = swarm.dial(peer);
                        let _ = ev.send(ChatEvent::Dialing(peer));
                    }
                }
                Some(Cmd::Dial { peer, addrs }) => {
                        if peer == *swarm.local_peer_id() {
                            tracing::debug!("[swarm] DIAL SKIPPED self peer={peer} ({} addrs)", addrs.len());
                    } else {
                        // Filter out our own listen / sibling addresses so a
                        // stale directory entry never produces a self-dial.
                        let foreign: Vec<Multiaddr> = addrs
                            .into_iter()
                            .filter(|a| !is_own_address(a, &running))
                            .collect();
                        if foreign.is_empty() {
                            tracing::warn!(
                                %peer,
                                "[swarm] DIAL all candidates self/loopback; skipping"
                            );
                            continue;
                        }
                        tracing::debug!(
                            %peer,
                            n = foreign.len(),
                            "[swarm] DIAL fan-out (parallel)"
                        );
                        running
                            .dial_backoff
                            .lock()
                            .unwrap()
                            .remove(&peer.to_base58());
                        for a in &foreign {
                            swarm.add_peer_address(peer, a.clone());
                        }
                        running.dialing.lock().unwrap().insert(peer);
                        let _ = swarm.dial(peer);
                        let _ = ev.send(ChatEvent::Dialing(peer));
                    }
                }
                Some(Cmd::SendText {
                    peer,
                    from,
                    e2e,
                    text,
                    ack_tx,
                    client_id,
                }) => {
                    // `id` is minted fresh PER SEND so concurrent redeliveries of
                    // the same logical message each carry a distinct request/id,
                    // and their ACKs don't cross-match. `client_id` is the
                    // stable sender-local id used for receiver-side dedup.
                    let id: u64 = rand::random();
                    if let Some(tx) = ack_tx {
                        let mut t = pending_acks.lock().unwrap();
                        let mut p = pending_ack_peers.lock().unwrap();
                        ack_register(&mut t, &mut p, peer, id, tx);
                    }
                    let req = ChatRequest {
                        id,
                        from,
                        e2e,
                        text: Some(text),
                        sealed: None,
                        client_id,
                        kind: crate::message::MsgKind::Dm,
                        group_id: None,
                        audio: None,
                        signal: None,
                        voice: None,
                    };
                    let _rid = swarm.behaviour_mut().chat.send_request(&peer, req);
                }
                Some(Cmd::SendAudio {
                    peer,
                    from,
                    e2e,
                    rate,
                    ch,
                    data,
                }) => {
                    let id: u64 = rand::random();
                    let req = ChatRequest {
                        id,
                        from,
                        e2e,
                        text: None,
                        sealed: None,
                        client_id: None,
                        kind: crate::message::MsgKind::Audio,
                        group_id: None,
                        audio: Some(AudioPayload {
                            rate,
                            ch,
                            data: crate::account::b64(&data),
                        }),
                        signal: None,
                        voice: None,
                    };
                    let _rid = swarm.behaviour_mut().chat.send_request(&peer, req);
                }
                Some(Cmd::SendWebrtc {
                    peer,
                    from,
                    e2e,
                    payload,
                }) => {
                    let id: u64 = rand::random();
                    let req = ChatRequest {
                        id,
                        from,
                        e2e,
                        text: None,
                        sealed: None,
                        client_id: None,
                        kind: crate::message::MsgKind::Webrtc,
                        group_id: None,
                        audio: None,
                        signal: Some(payload),
                        voice: None,
                    };
                    let _rid = swarm.behaviour_mut().chat.send_request(&peer, req);
                }
                Some(Cmd::SendVoice {
                    peer,
                    from,
                    e2e: _,
                    rate,
                    ch,
                    duration_ms,
                    data,
                    ack_tx,
                    client_id,
                }) => {
                    let id: u64 = rand::random();
                    if let Some(tx) = ack_tx {
                        let mut t = pending_acks.lock().unwrap();
                        let mut p = pending_ack_peers.lock().unwrap();
                        ack_register(&mut t, &mut p, peer, id, tx);
                    }
                    // Binary (CBOR) channel: `data` is the raw s16le PCM and
                    // `cbor4ii` serializes it as a compact byte-string — no
                    // base64, no JSON. Wire size ≈ clip size.
                    let req = VoiceRequest {
                        id,
                        from,
                        rate,
                        ch,
                        duration_ms,
                        client_id,
                        data,
                    };
                    let _rid = swarm.behaviour_mut().voice.send_request(&peer, req);
                }
                Some(Cmd::SendImage {
                    peer,
                    from,
                    data,
                    ack_tx,
                    client_id,
                }) => {
                    let id: u64 = rand::random();
                    if let Some(tx) = ack_tx {
                        let mut t = pending_acks.lock().unwrap();
                        let mut p = pending_ack_peers.lock().unwrap();
                        ack_register(&mut t, &mut p, peer, id, tx);
                    }
                    tracing::debug!(
                        "[swarm] IMAGE OUTBOUND peer={peer} id={} {} bytes",
                        id,
                        data.len()
                    );
                    let req = ImageRequest { id, from, client_id, data };
                    let _rid = swarm.behaviour_mut().image.send_request(&peer, req);
                }
                Some(Cmd::AckImage { peer, id }) => {
                    match running.pending_inbound_image.lock().unwrap().remove(&id) {
                        Some((_sender, channel, _at)) => {
                            let _ = swarm
                                .behaviour_mut()
                                .image
                                .send_response(channel, ImageAck { id });
                            tracing::debug!(
                                "[swarm] IMAGE ACK SENT to={peer} id={} (after app persist)",
                                id
                            );
                        }
                        // Not in the table (already acked, expired, or never held) —
                        // nothing to send; the sender will resolve on timeout.
                        None => tracing::debug!(
                            "[swarm] IMAGE ACK DROPPED to={peer} id={} (no channel)",
                            id
                        ),
                    }
                }
                Some(Cmd::SendFile {
                    peer,
                    from,
                    name,
                    data,
                    ack_tx,
                    client_id,
                }) => {
                    let id: u64 = rand::random();
                    if let Some(tx) = ack_tx {
                        let mut t = pending_acks.lock().unwrap();
                        let mut p = pending_ack_peers.lock().unwrap();
                        ack_register(&mut t, &mut p, peer, id, tx);
                    }
                    tracing::debug!(
                        "[swarm] FILE OUTBOUND peer={peer} id={} {} bytes name={name}",
                        id,
                        data.len()
                    );
                    let req = FileRequest {
                        id,
                        from,
                        client_id,
                        name,
                        data,
                    };
                    let _rid = swarm.behaviour_mut().file.send_request(&peer, req);
                }
                Some(Cmd::GroupKeyDirect {
                    peer,
                    from,
                    e2e,
                    group_id,
                    sealed,
                    ack_tx,
                }) => {
                    let id: u64 = rand::random();
                    if let Some(tx) = ack_tx {
                        let mut t = pending_acks.lock().unwrap();
                        let mut p = pending_ack_peers.lock().unwrap();
                        ack_register(&mut t, &mut p, peer, id, tx);
                    }
                    let req = ChatRequest {
                        id,
                        from,
                        e2e,
                        text: None,
                        sealed: Some(sealed),
                        client_id: None,
                        kind: crate::message::MsgKind::GroupKey,
                        group_id: Some(group_id),
                        audio: None,
                        signal: None,
                        voice: None,
                    };
                    let _rid = swarm.behaviour_mut().chat.send_request(&peer, req);
                }
                Some(Cmd::GroupSubscribe { group_id }) => {
                    let t = IdentTopic::new(group_topic_name(&group_id));
                    let _ = swarm.behaviour_mut().group.subscribe(&t);
                }
                Some(Cmd::GroupUnsubscribe { group_id }) => {
                    let t = IdentTopic::new(group_topic_name(&group_id));
                    swarm.behaviour_mut().group.unsubscribe(&t);
                }
                Some(Cmd::GroupPublish { topic, data }) => {
                    let _ = swarm.behaviour_mut().group.publish(topic, data);
                }
                Some(Cmd::ReserveRelay { relay_peer, relay_addr }) => {
                    let me = *swarm.local_peer_id();
                    let circuit = relay_addr
                        .clone()
                        .with(libp2p::multiaddr::Protocol::P2p(relay_peer))
                        .with(libp2p::multiaddr::Protocol::P2pCircuit)
                        .with(libp2p::multiaddr::Protocol::P2p(me));
                    // Give the relay client its dial target. Don't `dial` here —
                    // the client reserves over the connection it dials itself in
                    // `listen_on`; a pre-dial breaks that handshake.
                    swarm.add_peer_address(relay_peer, relay_addr.clone());
                    if let Err(e) = swarm.listen_on(circuit.clone()) {
                        tracing::warn!(%relay_peer, %circuit, "reserve relay: {e}");
                    }
                    // Also register as an AutoNAT probe server.  Without this,
                    // relays discovered via `discover_relays()` (directory
                    // lookup) are never added to the AutoNAT server list, so
                    // every probe fires and gets `NoServer`.
                    let has_ip = relay_addr.iter().any(|c| matches!(
                        c,
                        libp2p::multiaddr::Protocol::Ip4(_) | libp2p::multiaddr::Protocol::Ip6(_)
                    ));
                    if has_ip {
                        swarm.behaviour_mut().autonat.add_server(relay_peer, Some(relay_addr));
                    } else {
                        swarm.behaviour_mut().autonat.add_server(relay_peer, None);
                    }
                }
                Some(Cmd::Disconnect { peer }) => {
                    // `disconnect_peer_id` returns `Ok(())` if a live conn was
                    // closed, `Err(())` if the peer was not connected (no-op).
                    // Both outcomes are fine — we intentionally do not remove
                    // the peer from the address book, so mDNS / identify can
                    // rediscover them if the user re-enters the chat.
                    match swarm.disconnect_peer_id(peer) {
                        Ok(()) => tracing::debug!("[swarm] DISCONNECTED {peer} (via cmd)"),
                        Err(()) => tracing::debug!("[swarm] DISCONNECT {peer}: was not connected"),
                    }
                }
                None => return,
            },
            Some(item) = swarm.next() => match item {
                SwarmEvent::IncomingConnection { local_addr, .. } => {
                    // Liveness probe for the accept path: if this stops
                    // appearing after a disconnect, the libp2p acceptor task
                    // itself has stopped (the rest of the runtime is alive
                    // because the loop still spins and we still see other
                    // events).
                    tracing::debug!("[swarm] INCOMING conn on {local_addr:?}");
                }
                SwarmEvent::NewListenAddr { address, .. } => {
                    running.listen_addrs.lock().unwrap().push(address.clone());
                    let _ = ev.send(ChatEvent::Listening(address));
                }
                // UPnP / relay-confirmed external addresses (e.g.
                // `/ip4/{public}/tcp/{port}` or a `/p2p-circuit/{me}` form).
                // Push into the local address set so `endpoints()` and the
                // heartbeat/`refresh` path re-announces them to the directory.
                SwarmEvent::ExternalAddrConfirmed { address } => {
                    let mut addrs = running.listen_addrs.lock().unwrap();
                    let new = !addrs.iter().any(|a| a == &address);
                    if new {
                        addrs.push(address.clone());
                    }
                    tracing::info!("[swarm] EXTERNAL ADDR CONFIRMED {address}");
                    if new {
                        let _ = ev.send(ChatEvent::ExternalAddrConfirmed { address });
                    }
                }
                SwarmEvent::ExternalAddrExpired { address } => {
                    running
                        .listen_addrs
                        .lock()
                        .unwrap()
                        .retain(|a| a != &address);
                    tracing::debug!("[swarm] EXTERNAL ADDR EXPIRED {address}");
                }
                SwarmEvent::ConnectionEstablished { peer_id, endpoint, .. } => {
                    tracing::debug!(
                        "[swarm] CONNECTED to {peer_id} endpoint={endpoint:?}"
                    );
                    // Cache a dialable base address for this peer, learned
                    // from this freshly-established connection. Only the
                    // `Dialer` variant carries an address we can use later to
                    // reach the peer (a `Listener` variant tells us where the
                    // peer reached *us*, which is not a dial target for us).
                    // The trailing `/p2p/<peer_id>` segment is stripped so the
                    // value can be fed straight back to `swarm.dial`.
                    if let libp2p::core::connection::ConnectedPoint::Dialer { address, .. } =
                        &endpoint
                    {
                        let (base, _) = strip_p2p_suffix(address);
                        running.known_addrs.lock().unwrap().insert(
                            peer_id,
                            KnownAddr {
                                addr: base,
                                at_ms: crate::message::now_ms(),
                                source: AddrSource::Dialed,
                            },
                        );
                    }
                    // Decrement counters on a best-effort basis; classify via
                    // the live `endpoint` (the only unambiguous source — the
                    // address we *tried* to dial is not the address we
                    // *used*).
                    {
                        let is_relay = is_endpoint_relayed(&endpoint);
                        let bucket = if is_relay {
                            &running.link_relay
                        } else {
                            &running.link_direct
                        };
                        *running.connected.lock().unwrap().entry(peer_id).or_insert(0) += 1;
                        *bucket.lock().unwrap().entry(peer_id).or_insert(0) += 1;
                        // A fresh, live link means the peer is reachable again —
                        // clear any stale consecutive send-failure count carried
                        // over from a previous wedged session so `note_dm_ack`
                        // doesn't immediately re-trip the reset threshold.
                        running.send_fails.lock().unwrap().remove(&peer_id);
                    tracing::debug!(
                        "[swarm] {peer_id} link_{kind}={count}",
                        kind = if is_relay { "relay" } else { "direct" },
                        count = bucket.lock().unwrap().get(&peer_id).copied().unwrap_or(0)
                    );
                    }
                    running.dial_backoff.lock().unwrap().remove(&peer_id.to_base58());
                    running.dialing.lock().unwrap().remove(&peer_id);
                    // A completed connection (E2E handshake done) is a strong
                    // signal the peer is mutually approved — record it so the
                    // local DM fan-out can rely on local state instead of the
                    // directory. Monotone: never removed within a process life.
                    running.approved.lock().unwrap().insert(peer_id);
                    let _ = ev.send(ChatEvent::Connected(peer_id));
                }
                SwarmEvent::NewExternalAddrOfPeer { peer_id, address } => {
                    // Cache the newly-advertised address regardless of
                    // connection state: even when we are not currently
                    // connected, this is a fresher reachable endpoint than
                    // whatever we may have remembered, and `try_send_dm_once`
                    // will use it to skip a directory round-trip.
                    if peer_id != running.my_peer_id {
                        let (base, _) = strip_p2p_suffix(&address);
                        running.known_addrs.lock().unwrap().insert(
                            peer_id,
                            KnownAddr {
                                addr: base,
                                at_ms: crate::message::now_ms(),
                                source: AddrSource::Advertised,
                            },
                        );
                    }
                    // §A escalation: the peer just advertised a *new* address.
                    // If that's a direct (non-relay) address and we're currently
                    // connected to this peer, re-dial so libp2p re-contends and
                    // prefers direct (bandwidth/latency saving). Bounded by a
                    // per-peer cooldown.
                    if peer_id != running.my_peer_id
                        && !is_relayed(&address)
                        && running.connected.lock().unwrap().contains_key(&peer_id)
                    {
                        const COOLDOWN_MS: u64 = 30_000;
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_millis() as u64)
                            .unwrap_or(0);
                        let allow = {
                            let m = running.escalation_last.lock().unwrap();
                            m.get(&peer_id)
                                .map(|last| now.saturating_sub(*last) >= COOLDOWN_MS)
                                .unwrap_or(true)
                        };
                        if allow {
                            {
                                let mut m = running.escalation_last.lock().unwrap();
                                m.insert(peer_id, now);
                            }
                            running
                                .dial_backoff
                                .lock()
                                .unwrap()
                                .remove(&peer_id.to_base58());
                            tracing::info!(%peer_id, %address, "new direct addr from peer — re-dial to upgrade from relay");
                            if let Err(e) = swarm.dial(peer_id) {
                                tracing::debug!(%peer_id, "escalate re-dial: {e}");
                            }
                        }
                    }
                }
                SwarmEvent::ConnectionClosed { peer_id, endpoint, connection_id, .. } => {
                    tracing::debug!(
                        "[swarm] DISCONNECTED from {peer_id} endpoint={endpoint:?}"
                    );
                    {
                        // A connection that is going away no longer needs a liveness
                        // counter (also covers the case where we closed it ourselves
                        // after `PING_FAIL_DROP_THRESHOLD` failures — the entry was
                        // already there). Drop it so `ping_fails` can't grow unbounded.
                        running.ping_fails.lock().unwrap().remove(&connection_id);
                        let mut m = running.connected.lock().unwrap();
                        let dropped_all = match m.get_mut(&peer_id) {
                            Some(n) => {
                                *n = n.saturating_sub(1);
                                if *n == 0 {
                                    m.remove(&peer_id);
                                    true
                                } else {
                                    false
                                }
                            }
                            None => false,
                        };
                        drop(m);
                        if dropped_all {
                            running.link_direct.lock().unwrap().remove(&peer_id);
                            running.link_relay.lock().unwrap().remove(&peer_id);
                            running.dialing.lock().unwrap().remove(&peer_id);
                        } else {
                            let is_relay = is_endpoint_relayed(&endpoint);
                            let bucket = if is_relay {
                                &running.link_relay
                            } else {
                                &running.link_direct
                            };
                            let mut b = bucket.lock().unwrap();
                            if let Some(n) = b.get_mut(&peer_id) {
                                *n = n.saturating_sub(1);
                                if *n == 0 {
                                    b.remove(&peer_id);
                                }
                            }
                        }
                        // NOTE: `b` guard is released before `ev.send` to avoid
                        // holding the lock across a potential blocking send.
                    }
                    let _ = ev.send(ChatEvent::Disconnected(peer_id));
                }
                SwarmEvent::OutgoingConnectionError { peer_id, error, .. } => {
                    if let Some(peer_id) = peer_id {
                        // Same peer can be re-dialed repeatedly (backoff, group
                        // ticks). Don't spam the same error line on every retry —
                        // log at most once per peer per FAIL_LOG_REPEAT_MS.
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_millis() as u64)
                            .unwrap_or(0);
                        let key = peer_id.to_base58();
                        let suppress = {
                            let m = running.dial_fail_log.lock().unwrap();
                            m.get(&key)
                                .map(|last| now.saturating_sub(*last) < FAIL_LOG_REPEAT_MS)
                                .unwrap_or(false)
                        };
                        if !suppress {
                            running
                                .dial_fail_log
                                .lock()
                                .unwrap()
                                .insert(key.clone(), now);
                            tracing::warn!("[swarm] DIAL FAILED peer={key} err={error:?}");
                        }
                        // A dial attempt failed. Clear the "connecting" marker
                        // ONLY if no established connection to this peer exists
                        // (otherwise the dot still shows green/yellow from the
                        // successful path, and a concurrent in-flight dial may
                        // still be resolving for the same peer).
                        let cleared = !running
                            .connected
                            .lock()
                            .unwrap()
                            .contains_key(&peer_id);
                        if cleared {
                            running.dialing.lock().unwrap().remove(&peer_id);
                        }
                        // Tell the app the dial for this peer is over; the dot
                        // should drop back out of "dialing" (grey + pulsing).
                        if cleared {
                            let _ = ev.send(ChatEvent::DialFailed(peer_id));
                        }
                    }
                }
                SwarmEvent::Behaviour(inner) => {
                    let me = *swarm.local_peer_id();
                    match inner {
                    // UPnP: a NAT gateway confirmed an external mapping for our
                    // listener. This surfaces as `ExternalAddrConfirmed` above
                    // (libp2p-swarm aggregates it), so nothing extra to do here.
                    NetEvent::Upnp(_) => {}
                    // Identify results: address-exchange outcomes. The peer's
                    // observed listen/external addresses have already been
                    // folded into our address book by libp2p-swarm (this drives
                    // the `NewExternalAddrOfPeer` events handled above), so we
                    // only log here — the §A / DCUtR paths react to the
                    // address-book changes directly.
                    NetEvent::Identify(i) => {
                        tracing::debug!(?i, "[identify] exchange result");
                    }
                    // Ping liveness probe. The ping behaviour (swarm.rs, `boot`)
                    // fires a request on every live connection every 15 s; a
                    // response must land within 20 s. libp2p 0.56 does NOT
                    // drop a failing connection on our behalf — it only reports
                    // each `Failure` — so we own the liveness policy here:
                    // count consecutive timeouts per connection and tear the
                    // link down once it crosses `PING_FAIL_DROP_THRESHOLD`. The
                    // resulting `ConnectionClosed` clears the stale
                    // `connected` / `link_*` counts (the green/blue dot) and
                    // stops `dial_and_wait` from short-circuiting on the dead
                    // link — without this a half-open connection wedges the DM
                    // path forever (the "green dot but no delivery" bug).
                    NetEvent::Ping(p) => {
                        match p.result {
                            Ok(rtt) => {
                                tracing::debug!(?p.connection, %p.peer, ?rtt, "[ping] ok");
                                running.ping_fails.lock().unwrap().remove(&p.connection);
                            }
                             Err(f) => {
                                 let (n, drop_now) = {
                                     let mut m = running.ping_fails.lock().unwrap();
                                     let c = *m.entry(p.connection).or_insert(0) + 1;
                                     m.insert(p.connection, c);
                                     (c, c >= PING_FAIL_DROP_THRESHOLD)
                                 };
                                 tracing::warn!(
                                     ?p.connection,
                                     %p.peer,
                                     n,
                                     ?f,
                                     "[ping] FAILED — connection looks half-open"
                                 );
                                 if drop_now {
                                     tracing::warn!(
                                         %p.peer,
                                         ?p.connection,
                                         n,
                                         "[ping] threshold crossed — closing zombie connection"
                                     );
                                     swarm.close_connection(p.connection);
                                 }
                             }
                        }
                    }
                    // Relay client: reservation accepted / circuit established.
                    // The resulting `/p2p-circuit/{me}` endpoint likewise reaches
                    // us via `ExternalAddrConfirmed`, so we only log here.
                    NetEvent::Relay(r) => {
                        if let libp2p::relay::client::Event::ReservationReqAccepted {
                            relay_peer_id, ..
                        } = r
                        {
                            tracing::debug!("[swarm] RELAY reservation accepted from {relay_peer_id}");
                        }
                    }
                     // DCUtR: relay→direct hole-punch completed (Ok) or failed
                     // (Err — connection stays on the relay; the §A escalation
                     // path remains a backstop once we learn the peer's real
                     // address).
                      NetEvent::Dcutr(libp2p::dcutr::Event { remote_peer_id, result }) => {
                          match result {
                              Ok(_) => tracing::info!(
                                  %remote_peer_id,
                                  "[dcutr] hole-punch SUCCEEDED — upgraded relay→direct"
                              ),
                              Err(e) => {
                                  // The connection stays on the relay; the §A
                                  // escalation path is the backstop.
                                  // Capture the full failure cause for the
                                  // log — most useful when a peer on a
                                  // symmetric NAT pair repeatedly fails and
                                  // the operator wants to correlate with
                                  // `scripts/nat-probe` output.
                                  tracing::warn!(
                                      %remote_peer_id,
                                      err = %e,
                                      reason = ?std::error::Error::source(&e).map(|s| s.to_string()),
                                      "[dcutr] hole-punch failed — staying on relay"
                                  );
                              }
                          }
                      }
                      NetEvent::Autonat(a) => match a {
                          libp2p::autonat::Event::StatusChanged { old, new } => {
                              tracing::info!(?old, ?new, "[autonat] NAT status changed");
                              let is_public = matches!(new, libp2p::autonat::NatStatus::Public(_));
                              running
                                  .nat_public
                                  .store(is_public, std::sync::atomic::Ordering::Relaxed);
                              let pub_addr = match &new {
                                  libp2p::autonat::NatStatus::Public(a) => Some(a.clone()),
                                  _ => None,
                              };
                              let _ = ev.send(ChatEvent::NatStatus { public: pub_addr });
                              // On a Private verdict, the STUN public-IP
                              // endpoint in the directory is known to be
                              // un-dialable by peers — log so the operator
                              // can see *why* a cross-NAT dial is falling
                              // back to the relay (symmetric NAT / UDP
                              // ingress blocked / CGNAT are the usual
                              // suspects; TURN is the recommended fix).
                               if matches!(new, libp2p::autonat::NatStatus::Private) {
                                   let stun_ip: Option<Vec<String>> =
                                       crate::stun::discover_cached().map(|p| p.iter().map(|x| x.ip.to_string()).collect());
                                   tracing::warn!(?stun_ip,
                                       "[autonat] verdict: PRIVATE — STUN public IP(s), if any, \
                                        are likely an ephemeral mapping a peer cannot dial \
                                        (symmetric NAT / UDP ingress blocked / CGNAT). Relay \
                                        path is the only reliable route to remote peers; TURN \
                                        recommended.");
                               }
                          }
                          libp2p::autonat::Event::OutboundProbe(p) => {
                              tracing::debug!(?p, "[autonat] outbound probe");
                          }
                          libp2p::autonat::Event::InboundProbe(p) => {
                              tracing::debug!(?p, "[autonat] inbound probe (chatx is acting as probe server)");
                          }
                      }
                     NetEvent::Chat(c) => match c {
                        RrEvent::Message { peer, message, .. } => match message {
                            RrMessage::Request {
                                request, channel, ..
                            } => {
                                let resp = ChatResponse {
                                    id: request.id,
                                    e2e: String::new(),
                                };
                                let _ =
                                    swarm.behaviour_mut().chat.send_response(channel, resp);
                                if request.kind == crate::message::MsgKind::Webrtc {
                                    if let Some(json) = request.signal {
                                        let _ = ev.send(ChatEvent::Webrtc { peer, json });
                                    }
                                } else if request.kind == crate::message::MsgKind::Audio {
                                    if let Some(ap) = request.audio {
                                        if let Some(data) = crate::account::from_b64(&ap.data) {
                                            let _ = ev.send(ChatEvent::Audio {
                                                peer,
                                                rate: ap.rate,
                                                ch: ap.ch,
                                                data,
                                            });
                                        }
                                    }
                                } else {
                                    let _ = ev.send(ChatEvent::Text {
                                        peer,
                                        req: request,
                                    });
                                }
                            }
                            RrMessage::Response { response, .. } => {
                                // Peer acked this request — resolve its waiter (if any).
                                if let Some(tx) = ack_remove(&mut pending_acks.lock().unwrap(), response.id) {
                                    tracing::debug!("[swarm] ACKED id={}", response.id);
                                    let _ = tx.send(Ok(()));
                                }
                                let _ = ev.send(ChatEvent::Acked {
                                    id: response.id,
                                    e2e: response.e2e,
                                });
                            }
                        },
                            RrEvent::OutboundFailure { peer, error, .. } => {
                                tracing::warn!("[swarm] SEND FAILED peer={peer} err={error:?}");
                                // Fail every in-flight waiter addressed to this peer.
                                let mut t = pending_acks.lock().unwrap();
                                let mut p = pending_ack_peers.lock().unwrap();
                                let n = ack_fail_peer(
                                    &mut t,
                                    &mut p,
                                    peer,
                                    format!("send to {peer} failed: {error:?}"),
                                );
                                drop(p);
                                drop(t);
                                if n > 0 {
                                    tracing::debug!(%n, "[swarm] failed {n} chat waiter(s) for {peer}");
                                }
                                // Also fail any in-flight blob waiters for this peer.
                                let mut mb = running.pending_blobs.lock().unwrap();
                                let bids: Vec<u64> = mb
                                    .iter()
                                    .filter(|(_, (p, _))| *p == peer)
                                    .map(|(id, _)| *id)
                                    .collect();
                                for id in bids {
                                    if let Some((_p, tx)) = mb.remove(&id) {
                                        let _ = tx.send(Err(anyhow::anyhow!(
                                            "send blob to {peer} failed: {error:?}"
                                        )));
                                    }
                                }
                                drop(mb);
                                let _ = ev.send(ChatEvent::SendFailed {
                                peer,
                                reason: format!("{error:?}"),
                            });
                        }
                        _ => {}
                    },
                    // Binary (CBOR) voice-message channel.
                    //  * Inbound request: we received a voice clip; notify the app.
                    //  * Inbound response: we are the sender; resolve the waiter.
                    NetEvent::Voice(v) => match v {
                        RrEvent::Message { peer, message, .. } => match message {
                            RrMessage::Request { request, channel, .. } => {
                                tracing::debug!(
                                    "[swarm] VOICE INBOUND from peer={peer} id={} {} bytes rate={} ch={} dur={}ms",
                                    request.id, request.data.len(),
                                    request.rate, request.ch, request.duration_ms
                                );
                                // Ack immediately (the app writes to disk + persists
                                // asynchronously); the sender unblocks.
                                let ack = VoiceAck { id: request.id };
                                let _ = swarm.behaviour_mut().voice.send_response(channel, ack);
                                let _ = ev.send(ChatEvent::Voice {
                                    peer,
                                    rate: request.rate,
                                    ch: request.ch,
                                    data: request.data,
                                    duration_ms: request.duration_ms,
                                    client_id: request.client_id,
                                });
                            }
                            RrMessage::Response { response, .. } => {
                                tracing::debug!("[swarm] VOICE ACKED id={}", response.id);
                                if let Some(tx) = ack_remove(&mut pending_acks.lock().unwrap(), response.id) {
                                    let _ = tx.send(Ok(()));
                                }
                            }
                        },
                        RrEvent::OutboundFailure { peer, error, .. } => {
                            tracing::warn!("[swarm] VOICE OUTBOUND FAILED peer={peer} err={error:?}");
                            let mut t = pending_acks.lock().unwrap();
                            let mut p = pending_ack_peers.lock().unwrap();
                            let n = ack_fail_peer(
                                &mut t,
                                &mut p,
                                peer,
                                format!("send voice to {peer} failed: {error:?}"),
                            );
                            drop(p);
                            drop(t);
                            tracing::debug!(%n, "[swarm] failed {n} voice waiter(s) for {peer}");
                        }
                        _ => {}
                    },
                    // Binary (CBOR) photo-message channel.
                    //  * Inbound request: we received a photo; notify the app.
                    //  * Inbound response: we are the sender; resolve the waiter.
                    NetEvent::Image(img) => match img {
                        RrEvent::Message { peer, message, .. } => match message {
                            RrMessage::Request { request, channel, .. } => {
                                tracing::debug!(
                                    "[swarm] IMAGE INBOUND from peer={peer} id={} {} bytes",
                                    request.id,
                                    request.data.len()
                                );
                                // Hold the inbound channel and do NOT ack here: the
                                // app must acknowledge (via `Cmd::AckImage`) only
                                // after it has durably persisted the image + its
                                // row. Prune any expired unclaimed channels so a
                                // crashed app can't leak them.
                                {
                                    let now = std::time::Instant::now();
                                    let ttl = std::time::Duration::from_secs(60);
                                    let mut m = running.pending_inbound_image.lock().unwrap();
                                    m.retain(|_, (_, _, at)| now.duration_since(*at) < ttl);
                                }
                                running
                                    .pending_inbound_image
                                    .lock()
                                    .unwrap()
                                    .insert(
                                        request.id,
                                        (peer.clone(), channel, std::time::Instant::now()),
                                    );
                                let _ = ev.send(ChatEvent::Image {
                                    peer,
                                    data: request.data,
                                    id: request.id,
                                    client_id: request.client_id,
                                });
                            }
                            RrMessage::Response { response, .. } => {
                                tracing::debug!("[swarm] IMAGE ACKED id={}", response.id);
                                if let Some(tx) = ack_remove(&mut pending_acks.lock().unwrap(), response.id) {
                                    let _ = tx.send(Ok(()));
                                }
                            }
                        },
                        RrEvent::OutboundFailure { peer, error, .. } => {
                            tracing::warn!("[swarm] IMAGE OUTBOUND FAILED peer={peer} err={error:?}");
                            let mut t = pending_acks.lock().unwrap();
                            let mut p = pending_ack_peers.lock().unwrap();
                            let n = ack_fail_peer(
                                &mut t,
                                &mut p,
                                peer,
                                format!("send image to {peer} failed: {error:?}"),
                            );
                            drop(p);
                            drop(t);
                            tracing::debug!(%n, "[swarm] failed {n} image waiter(s) for {peer}");
                        }
                        _ => {}
                    },
                    // Binary (CBOR) document-file channel (pdf/docx/xlsx/pptx): inbound request = file received (notify the app); inbound response = we are the sender (resolve the waiter).
                    NetEvent::File(f) => match f {
                        RrEvent::Message { peer, message, .. } => match message {
                            RrMessage::Request { request, channel, .. } => {
                                tracing::debug!(
                                    "[swarm] FILE INBOUND from peer={peer} id={} {} bytes name={}",
                                    request.id,
                                    request.data.len(),
                                    request.name
                                );
                                let ack = FileAck { id: request.id };
                                let _ = swarm.behaviour_mut().file.send_response(channel, ack);
                                let _ = ev.send(ChatEvent::File {
                                    peer,
                                    name: request.name,
                                    data: request.data,
                                    client_id: request.client_id,
                                });
                            }
                            RrMessage::Response { response, .. } => {
                                tracing::debug!("[swarm] FILE ACKED id={}", response.id);
                                if let Some(tx) = ack_remove(&mut pending_acks.lock().unwrap(), response.id) {
                                    let _ = tx.send(Ok(()));
                                }
                            }
                        },
                        RrEvent::OutboundFailure { peer, error, .. } => {
                            tracing::warn!("[swarm] FILE OUTBOUND FAILED peer={peer} err={error:?}");
                            let mut t = pending_acks.lock().unwrap();
                            let mut p = pending_ack_peers.lock().unwrap();
                            let n = ack_fail_peer(
                                &mut t,
                                &mut p,
                                peer,
                                format!("send file to {peer} failed: {error:?}"),
                            );
                            drop(p);
                            drop(t);
                            tracing::debug!(%n, "[swarm] failed {n} file waiter(s) for {peer}");
                        }
                        _ => {}
                    },
                    // Moment/post sync — the binary CBOR channel.
                    //  * Inbound request: we are the friend's device; answer
                    //    from our own `social_posts` + local media files.
                    //  * Inbound response: we are the syncing client; resolve
                    //    the matching waiter in `pending_blobs`.
                    NetEvent::Blob(b) => match b {
                        RrEvent::Message { peer, message, .. } => match message {
                            RrMessage::Request { request, channel, .. } => {
                                let req_id = request.id;
                                let pool = running.pool.clone();
                                // Identify the dialing device for the React
                                // trust check (List/Image ops ignore it).
                                let requester = peer.to_base58();
                                let payload =
                                    match crate::moment::serve(request, pool, &requester).await {
                                        Ok(p) => p,
                                        Err(e) => {
                                            tracing::warn!("[swarm] SERVE FAIL id={req_id}: {e}");
                                            crate::moment::PostPayload::Err {
                                                msg: e.to_string(),
                                            }
                                        }
                                    };
                                let resp = crate::moment::PostResponse {
                                    id: req_id,
                                    payload,
                                };
                                let _ =
                                    swarm.behaviour_mut().blob.send_response(channel, resp);
                                tracing::debug!("[swarm] SERVED blob id={req_id}");
                            }
                            RrMessage::Response { response, .. } => {
                                let mut m = pending_blobs.lock().unwrap();
                                if let Some((_peer, tx)) = m.remove(&response.id) {
                                    tracing::debug!("[swarm] BLOB ACKED id={}", response.id);
                                    let _ = tx.send(Ok(response));
                                }
                            }
                        },
                        RrEvent::OutboundFailure { peer, error, .. } => {
                            tracing::warn!("[swarm] BLOB OUTBOUND FAILED peer={peer} err={error:?}");
                            let mut m = pending_blobs.lock().unwrap();
                            let ids: Vec<u64> = m
                                .iter()
                                .filter(|(_, (p, _))| *p == peer)
                                .map(|(id, _)| *id)
                                .collect();
                            for id in ids {
                                if let Some((_p, tx)) = m.remove(&id) {
                                    let _ = tx.send(Err(anyhow::anyhow!(
                                        "send blob to {peer} failed: {error:?}"
                                    )));
                                }
                            }
                        }
                        _ => {}
                    },
                    NetEvent::Group(g) => match g {
                        libp2p::gossipsub::Event::Message { message, .. } => {
                            let topic = message.topic.into_string();
                            let from = message
                                .source
                                .unwrap_or(me);
                            let _ = ev.send(ChatEvent::GroupPacket {
                                topic,
                                from,
                                data: message.data,
                            });
                        }
                        libp2p::gossipsub::Event::Subscribed { peer_id, topic } => {
                            let _ = ev.send(ChatEvent::GroupPeerSubscribed {
                                peer: peer_id,
                                topic: topic.into_string(),
                            });
                        }
                        libp2p::gossipsub::Event::Unsubscribed { peer_id, topic } => {
                            let _ = ev.send(ChatEvent::GroupPeerUnsubscribed {
                                peer: peer_id,
                                topic: topic.into_string(),
                            });
                        }
                        _ => {}
                    },
                    };
                },
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_relayed_detects_circuit_only() {
        let peer = libp2p::identity::Keypair::generate_ed25519()
            .public()
            .to_peer_id();
        // A real circuit addr: /ip4/.../tcp/.../p2p/<relay>/p2p-circuit/p2p/<me>
        let relay: Multiaddr = format!("/ip4/1.2.3.4/tcp/1883/p2p/{peer}/p2p-circuit/p2p/{peer}")
            .parse()
            .unwrap();
        let direct: Multiaddr = "/ip4/1.2.3.4/tcp/1883".parse().unwrap();
        let direct_udp: Multiaddr = "/ip4/1.2.3.4/udp/1883/quic-v1".parse().unwrap();
        assert!(is_relayed(&relay), "circuit addr is relayed");
        assert!(!is_relayed(&direct), "tcp direct is not relayed");
        assert!(!is_relayed(&direct_udp), "udp direct is not relayed");
    }

    #[test]
    fn parse_relay_strings_accepts_full_multiaddr() {
        // Build a valid full relay multiaddr for an arbitrary real peer id.
        let peer = libp2p::identity::Keypair::generate_ed25519()
            .public()
            .to_peer_id();
        let full = format!("/ip4/1.2.3.4/tcp/4039/p2p/{peer}");
        let specs = vec![full.clone(), "not a multiaddr".to_string()];
        let out = parse_relay_strings(&specs);
        assert_eq!(out.len(), 1, "one valid, one malformed");
        assert_eq!(out[0].0, peer);
        assert_eq!(
            out[0].1.to_string(),
            "/ip4/1.2.3.4/tcp/4039",
            "base should exclude the /p2p/ component"
        );
    }

    #[test]
    fn parse_relay_strings_ignores_missing_p2p() {
        let specs = vec!["/ip4/1.2.3.4/tcp/4039".to_string()];
        assert!(
            parse_relay_strings(&specs).is_empty(),
            "a relay addr without /p2p/ is unusable"
        );
    }

    /// `strip_p2p_suffix` must split at the FIRST `/p2p/`, not the last —
    /// otherwise a relay circuit address like
    /// `/ip4/relay/tcp/1883/p2p/<relay_peer>/p2p-circuit/p2p/<me>` would
    /// come back as `/ip4/relay/tcp/1883/p2p-circuit` (an unreachable
    /// dangling circuit segment), and any cached `KnownAddr` we wrote from
    /// `NewExternalAddrOfPeer` / `ConnectionEstablished` would silently kill
    /// cross-NAT delivery. This test pins the first-segment behaviour.
    #[test]
    fn strip_p2p_splits_at_first_segment() {
        let relay_peer = libp2p::identity::Keypair::generate_ed25519()
            .public()
            .to_peer_id();
        let me = libp2p::identity::Keypair::generate_ed25519()
            .public()
            .to_peer_id();
        let full: Multiaddr = format!(
            "/ip4/139.159.201.87/tcp/1883/p2p/{relay_peer}/p2p-circuit/p2p/{me}"
        )
        .parse()
        .unwrap();
        let (base, peer) = strip_p2p_suffix(&full);
        assert_eq!(peer, Some(relay_peer));
        assert_eq!(
            base.to_string(),
            "/ip4/139.159.201.87/tcp/1883",
            "base must be the relay host, not carry the circuit path"
        );
    }

    /// A plain direct address with no `/p2p/` component passes through
    /// unchanged, with `peer == None` — the call sites can rely on `Some` to
    /// mean "this is a peer-bearing endpoint", `None` to mean "direct addr,
    /// no peer id to extract".
    #[test]
    fn strip_p2p_no_p2p_returns_input() {
        let addr: Multiaddr = "/ip4/1.2.3.4/udp/4001/quic-v1".parse().unwrap();
        let (base, peer) = strip_p2p_suffix(&addr);
        assert!(peer.is_none());
        assert_eq!(base, addr);
    }

    /// A direct address with a single trailing `/p2p/<peer>` returns the
    /// base + the peer id, which is the shape we see from `Dialer` arms of
    /// `ConnectionEstablished` when we dialed a peer directly.
    #[test]
    fn strip_p2p_direct_trailing() {
        let peer = libp2p::identity::Keypair::generate_ed25519()
            .public()
            .to_peer_id();
        let full: Multiaddr = format!("/ip4/1.2.3.4/tcp/4001/p2p/{peer}")
            .parse()
            .unwrap();
        let (base, p) = strip_p2p_suffix(&full);
        assert_eq!(p, Some(peer));
        assert_eq!(base.to_string(), "/ip4/1.2.3.4/tcp/4001");
    }

    /// Regression: the exact shape the built-in relay now advertises via
    /// `GET /v1/relays` — a *public* IP (not `0.0.0.0`), the default 1883
    /// port, and a full `/p2p/` peer suffix — must parse into a usable
    /// (relay_peer, dialable_base) pair. This is the address a remote client
    /// dials to reserve a circuit, so a parse failure here silently kills
    /// cross-NAT delivery.
    #[test]
    fn parses_real_relay_advertise_shape() {
        let peer = "12D3KooWL7v2eLzk86VrBvkt33GiXqBH9rkx5FZPnJJBLuW3tqLP"
            .parse::<PeerId>()
            .expect("valid base58 peer id from the live relay");
        let specs = vec![
            format!("/ip4/139.159.201.87/tcp/1883/p2p/{peer}")
        ];
        let out = parse_relay_strings(&specs);
        assert_eq!(out.len(), 1, "relay advertise addr must parse");
        assert_eq!(out[0].0, peer);
        assert_eq!(
            out[0].1.to_string(),
            "/ip4/139.159.201.87/tcp/1883",
            "dialable base keeps the public IP + port, drops /p2p/"
        );
    }
}
