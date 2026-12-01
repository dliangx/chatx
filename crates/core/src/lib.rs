pub mod account;
pub mod config;
pub mod friendq;
pub mod group;
pub mod identity;
pub mod logging;
pub mod message;
pub mod moment;
pub mod signal;
pub mod store;
pub mod stun;
pub mod swarm;
pub mod turn;

pub use libp2p;

use account::{Account, Attestation, AttestationAction, DeviceRecord, DeviceStatus, UserRecord};
use group::{Group, MemberInfo};
use identity::DeviceIdentity;
use libp2p::{Multiaddr, PeerId};
use parking_lot::RwLock;
use signal::{DirectoryClient, UserResolve};
use std::collections::BTreeMap;
use std::sync::Arc;
use store::Store;
use swarm::{self as sw, Cmd, Running};
use tokio::sync::oneshot;

pub struct Client<D: DirectoryClient + ?Sized> {
    account: Account,
    device: DeviceIdentity,
    dir: Arc<D>,
    running: Arc<Running>,
    store: Arc<Store>,
    events: tokio::sync::Mutex<sw::EventRx>,
    groups: RwLock<BTreeMap<String, Group>>,
    groups_dir: std::path::PathBuf,
    /// Last successful wake_peer timestamp per peer (ms since epoch). Used to
    /// rate-limit wake requests to ~1 per 30 s, bounding server load from a
    /// flaky peer.
    wake_last: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// Last time we ran the "discover groups I'm a member of" sync (epoch ms).
    /// Rate-limited so the per-event / 30s catch-up calls don't hammer the
    /// directory's `list_groups` on every tick.
    groups_sync_last: std::sync::Mutex<u64>,
    /// Set by `stop()` so this account's background loops (presence heartbeat,
    /// notify long-poll, DM redelivery) exit on their next tick. Per-instance
    /// (shared by every `Arc` clone via `Arc`), so logging out of one account
    /// tears down only its loops; a newly logged-in account starts fresh.
    /// `started` latches keep each of the three loops single per instance
    /// (replaces the old process-wide `OnceLock`, which blocked the next
    /// account from starting its own loops).
    loops: Arc<LoopsCtl>,
}

/// How long a stale `media_inflight` claim can linger before it is treated as
/// gone. A live send can legitimately hold the claim for the full send+ack
/// window (image ack is deferred; worst case ~15 s ack timeout + dial), so 60 s
/// is comfortably longer than any legitimate hold yet short enough that a task
/// which panicked mid-send (skipping the `clear`) can't wedge the pair
/// forever — after 60 s the redelivery loop takes over and re-delivers.
const MEDIA_CLAIM_TTL: std::time::Duration = std::time::Duration::from_secs(60);

impl<D: DirectoryClient + ?Sized> Client<D> {
    /// True if a live media send currently owns `(msg_id, peer)` and the
    /// background redelivery loop must defer. A claim older than
    /// [`MEDIA_CLAIM_TTL`] is treated as a leaked one (crashed task) and
    /// ignored, so it doesn't block redelivery forever.
    pub fn media_inflight(&self, msg_id: i64, peer_base58: &str) -> bool {
        let key = (msg_id, peer_base58.to_string());
        if let Some(at) = self
            .running
            .media_inflight
            .lock()
            .unwrap()
            .get(&key)
            .copied()
        {
            at.elapsed() < MEDIA_CLAIM_TTL
        } else {
            false
        }
    }

    /// Claim `(msg_id, peer)` for an in-flight media send so that
    /// the background redelivery loop skips it for the duration of the
    /// `send_*_cmd` + `media_delivered` window. Cheap no-op if a live send
    /// already holds it (or if the pair has no queue row to protect). Call
    /// [`Self::media_release`] once to drop the claim.
    pub fn media_claim(&self, msg_id: i64, peer_base58: &str) {
        self.running
            .media_inflight
            .lock()
            .unwrap()
            .insert((msg_id, peer_base58.to_string()), std::time::Instant::now());
    }

    /// Release the claim set by [`Self::media_claim`]. Safe to call without a
    /// matching claim (the entry is simply absent from the map).
    pub fn media_release(&self, msg_id: i64, peer_base58: &str) {
        self.running
            .media_inflight
            .lock()
            .unwrap()
            .remove(&(msg_id, peer_base58.to_string()));
    }

    /// Receiver-side idempotency for an inbound media (voice/image/file) row,
    /// mirroring text's `MsgKind::Dm` dedup. `client_id` is the *sender's*
    /// stable `messages.id`, carried on every redelivery of the same logical
    /// media item. Returns `true` on FIRST sight (caller persists the row);
    /// `false` on a repeat (caller drops the copy — it's a duplicate re-send of
    /// a media item we already stored, the "image received twice" bug's tail
    /// case where the sender re-sent after an ack loss). `None` means the
    /// sender is legacy / no id — always treated as fresh (never deduped),
    /// never dropped. Delegates to the shared `dm_inbound_seen` table (keyed by
    /// `(client_id, peer_base58)`), so a legitimate late redelivery within the
    /// 7-day retention is never pruned mid-flight. A store/pool error degrades
    /// to `true` (persist it) rather than silently dropping a real message.
    pub async fn media_inbound_fresh(&self, client_id: Option<u64>, peer_base58: &str) -> bool {
        let (Some(cid), Some(pool)) = (client_id, self.store.pool()) else {
            return true;
        };
        let fresh = match sqlite::inbound_seen::mark(&pool, cid as i64, peer_base58).await {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!("[media] dedup mark failed: {e}; persisting");
                true
            }
        };
        if fresh {
            let _ = sqlite::inbound_seen::prune(&pool).await;
        }
        fresh
    }
}

/// Per-`Client` shutdown + single-start control for the three background
/// loops. `stopped` is raised by [`Client::stop`]; each `started*` is a
/// one-shot guard so re-calling the matching `start_*` on the *same* account
/// is a no-op, while a *different* (newly logged-in) `Client` gets its own
/// fresh `LoopsCtl` and can therefore start its own loops.
#[derive(Debug)]
struct LoopsCtl {
    stopped: std::sync::atomic::AtomicBool,
    presence_started: std::sync::atomic::AtomicBool,
    notify_started: std::sync::atomic::AtomicBool,
    redeliver_started: std::sync::atomic::AtomicBool,
    upgrade_started: std::sync::atomic::AtomicBool,
    group_key_redeliver_started: std::sync::atomic::AtomicBool,
}

impl LoopsCtl {
    fn new() -> Self {
        use std::sync::atomic::AtomicBool;
        Self {
            stopped: AtomicBool::new(false),
            presence_started: AtomicBool::new(false),
            notify_started: AtomicBool::new(false),
            redeliver_started: AtomicBool::new(false),
            upgrade_started: AtomicBool::new(false),
            group_key_redeliver_started: AtomicBool::new(false),
        }
    }
    fn stopped(&self) -> bool {
        self.stopped.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn stop(&self) {
        self.stopped
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
    fn try_start(&self, latch: &std::sync::atomic::AtomicBool) -> bool {
        latch
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            )
            .is_ok()
    }
}

#[derive(Debug)]
pub enum InboundGroup {
    Key {
        group_id: String,
    },
    Message {
        group_id: String,
        from: String,
        text: String,
    },
}

/// Resolve a stored media path to a live on-disk file. Newer rows store a path
/// relative to [`crate::identity::DeviceIdentity::home_dir()`] (so an iOS
/// sandbox container UUID reassigned on reinstall doesn't dangle it); older
/// rows hold an absolute path from a possibly-wiped container. Absolute+existing
/// paths are returned unchanged (a no-op for voice/image); otherwise resolve
/// against the current `home_dir()`, with a same-basename fallback that locates
/// the file anywhere under it.
pub fn resolve_media_path(stored: &str) -> std::path::PathBuf {
    use std::path::Path;
    let p = Path::new(stored);
    if p.is_absolute() && p.exists() {
        return p.to_path_buf();
    }
    let home = crate::identity::DeviceIdentity::home_dir();
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        home.join(p)
    };
    if abs.exists() {
        return abs;
    }
    if let Some(bn) = p.file_name().and_then(|s| s.to_str()) {
        if !bn.is_empty() {
            let mut stack = vec![home.clone()];
            while let Some(dir) = stack.pop() {
                if let Ok(rd) = std::fs::read_dir(&dir) {
                    for entry in rd.flatten() {
                        let fp = entry.path();
                        if fp.is_dir() {
                            stack.push(fp);
                        } else if fp.file_name().and_then(|s| s.to_str()) == Some(bn) {
                            return fp;
                        }
                    }
                }
            }
        }
    }
    abs
}

impl<D: DirectoryClient + ?Sized + 'static> Client<D> {
    pub async fn from_parts(
        account: Account,
        device: DeviceIdentity,
        dir: Arc<D>,
        base: &std::path::Path,
        profile: &str,
    ) -> anyhow::Result<Self> {
        let db_path = base.join(profile).join("messages.db");
        let db = sqlite::open(&db_path).await?;
        // `boot` needs a pool so the *serving* side of the moment channel can
        // read our own `social_posts` + media files when a friend requests them.
        let (running, events) = sw::boot(&device, Some(db.clone())).await?;

        let peer_b58 = device.peer_base58().to_string();
        let username = account.user_id().to_string();
        let (user_id, device_id) = sqlite::devices::bind_user_device(&db, &username, &peer_b58)
            .await
            .map_err(|e| anyhow::anyhow!("bind user+device: {e}"))?;
        tracing::debug!(
            "[client] from_parts: username={username} -> users.id={user_id}, peer={peer_b58} -> devices.id={device_id}, db={}",
            db_path.display()
        );
        let store = Arc::new(Store::with_sql(db, peer_b58));

        let groups_dir = DeviceIdentity::base_groups_dir(base, profile);
        let mut groups = BTreeMap::new();
        if groups_dir.is_dir() {
            for entry in std::fs::read_dir(&groups_dir)? {
                let path = entry?.path();
                if path.extension().map(|e| e == "json").unwrap_or(false) {
                    if let Ok(g) = Group::load(&account, &path) {
                        groups.insert(g.group_id.clone(), g);
                    }
                }
            }
        }

        let client = Self {
            account,
            device,
            dir,
            running,
            store,
            events: tokio::sync::Mutex::new(events),
            groups: RwLock::new(groups),
            groups_dir,
            wake_last: std::sync::Mutex::new(std::collections::HashMap::new()),
            groups_sync_last: std::sync::Mutex::new(0),
            loops: Arc::new(LoopsCtl::new()),
        };

        client.reconnect_groups();
        Ok(client)
    }

    /// Reserve a circuit-relay slot on every known relay (skipped when a
    /// circuit is already reserved). Split out of [`Self::reconnect_groups`]
    /// so relay auto-discovery can trigger it independently of group re-sub.
    pub fn reserve_relays(&self) {
        let have_circuit = self.running.listen_addrs.lock().unwrap().iter().any(|a| {
            a.iter()
                .any(|p| matches!(p, libp2p::multiaddr::Protocol::P2pCircuit))
        });
        if have_circuit {
            return;
        }
        let relays: Vec<(PeerId, Multiaddr)> = self.running.relays.lock().unwrap().clone();
        for (peer, base) in relays {
            if let Err(e) = self.running.cmd_tx.send(Cmd::ReserveRelay {
                relay_peer: peer,
                relay_addr: base,
            }) {
                tracing::warn!("reserve relay {peer}: {e}");
            }
        }
    }

    /// Ask the directory for available circuit relays (`GET /v1/relays`) and
    /// merge them into the local relay set, reserving a circuit on any that is
    /// new. `CHATX_RELAYS` keeps precedence: relays already configured via the
    /// environment are kept and the server's list only fills in what is missing.
    /// Fire-and-forget — a directory without relay discovery simply yields an
    /// empty list and this is a no-op.
    pub async fn discover_relays(&self) {
        if !self.running.relays.lock().unwrap().is_empty() {
            tracing::debug!("[dir] using relays from CHATX_RELAYS; skipping server discovery");
            return;
        }
        let server_relays = self.dir().list_relays();
        if server_relays.is_empty() {
            return;
        }
        let parsed = sw::parse_relay_strings(&server_relays);
        let mut existing = self.running.relays.lock().unwrap();
        for (peer, base) in parsed {
            if existing.iter().any(|(p, _)| *p == peer) {
                continue;
            }
            tracing::info!("[dir] discovered relay {peer} from directory");
            existing.push((peer, base));
        }
        drop(existing);
        self.reserve_relays();
    }

    /// Ask the directory for an operator-hosted STUN server (`GET /v1/stun`)
    /// and stash it in `stun::set_custom_servers` so the prewarm/fingerprint
    /// probe preferentially hits a STUN server reachable over the operator's
    /// network — this is useful on restricted networks where public STUN
    /// providers like `stun.l.google.com` are blocked on UDP. Fire-and-forget:
    /// a directory without a STUN endpoint simply returns an empty list (404
    /// on the endpoint) and we continue using the built-in public list.
    pub async fn discover_stun(&self) {
        let list = self.dir().list_stun();
        if list.is_empty() {
            return;
        }
        crate::stun::set_custom_servers(list.clone());
        tracing::info!(servers = ?list, "[dir] discovered STUN server from directory");
    }

    /// Ask the directory for a TURN server + shared secret
    /// (`GET /v1/turn`) and stash it in [`crate::turn::set_info`]. The
    /// client derives a time-limited credential from the secret on demand
    /// (see `chatx-media` ICE config path), so we only need to cache the
    /// `(url, secret)` announcement. Fire-and-forget: an older directory
    /// without the endpoint returns an empty payload and the client keeps
    /// operating without TURN (same degradation as no STUN).
    pub async fn discover_turn(&self) {
        let info = self.dir().fetch_turn();
        if info.addr.is_empty() || info.secret.is_empty() {
            return;
        }
        crate::turn::set_info(info.addr.clone(), info.secret.clone());
        tracing::info!(addr = %info.addr, "[dir] discovered TURN server from directory");
    }

    pub fn reconnect_groups(&self) {
        self.reserve_relays();

        let group_ids: Vec<String> = self.groups.read().keys().cloned().collect();
        for group_id in &group_ids {
            if let Err(e) = self.running.cmd_tx.send(Cmd::GroupSubscribe {
                group_id: group_id.clone(),
            }) {
                tracing::warn!("re-subscribe group {group_id}: {e}");
            }
        }
    }

    /// Ask the directory to wake up `peer_base58` so it dials this device
    /// back. This is the coordinator step of TCP hole-punching: when a direct
    /// dial to the peer fails (both behind NAT, no shared relay), asking the
    /// server to poke it causes it to dial us at the same instant we are trying
    /// to dial it, which opens both NAT mappings. Best-effort — returns `true`
    /// when the server accepted the request; callers should treat `false`
    /// (older server / offline) as "no punch available" and continue with the
    /// relay fallback.
    pub fn wake_peer(&self, peer_base58: &str) -> bool {
        if peer_base58 == self.peer_base58() {
            return false;
        }
        // Per-peer cooldown: don't hammer the server if this peer is flaky.
        let now = crate::message::now_ms();
        {
            let map = self.wake_last.lock().unwrap();
            if let Some(&last) = map.get(peer_base58) {
                if now.saturating_sub(last) < 30_000 {
                    tracing::debug!(peer = peer_base58, "[hole-punch] throttled (within 30 s)");
                    return false;
                }
            }
        }
        let me = self.peer_base58();
        let ok = self.dir().notify(peer_base58, &me);
        if ok {
            self.wake_last
                .lock()
                .unwrap()
                .insert(peer_base58.to_string(), now);
            tracing::info!(
                peer = peer_base58,
                "[hole-punch] requested server wake for peer"
            );
        } else {
            tracing::debug!(
                peer = peer_base58,
                "[hole-punch] notify unsupported or failed; proceeding to relay fallback"
            );
        }
        ok
    }

    /// Dial a peer by peer id, treating it as a wake response: resolve the
    /// peer's endpoints and initiate a dial. Called by the notice pump when
    /// the peer asked us (via `wake_peer`) to dial back. No-op when we are
    /// already connected to them or when the peer id is malformed — the pump
    /// keeps polling regardless.
    pub fn dial_peer_by_id(&self, peer_base58: &str) {
        let me = self.peer_base58();
        if peer_base58 == me {
            return;
        }
        if self.peer_connected_str(peer_base58) {
            tracing::debug!(
                peer = peer_base58,
                "[hole-punch] already connected; skipping"
            );
            return;
        }
        let _ = self.warm_dial_peer(peer_base58);
    }

    /// Cheap connected check that accepts a base-58 peer id string.
    pub fn peer_connected_str(&self, peer_base58: &str) -> bool {
        let Ok(pid) = peer_base58.parse::<PeerId>() else {
            return false;
        };
        self.running
            .connected
            .lock()
            .unwrap()
            .get(&pid)
            .copied()
            .unwrap_or(0)
            > 0
    }

    /// Whether dialing `peer` right now should be suppressed by the DM
    /// reconnection backoff. Uses a smaller base/cap than the group-dial
    /// backoff ([`sw::DM_RECONNECT_BASE_MS`]) because for two users who are
    /// actively chatting a 10s no-retry window is user-visible.
    fn dm_reconnect_suppressed(&self, peer_b58: &str) -> bool {
        let (last, fails) = match self
            .running
            .dial_backoff
            .lock()
            .unwrap()
            .get(peer_b58)
            .copied()
        {
            Some(v) => v,
            None => return false,
        };
        let elapsed = crate::message::now_ms().saturating_sub(last);
        let delay = sw::DM_RECONNECT_BASE_MS.saturating_mul(1u64 << fails.min(5));
        elapsed < delay.min(sw::DM_RECONNECT_MAX_MS)
    }

    /// After a DM peer's last live connection drops, proactively try to
    /// re-establish the link in the background so the pair recovers WITHOUT
    /// one of them having to send a fresh message or receive a server wake.
    ///
    /// Scope: only fires for DM peers (we have a DM conversation with this peer)
    /// AND only when we actually have a pending (undelivered) message to them.
    /// Group recovery is owned by the group tick loop / wake pump / §A
    /// escalation, none of which care about pending DMs.
    ///
    /// Bounded by the DM dial-backoff ([`Self::dm_reconnect_suppressed`]) so a
    /// dead/offline peer isn't re-dialed on every flap, and the actual dialing
    /// is offloaded to a background thread (mirrors the chat app's
    /// `load_chat_messages` warm-dial site) because `warm_dial_peer` blocks for
    /// up to ~12s of dial windows and this is called from the async event pump.
    ///
    /// No-op when: the peer is still connected (the swarm event guarantees we
    /// only get here on the last-connection close, but guard anyway for races),
    /// the backoff window hasn't elapsed, or we have no pending DM for them.
    pub async fn reconnect_dm_peer(self: &Arc<Self>, peer_b58: &str) {
        if peer_b58 == self.peer_base58() {
            return;
        }
        if self.peer_connected_str(peer_b58) {
            return; // a link is still up (or a dial in flight) — don't pile on
        }
        if self.dm_reconnect_suppressed(peer_b58) {
            return;
        }
        // Only reconnect a DM partner that actually has pending messages. This
        // is the user-visible "message stuck" case; it also naturally excludes
        // pure group members (no DM).
        let Some(pool) = self.store.pool() else {
            return;
        };
        match sqlite::queue::pending_count_for_peer(&pool, peer_b58).await {
            Ok(n) if n > 0 => {}
            Ok(_) => {
                tracing::debug!(
                    peer = peer_b58,
                    "[dm] disconnected — no pending DMs, skipping proactive reconnect"
                );
                return;
            }
            Err(e) => {
                tracing::debug!(peer = peer_b58, "[dm] pending_count query failed: {e}");
                return;
            }
        }
        self.dial_attempted(peer_b58);
        let client = self.clone();
        let peer = peer_b58.to_string();
        if let Err(e) = std::thread::Builder::new()
            .name("chatx-dm-reconnect".into())
            .spawn(move || {
                let _ = client.warm_dial_peer(&peer);
            })
        {
            tracing::warn!(peer = peer_b58, "[dm] reconnect spawn failed: {e}");
        } else {
            tracing::debug!(
                peer = peer_b58,
                "[dm] peer dropped — background reconnect started"
            );
        }
    }

    /// Current link state for a DM peer, as a stable token the UI maps to the
    /// header status dot:
    ///   - `""`         — not connected and no dial in flight  → red
    ///   - `"dialing"`  — a dial / hole-punch in progress      → grey + pulsing
    ///   - `"relay"`    — connected via a relay circuit        → yellow
    ///   - `"direct"`   — connected over a direct transport    → green
    ///
    /// Once a link is established it beats any in-flight dial. The established
    /// kind comes from `link_direct` / `link_relay`, incremented and
    /// decremented on `ConnectionEstablished` / `ConnectionClosed` from the
    /// connection's `endpoint` (`/p2p-circuit` => relay bucket, otherwise
    /// direct): a non-zero `link_direct` count means at least
    /// one live direct transport is up → **direct** (green); otherwise a
    /// non-zero `link_relay` count means the peer is reachable but only over
    /// a relay circuit → **relay** (yellow). Both zero (or the peer not in
    /// `connected`) → fall through to dial state / offline.
    pub fn peer_link(&self, peer_base58: &str) -> &'static str {
        let Ok(pid) = peer_base58.parse::<PeerId>() else {
            return "";
        };
        let connected = self
            .running
            .connected
            .lock()
            .unwrap()
            .get(&pid)
            .copied()
            .unwrap_or(0)
            > 0;
        if connected {
            let direct = self
                .running
                .link_direct
                .lock()
                .unwrap()
                .get(&pid)
                .copied()
                .unwrap_or(0);
            if direct > 0 {
                return "direct";
            }
            let relay = self
                .running
                .link_relay
                .lock()
                .unwrap()
                .get(&pid)
                .copied()
                .unwrap_or(0);
            if relay > 0 {
                return "relay";
            }
            // connected but neither bucket has a record (e.g. a stale count
            // before the first post-restart event) — conservatively report
            // relay rather than falsely claiming green.
            return "relay";
        }
        if self.running.dialing.lock().unwrap().contains(&pid) {
            return "dialing";
        }
        ""
    }

    /// Every peer we currently have a **live** link with (established
    /// connection in `running.connected`), with the best transport class
    /// we're using to reach them (`"direct" > "relay"`). Each peer is listed
    /// exactly once; the `peer_link(peer)` call handles that classification
    /// from the same state source, so this is the single source of truth
    /// for the status dot.
    ///
    /// Callers (e.g. `refresh_chat_conn`) intersect this list with their
    /// candidate set (the contact's device list) — a peer in this list AND
    /// in the candidate set must be a live link to a device of that user.
    pub fn linked_peers(&self) -> Vec<(String, &'static str)> {
        let connected = self.running.connected.lock().unwrap();
        let mut out = Vec::with_capacity(connected.len());
        for (p, n) in connected.iter() {
            if *n == 0 {
                continue; // stale count; the link itself is gone
            }
            let b58 = p.to_base58();
            let cls = if self
                .running
                .link_direct
                .lock()
                .unwrap()
                .get(p)
                .copied()
                .unwrap_or(0)
                > 0
            {
                "direct"
            } else if self
                .running
                .link_relay
                .lock()
                .unwrap()
                .get(p)
                .copied()
                .unwrap_or(0)
                > 0
            {
                "relay"
            } else {
                // connected but no direct/relay accounting — conservative
                // relay (the peer is at least reachable via non-direct).
                "relay"
            };
            out.push((b58, cls));
        }
        out
    }

    /// Every peer currently in the dialing set (`running.dialing`), as
    /// base58 strings. "Dialing" (grey) is a transient in-flight state and
    /// the status dot treats it as *lower* priority than any established
    /// link, so the caller can use this as a per-peer fallback signal
    /// after the linked list.
    pub fn dialing_peers(&self) -> Vec<String> {
        self.running
            .dialing
            .lock()
            .unwrap()
            .iter()
            .map(|p| p.to_base58())
            .collect()
    }

    /// Peers currently reachable **only** via a relay circuit: present in
    /// `link_relay` with a live count, but with zero direct links. These are
    /// the candidates for relay→direct promotion that [`Self::maybe_upgrade_relays`]
    /// re-dials (after the §A / DCUtR paths did not already succeed).
    fn relay_only_peers(&self) -> Vec<PeerId> {
        let relay = self.running.link_relay.lock().unwrap();
        let direct = self.running.link_direct.lock().unwrap();
        relay
            .iter()
            .filter(|(peer, n)| **n > 0 && direct.get(peer).copied().unwrap_or(0) == 0)
            .map(|(peer, _)| *peer)
            .collect()
    }

    /// Relay→direct upgrade round: for every peer currently connected only
    /// through a relay, re-issue a dial on the peer's **direct** (non-circuit)
    /// endpoints so libp2p re-contends the transport and — if a NAT mapping has
    /// now opened — promotes the link off the relay. Bounded per peer by a
    /// 30 s cooldown shared with the §A escalation path (`escalation_last`), so
    /// a peer we can't reach directly is not hammered on every 10 s tick.
    ///
    /// This is the proactive counterpart to the reactive paths that already
    /// exist: DCUtR (fires when `identify` learns a new public address over the
    /// circuit) and the §A `NewExternalAddrOfPeer` re-dial. Those only fire on
    /// *new* address information; this poller covers the case where we already
    /// have a direct candidate that simply failed before and may succeed now.
    fn maybe_upgrade_relays(&self) {
        let candidates = self.relay_only_peers();
        if candidates.is_empty() {
            return;
        }
        const COOLDOWN_MS: u64 = 30_000;
        let now = crate::message::now_ms();
        let last = self.running.escalation_last.lock().unwrap();
        let due: Vec<PeerId> = candidates
            .into_iter()
            .filter(|peer| {
                last.get(peer)
                    .map(|t| now.saturating_sub(*t) >= COOLDOWN_MS)
                    .unwrap_or(true)
            })
            .collect();
        drop(last);
        for peer in due {
            // Record the attempt (shared cooldown with §A) and clear the backoff
            // so the dial is actually attempted rather than suppressed.
            {
                let mut last = self.running.escalation_last.lock().unwrap();
                last.insert(peer, now);
            }
            self.running
                .dial_backoff
                .lock()
                .unwrap()
                .remove(&peer.to_base58());
            // Re-resolve to get the freshest endpoint set, keep only direct
            // (non-`/p2p-circuit`) candidates, and fan them out in parallel.
            let Ok(rec) = self.dir.resolve_device(&peer.to_base58()) else {
                continue;
            };
            let mut direct: Vec<Multiaddr> = Vec::new();
            for endpoint in &rec.endpoints {
                let Ok(addr) = endpoint.parse::<Multiaddr>() else {
                    continue;
                };
                // Keep only direct (non-circuit) candidates — that is exactly
                // the transport we are trying to promote to.
                if addr
                    .iter()
                    .any(|c| matches!(c, libp2p::multiaddr::Protocol::P2pCircuit))
                {
                    continue;
                }
                if unroutable_reason(&addr).is_some() {
                    continue;
                }
                if !direct.iter().any(|a| a == &addr) {
                    direct.push(addr);
                }
            }
            if direct.is_empty() {
                // No (re-)learnable direct candidate — there is nothing to
                // promote to. The relay link stays; the next tick will try again.
                continue;
            }
            tracing::info!(%peer, n = direct.len(), "[upgrade] relay→direct re-dial");
            if self
                .running
                .cmd_tx
                .send(Cmd::Dial {
                    peer,
                    addrs: direct,
                })
                .is_ok()
            {
                self.dial_attempted(&peer.to_base58());
            }
        }
    }

    /// Periodic relay→direct upgrade poller. Idempotent per `Client` (latched
    /// like the other background loops); exits on the next tick after `stop()`.
    /// Ticks every 10 s and calls [`Self::maybe_upgrade_relays`] (relay→direct
    /// promotion) plus [`Self::reserve_relays`].
    pub fn start_upgrade_loop(self: &Arc<Self>) {
        if !self.loops.try_start(&self.loops.upgrade_started) {
            return;
        }
        let client = self.clone();
        let _ = std::thread::Builder::new()
            .name("chatx-upgrade".to_string())
            .spawn(move || {
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(10));
                    let stopped = client.is_stopped();
                    client.maybe_upgrade_relays();
                    // Re-seat the relay circuit if it lapsed (relay server restart,
                    // reservation TTL expiry, tunnel drop). No-op in steady state —
                    // `reserve_relays` returns immediately when a `/p2p-circuit`
                    // listener is up — so this is an O(listeners) check plus the
                    // occasional `Cmd::ReserveRelay` when one is genuinely missing.
                    // Without this, a dropped reservation silently loses the
                    // guaranteed path until the next `reconnect_groups`.
                    client.reserve_relays();
                    if stopped {
                        break;
                    }
                }
            })
            .expect("spawn upgrade thread");
    }

    /// Run one notice-poll round: block (up to ~50 s) on the long-poll, and
    /// for every wake notice received, dial the sender back. Friend-kind
    /// notices (`fr_inquire`/`fr_accept`/`fr_reject`) are routed to
    /// [`ChatEvent::FriendAction`] on the injected channel so the UI can
    /// update its local `fr_requests` state. The background thread that the
    /// app pumps (see `start_notify_pump`) blocks up to ~50 s per round —
    /// no additional pacing needed.
    pub fn process_wakes(self: &Arc<Self>) -> u32 {
        let me = self.peer_base58();
        let notices = self.dir().poll_notices(&me);
        let mut dialed = 0u32;
        let injected = self.running.injected.clone();
        for n in notices {
            // Friend-kind events route through the `ChatEvent` channel so the
            // UI (which already pumps `next_event`) can observe them in the
            // same stream as P2P text/media/voice.
            if !n.kind.is_empty() && n.kind != "wake" {
                let evt = if n.kind == "profile_update" {
                    let user = n
                        .payload
                        .as_ref()
                        .and_then(|v| v.get("user"))
                        .and_then(|u| u.as_str())
                        .map(str::to_string)
                        .unwrap_or_default();
                    sw::ChatEvent::ProfileUpdate { user }
                } else if n.kind == "group_meta" {
                    let group_id = n
                        .payload
                        .as_ref()
                        .and_then(|v| v.get("group_id"))
                        .and_then(|u| u.as_str())
                        .map(str::to_string)
                        .unwrap_or_default();
                    sw::ChatEvent::GroupMetaChanged { group_id }
                } else {
                    sw::ChatEvent::FriendAction {
                        from_peer: n.from.clone(),
                        kind: n.kind.clone(),
                        payload: n.payload.clone().unwrap_or(serde_json::Value::Null),
                    }
                };
                let _ = injected.send(evt);
                continue;
            }
            if n.from == me {
                continue;
            }
            let peer = n.from.clone();
            tracing::info!(from = %n.from, at = n.at, "[hole-punch] received wake — dialing back");
            // `dial_peer_by_id` → `warm_dial_peer` blocks (up to ~12s of dial
            // windows) on the calling thread. This loop runs on the notify
            // thread whose long-poll just blocked ~50s, so doing the dial here
            // would hold that thread and, worse, a burst of wakes would dial
            // sequentially (3 notices × 12s = 36s). Run each dial on its own
            // background thread (mirrors the chat app's load_chat_messages
            // warm_dial site) so the pump keeps polling promptly. Best-effort:
            // a thread-spawn failure just means that peer waits for a redelivery
            // tick or the sender's next attempt — the wake itself was consumed.
            let client = self.clone();
            let log_peer = peer.clone();
            match std::thread::Builder::new()
                .name("chatx-wake-dial".into())
                .spawn(move || {
                    client.dial_peer_by_id(&peer);
                }) {
                Ok(_) => dialed += 1,
                Err(e) => tracing::warn!(%log_peer, "[hole-punch] wake-dial spawn failed: {e}"),
            }
        }
        dialed
    }

    /// Start the DM redelivery loop: a tokio task (on a dedicated thread with
    /// its own `current_thread` runtime) that scans `dm_send_queue` for due
    /// rows (~1.5 s cadence) and pushes them over the inbound link (the loop
    /// is passive — it only fires when the peer is already connected). On
    /// success the row is removed; on failure the pair's retry cooldown is
    /// bumped so a half-dead link is not re-hit every tick. Termination is by
    /// the 3-day deadline sweep (`sweep_expired`), not an attempt budget: the
    /// peer may be offline for days and still valid, so we keep deferring
    /// rather than giving up.
    ///
    /// The thread runs because the login flow invokes this from the Slint UI
    /// thread, which has no ambient tokio context (so `Handle::current()`
    /// would panic); a self-contained runtime also keeps pacing independent of
    /// the app's runtime.
    ///
    /// Idempotent per `Client` instance (per-instance latch); the loop exits
    /// on its next tick after `stop()` is called, so a new login on a
    /// different `Client` can start its own loop.
    pub fn start_dm_redeliver(self: &Arc<Self>) {
        if !self.loops.try_start(&self.loops.redeliver_started) {
            return;
        }
        let client = self.clone();
        let _ = std::thread::Builder::new()
            .name("chatx-dm-redeliver".to_string())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("build dm-redeliver runtime");
                rt.block_on(async {
                    let mut tick = tokio::time::interval(std::time::Duration::from_millis(1500));
                    // First tick fires immediately — pick up anything queued by
                    // a prior run (the app may restart while the peer is still
                    // offline and the local row is still SENDING).
                    loop {
                        tick.tick().await;
                        if client.is_stopped() {
                            break;
                        }
                        client.redeliver_due(None).await;
                    }
                });
            })
            .expect("spawn dm-redeliver thread");
    }

    /// Redelivery loop for P2P group keys that never reached a member
    /// (`deliver_group_key_all` queued the failure into
    /// [`sqlite::gkeyq`]). The key is the ONLY way a P2P member joins the
    /// group — without it they cannot decrypt anything — so unlike media DMs
    /// there is no deadline: we keep retrying while the group exists locally.
    ///
    /// Purely passive: a row is serviced **only** when the member is
    /// currently connected (`peer_connected_str`), so this never dials
    /// outbound. The real trigger is the `Connected`/`Discovered` fast-path
    /// in `process_event` (member dials in → immediate redelivery); this
    /// loop is the backstop for links that appear between the two (mDNS
    /// re-discovery, relay re-negotiation, peer reconnecting to a group we
    /// subscribed to).
    ///
    /// Rows self-clean: after each round any row whose group no longer
    /// exists locally or whose peer is no longer a member (owner left,
    /// member kicked) is dropped, so the table cannot grow unbounded.
    pub fn start_group_key_redeliver(self: &Arc<Self>) {
        if !self
            .loops
            .try_start(&self.loops.group_key_redeliver_started)
        {
            return;
        }
        let client = self.clone();
        let _ = std::thread::Builder::new()
            .name("chatx-group-key-redeliver".to_string())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("build group-key-redeliver runtime");
                rt.block_on(async {
                    let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
                    loop {
                        tick.tick().await;
                        if client.is_stopped() {
                            break;
                        }
                        client.redeliver_pending_group_keys(None).await;
                    }
                });
            })
            .expect("spawn group-key-redeliver thread");
    }

    /// One group-key redelivery round (see [`Self::start_group_key_redeliver`]).
    /// `peer` = `None` for the loop scan (all due rows), or a specific base58
    /// peer id for the Connected/Discovered fast-path (drain only its rows).
    pub async fn redeliver_pending_group_keys(&self, peer: Option<&str>) {
        let Some(pool) = self.store.pool() else {
            return;
        };
        let rows = match peer {
            Some(p) => sqlite::gkeyq::due_for_peer(&pool, p, 64).await,
            None => sqlite::gkeyq::due(&pool, 64).await,
        };
        let rows = match rows {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("[group-key-redeliver] scan failed: {e}");
                return;
            }
        };
        for row in rows {
            // The group vanished (owner left / deleted) — nothing to send.
            if self.get_group(&row.group_id).is_none() {
                let _ = sqlite::gkeyq::remove(&pool, &row.group_id, &row.peer_base58).await;
                continue;
            }
            // The member was kicked or is otherwise no longer in the group.
            if !self
                .get_group(&row.group_id)
                .map(|g| g.has(&row.peer_base58))
                .unwrap_or(false)
            {
                let _ = sqlite::gkeyq::remove(&pool, &row.group_id, &row.peer_base58).await;
                continue;
            }
            // Passive by design: only redeliver over a live link.
            if !self.peer_connected_str(&row.peer_base58) {
                continue;
            }
            if self
                .redeliver_group_key_once(&row.group_id, &row.peer_base58)
                .await
            {
                let _ = sqlite::gkeyq::remove(&pool, &row.group_id, &row.peer_base58).await;
                tracing::info!(
                    group = %row.group_id,
                    peer = %row.peer_base58,
                    "[group-key-redeliver] key delivered to reconnected member"
                );
            } else {
                let _ = sqlite::gkeyq::bump(&pool, &row.group_id, &row.peer_base58).await;
            }
        }
    }

    /// Re-send one group's key to one currently-connected member, awaiting
    /// the ack. Safe to call for a member that already has the key — the
    /// receiver rebuilds the `Group` from `resolve_group` + bundle, both
    /// idempotent.
    async fn redeliver_group_key_once(&self, group_id: &str, peer_base58: &str) -> bool {
        let g = match self.get_group(group_id) {
            Some(g) => g,
            None => return false,
        };
        let me = self.peer_base58();
        if peer_base58 == me {
            return true;
        }
        let their_e2e = match g.member(peer_base58) {
            Some(mi) => mi.e2e_public.clone(),
            None => return false,
        };
        let bundle = match group::seal_secret(self.account(), &their_e2e, &g.secret()) {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(
                    peer = peer_base58,
                    group = group_id,
                    "group-key redeliver: seal failed: {e}"
                );
                return false;
            }
        };
        let sealed = crate::account::b64(&bundle);
        let pid = match peer_base58.parse::<PeerId>() {
            Ok(p) => p,
            Err(_) => return false,
        };
        match self
            .deliver_group_key(group_id, peer_base58, pid, sealed)
            .await
        {
            Ok(true) => true,
            Ok(false) | Err(_) => false,
        }
    }

    /// One redelivery round. Two always-run steps, then per-row dispatch:
    ///  1. **Sweep expired rows** — any row past its 3-day `deadline_ms` (text
    ///     **and** media) is dropped and its local `messages` row flipped to
    ///     `FAILED`, which the app's badge reads as "failed".
    ///  2. **Dispatch due rows** — for each due row, send it **only if the peer
    ///     is already connected inbound** (never dials outbound). This loop is
    ///     purely passive: delivery to an offline peer is deferred until that
    ///     peer connects in (`Connected` re-invokes this, where the fastpath
    ///     succeeds). Rows to a disconnected peer are left untouched in
    ///     SQLite.
    ///
    /// `peer` = `None` to scan all due rows (polling-task path), or a specific
    /// base58 peer id to drain only its rows (event fast-path).
    pub async fn redeliver_due(&self, peer: Option<&str>) {
        let Some(pool) = self.store.pool() else {
            return;
        };

        // 1. Expiry sweep (media with a deadline). Returns the message ids to
        //    flip to FAILED.
        match sqlite::queue::sweep_expired(&pool).await {
            Ok(ids) => {
                for id in &ids {
                    let _ = self.store.set_status(*id, sqlite::STATUS_FAILED).await;
                }
                if !ids.is_empty() {
                    tracing::info!(
                        drained = ids.len(),
                        "[redeliver] swept expired media rows → FAILED"
                    );
                }
            }
            Err(e) => tracing::warn!("[redeliver] sweep_expired failed: {e}"),
        }

        // 2. Dispatch due rows (passive, fastpath-only).
        let res = match peer {
            Some(p) => sqlite::queue::due_for_peer(&pool, p, 64).await,
            None => sqlite::queue::due(&pool, 64).await,
        };
        let rows = match res {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!("[redeliver] due scan failed: {e}");
                return;
            }
        };
        if rows.is_empty() {
            return;
        }
        for row in rows {
            self.dispatch_redeliver(&pool, &row).await;
        }
    }

    /// Send one due queue row over the inbound link (if connected), or leave
    /// it queued (if not). Dispatches by the local message's type: text uses
    /// the text fastpath; voice / image / file are read back from their on-disk
    /// files and sent over the matching no-dial channel. On success the pair
    /// is dropped and the message marked `SENT` once no device is pending.
    /// File reads happen only when the peer is connected (so a large file is
    /// not pulled into memory on an offline tick).
    async fn dispatch_redeliver(&self, pool: &sqlite::Pool, row: &sqlite::queue::Row) {
        if !self.peer_connected_str(&row.peer_base58) {
            // Not inbound-connected: leave the row queued; `Connected` will
            // retry via this same path. No dial, no file I/O, no FAILED.
            tracing::debug!(
                msg_id = row.msg_id,
                peer = %row.peer_base58,
                "[redeliver] peer not inbound-connected, deferring"
            );
            return;
        }

        let Some(payload) = sqlite::messages::redeliver_payload(pool, row.msg_id)
            .await
            .ok()
            .flatten()
        else {
            // Local row missing (user deleted?) — drop the queue row for all
            // its devices.
            let _ = sqlite::queue::give_up(pool, row.msg_id).await;
            tracing::debug!(
                msg_id = row.msg_id,
                "[redeliver] local row missing — dropped"
            );
            return;
        };
        let (msg_type, media_path, text_content) = payload;

        // Media only: if the app's live `send_*_cmd` fan-out is currently in
        // flight for this `(msg, peer)` (it claims the pair for the full
        // send+ack window — image ack is deferred, so this can be seconds),
        // defer. Firing now would re-send a payload the live path already put
        // on the wire, and media has no receiver-side dedup → a real duplicate
        // bubble. Text (the `_` arm) is unaffected — text's ack is immediate
        // and covered by the receiver's `inbound_seen` dedup.
        if msg_type != sqlite::MSG_TYPE_TEXT && self.media_inflight(row.msg_id, &row.peer_base58) {
            tracing::debug!(
                msg_id = row.msg_id,
                peer = %row.peer_base58,
                "[redeliver] live send in flight for this pair, deferring"
            );
            return;
        }

        // Resolve the stored media path to a live on-disk file before reading
        // it back. Newer rows store a path RELATIVE to `home_dir()` (so a
        // reassigned iOS sandbox container UUID doesn't dangle the path); older
        // rows may hold an absolute path from a wiped container. `resolve_media_path`
        // handles both and falls back to a same-basename file under the current
        // `home_dir()`. Absolute+existing paths (e.g. voice/image) are returned
        // unchanged, so this is a no-op for those.
        // Send is async; the per-kind payload is already a local value. Each
        // arm returns `anyhow::Result<()>` (file read + nodial send).
        let outcome: anyhow::Result<()> = async {
            match (msg_type, media_path.clone()) {
                (sqlite::MSG_TYPE_VOICE, Some(path)) => {
                    let p = resolve_media_path(&path);
                    let buf =
                        std::fs::read(&p).map_err(|e| anyhow::anyhow!("read voice {p:?}: {e}"))?;
                    self.send_voice_nodial_from_buffer(
                        &row.peer_base58,
                        &buf,
                        Some(row.msg_id as u64),
                    )
                    .await
                }
                (sqlite::MSG_TYPE_IMAGE, Some(path)) => {
                    let p = resolve_media_path(&path);
                    let buf =
                        std::fs::read(&p).map_err(|e| anyhow::anyhow!("read image {p:?}: {e}"))?;
                    self.send_image_nodial(&row.peer_base58, buf, Some(row.msg_id as u64))
                        .await
                }
                (sqlite::MSG_TYPE_FILE, Some(path)) => {
                    let p = resolve_media_path(&path);
                    let buf =
                        std::fs::read(&p).map_err(|e| anyhow::anyhow!("read file {p:?}: {e}"))?;
                    self.send_file_nodial(
                        &row.peer_base58,
                        text_content.unwrap_or_default(),
                        buf,
                        Some(row.msg_id as u64),
                    )
                    .await
                }
                _ => self
                    .send_dm_fastpath(
                        &row.peer_base58,
                        &text_content.unwrap_or_default(),
                        row.msg_id as u64,
                    )
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}")),
            }
        }
        .await;

        match outcome {
            Ok(()) => {
                let _ = sqlite::queue::give_up_pair(pool, row.msg_id, &row.peer_base58).await;
                let remaining = sqlite::queue::pending_peers_for_msg(pool, row.msg_id)
                    .await
                    .unwrap_or_default();
                if remaining.is_empty() {
                    let _ = self.store.set_status(row.msg_id, sqlite::STATUS_SENT).await;
                    tracing::info!(
                        msg_id = row.msg_id,
                        peer = %row.peer_base58,
                        "[redeliver] DELIVERED over inbound link → SENT"
                    );
                } else {
                    tracing::info!(
                        msg_id = row.msg_id,
                        peer = %row.peer_base58,
                        still_pending = remaining.len(),
                        "[redeliver] DELIVERED on this device, others still pending"
                    );
                }
            }
            Err(why) => {
                tracing::warn!(
                    msg_id = row.msg_id,
                    peer = %row.peer_base58,
                    attempts = row.attempts + 1,
                    "[redeliver] send failed, cooling down ({why})"
                );
                // Push this pair's next attempt back by the next backoff step
                // (5s→15s→…→1h) so a half-dead link is not re-hit on every
                // redelivery tick (~1.5s). We never give up here — the peer may
                // simply be offline for days and still valid; termination is the
                // deadline sweep's job (see `sweep_expired` / `DM_DEADLINE_MS`).
                // A reconnection ignores this cooldown and drains immediately.
                let _ = sqlite::queue::bump(pool, row.msg_id, &row.peer_base58).await;
            }
        }
    }

    /// Voice fastpath that takes an already-decoded PCM buffer *with its
    /// on-file header stripped*. Reads rate/ch/dur from the `CHAV` magic
    /// prefix of the buffer (see `record::write_voice_clip`), because a
    /// redelivery has no capture time to recover those from.
    async fn send_voice_nodial_from_buffer(
        &self,
        peer_base58: &str,
        buf: &[u8],
        client_id: Option<u64>,
    ) -> anyhow::Result<()> {
        if buf.len() < 12 || &buf[0..4] != b"CHAV" {
            anyhow::bail!("voice nodial: bad clip header");
        }
        let rate = u32::from_le_bytes(buf[4..8].try_into().unwrap());
        let ch = u32::from_le_bytes(buf[8..12].try_into().unwrap()).max(1);
        let samples = (buf.len().saturating_sub(12) / (2 * ch as usize)).max(0) as u64;
        let duration_ms = if rate == 0 {
            0
        } else {
            (samples * 1000) / rate as u64
        };
        self.send_voice_nodial(
            peer_base58,
            buf[12..].to_vec(),
            rate,
            ch,
            duration_ms,
            client_id,
        )
        .await
    }

    /// Background thread that long-polls the directory for wake
    /// notices and dials the sender back on arrival. Safe to call multiple
    /// times — only the first call spawns.
    ///
    /// Idempotent per `Client` instance; the loop exits on the next
    /// long-poll return after `stop()` is called (so up to one server
    /// timeout ≈50s of latency in the worst case).
    pub fn start_notify_pump(self: &Arc<Self>) {
        if !self.loops.try_start(&self.loops.notify_started) {
            return;
        }
        let client = self.clone();
        let _ = std::thread::Builder::new()
            .name("chatx-notify-pump".to_string())
            .spawn(move || {
                loop {
                    let n = client.process_wakes();
                    if n == 0 {
                        // No notices in this window; the long-poll already blocked
                        // for the server timeout, which is the natural pacing. No
                        // additional sleep needed (and one would just delay the
                        // next punch by a second or two).
                    }
                    if client.is_stopped() {
                        break;
                    }
                }
            })
            .expect("spawn notify pump thread");
    }

    pub fn connect_to_group(&self, group_id: &str) -> Result<(), anyhow::Error> {
        let g = self
            .get_group(group_id)
            .ok_or_else(|| anyhow::anyhow!("unknown group {group_id}"))?;
        let me = self.peer_base58();
        let mut dials = 0usize;
        for pid_b58 in g.member_ids() {
            if pid_b58 == me {
                continue;
            }
            if dials >= sw::MAX_DIALS_PER_TICK {
                break;
            }
            let Ok(pid) = pid_b58.parse::<PeerId>() else {
                continue;
            };
            if self
                .running
                .connected
                .lock()
                .unwrap()
                .get(&pid)
                .copied()
                .unwrap_or(0)
                > 0
            {
                continue;
            }
            if self.dial_suppressed(&pid_b58) {
                continue;
            }
            let Ok(rec) = self.dir.resolve_device(&pid_b58) else {
                continue;
            };
            let Some(endpoint) = rec
                .endpoints
                .iter()
                .filter_map(|e| e.parse::<Multiaddr>().ok())
                .find(|a| unroutable_reason(a).is_none())
            else {
                continue;
            };
            if self
                .running
                .cmd_tx
                .send(Cmd::Connect {
                    peer: pid,
                    addr: endpoint,
                })
                .is_ok()
            {
                dials += 1;
                self.dial_attempted(&pid_b58);
            }
        }
        if dials > 0 {
            tracing::debug!("[group] connect_group {group_id}: dialed {dials} peers");
        }
        Ok(())
    }

    pub fn warm_dial_peer(&self, peer_base58: &str) -> Result<(), anyhow::Error> {
        let me = self.peer_base58();
        if peer_base58 == me {
            tracing::debug!("[dm] warm_dial skip: target is self");
            return Ok(());
        }
        let Ok(pid) = peer_base58.parse::<PeerId>() else {
            tracing::warn!("[dm] warm_dial skip: bad peer id {peer_base58}");
            return Ok(());
        };
        let conn_count = self
            .running
            .connected
            .lock()
            .unwrap()
            .get(&pid)
            .copied()
            .unwrap_or(0);
        if conn_count > 0 {
            // Stale `connected` count would silently skip every future dial —
            // log loudly so it's diagnosable. This is the "B stops trying to
            // reconnect A after a disconnect" bug: the counter leaked to >0.
            // tracing::debug!(
            //     "[dm] warm_dial skip {peer_base58}: already considered connected (count={conn_count})"
            // );
            return Ok(());
        }
        // Reach the peer by dialing every routable address it registered. A
        // single endpoint is often stale (NAT mapping changed), so fail over
        // across the candidates, and re-resolve the latest record between
        // passes so a fresh heartbeat lands before we give up. Loopback and
        // wildcard addresses are never dialed (`unroutable_reason`).
        // `swarm.dial` runs its own multi-addr failover with a ~5s default
        // timeout. Each dial attempt must outlive that, or we abandon an
        // in-flight dial and the "Timeout" fires before the handshake lands —
        // the exact A↔B startup failure: cross-subnet TCP+Noise didn't finish
        // within the old 1500ms window. Likewise keep more passes so we cover
        // the window where the peer is still booting and its fresh port hasn't
        // been heartbeated into the directory yet (we re-resolve each pass).
        const PASSES: usize = 2;
        let per_attempt = sw::DIAL_BACKOFF_DUR;
        const PASS_GAP: std::time::Duration = std::time::Duration::from_millis(800);
        const POLL: std::time::Duration = std::time::Duration::from_millis(100);

        for pass in 0..PASSES {
            if self.peer_connected(&pid) {
                return Ok(());
            }
            let rec = match self.dir.resolve_device(peer_base58) {
                Ok(rec) => rec,
                Err(e) => {
                    tracing::warn!("[dm] warm_dial resolve {peer_base58} failed: {e}");
                    break;
                }
            };
            let mut candidates: Vec<Multiaddr> = Vec::new();
            for endpoint in &rec.endpoints {
                let Ok(addr) = endpoint.parse::<Multiaddr>() else {
                    continue;
                };
                if let Some(reason) = unroutable_reason(&addr) {
                    tracing::debug!("[dm] warm_dial skip unroutable ({reason}): {addr}");
                    continue;
                }
                if !candidates.iter().any(|a| a == &addr) {
                    candidates.push(addr);
                }
            }
            if candidates.is_empty() {
                tracing::warn!("[dm] warm_dial skip {peer_base58}: no routable endpoints");
                break;
            }
            tracing::debug!(
                "[dm] warm_dial {peer_base58} pass={pass} candidates={}",
                candidates.len()
            );
            // Fan out per priority tier, in order LAN → Public → Relay:
            // dial every address in a tier in parallel (all `Cmd::Connect`
            // issued back-to-back, so libp2p's per-peer dialer races them) and
            // wait up to `per_attempt` for ANY of them to land. A hit in a
            // tier stops immediately; only on a full miss do we drop to the
            // next, more expensive tier. The relay circuit is the last-resort
            // fallback.
            let mut tiers: Vec<(EndpointPriority, Vec<&Multiaddr>)> = Vec::new();
            for addr in &candidates {
                let prio = endpoint_priority(addr);
                match tiers.iter_mut().find(|(p, _)| *p == prio) {
                    Some((_, v)) => v.push(addr),
                    None => tiers.push((prio, vec![addr])),
                }
            }
            tiers.sort_by_key(|(p, _)| *p);
            for (prio, tier_addrs) in tiers {
                if self.peer_connected(&pid) {
                    return Ok(());
                }
                for addr in &tier_addrs {
                    if self
                        .running
                        .cmd_tx
                        .send(Cmd::Connect {
                            peer: pid.clone(),
                            addr: (*addr).clone(),
                        })
                        .is_err()
                    {
                        continue;
                    }
                    tracing::debug!("[dm] warm_dial {peer_base58} -> {addr}");
                }
                let deadline = std::time::Instant::now() + per_attempt;
                while std::time::Instant::now() < deadline {
                    if self.peer_connected(&pid) {
                        tracing::debug!(
                            "[dm] warm_dial {peer_base58} connected via {:?} tier",
                            prio
                        );
                        return Ok(());
                    }
                    std::thread::sleep(POLL);
                }
            }
            if pass + 1 < PASSES {
                std::thread::sleep(PASS_GAP);
            }
        }
        Ok(())
    }

    fn peer_connected(&self, peer: &PeerId) -> bool {
        self.running
            .connected
            .lock()
            .unwrap()
            .get(peer)
            .copied()
            .unwrap_or(0)
            > 0
    }

    /// Acknowledgement outcome for a DM send. On success the peer's
    /// consecutive-failure run resets to zero. On failure it increments; once
    /// the run crosses `sw::SEND_FAIL_RESET_THRESHOLD` we *believe the link is
    /// wedged* (the `connected` count still says "up", but no ack is coming
    /// back — `dial_and_wait` would keep short-circuiting on that stale count).
    /// We then force-reset the link: `Cmd::Disconnect` tears every connection
    /// to the peer down (firing the `ConnectionClosed` that clears the dot +
    /// the dialer's "already connected" dedup), and clearing `known_addrs` makes
    /// the next send re-resolve the peer's endpoints from the *directory*
    /// (their current NAT mapping) instead of redialing the same stale cached
    /// address. This is the active fast path complementing the passive ping
    /// probe (`swarm.rs`, `ping_fails`).
    fn note_dm_ack(&self, peer: &PeerId, ok: bool) {
        if ok {
            self.running.send_fails.lock().unwrap().remove(peer);
            return;
        }
        let should_reset = {
            let mut m = self.running.send_fails.lock().unwrap();
            let n = *m.entry(*peer).or_insert(0) + 1;
            m.insert(*peer, n);
            tracing::warn!(%peer, n, "[dm] send-ack failed");
            if n >= sw::SEND_FAIL_RESET_THRESHOLD {
                let _ = m.remove(peer);
                true
            } else {
                false
            }
        };
        if should_reset {
            tracing::warn!(%peer, "[dm] send-ack reset threshold crossed — force-resetting wedged link");
            let _ = self.running.cmd_tx.send(sw::Cmd::Disconnect { peer: *peer });
            self.running.known_addrs.lock().unwrap().remove(peer);
            self.running.dial_backoff.lock().unwrap().remove(&peer.to_base58());
        }
    }

    fn dial_suppressed(&self, peer: &str) -> bool {
        let (last, fails) = {
            let m = self.running.dial_backoff.lock().unwrap();
            match m.get(peer) {
                Some(v) => *v,
                None => return false,
            }
        };
        let elapsed = crate::message::now_ms().saturating_sub(last);
        let delay = sw::DIAL_BACKOFF_BASE_MS.saturating_mul(1u64 << fails.min(6));
        elapsed < delay.min(sw::DIAL_BACKOFF_MAX_MS)
    }

    fn dial_attempted(&self, peer: &str) {
        let mut m = self.running.dial_backoff.lock().unwrap();
        let entry = m.entry(peer.to_string()).or_insert((0, 0));
        entry.0 = crate::message::now_ms();
        entry.1 = entry.1.saturating_add(1);
    }

    pub async fn bootstrap(
        profile: &str,
        user_id: impl Into<String>,
        passphrase: &str,
        dir: Arc<D>,
    ) -> anyhow::Result<(Self, Account)> {
        let uid = user_id.into();
        let keystore_path = DeviceIdentity::keystore_path(profile);

        if let Ok(ks) = account::Keystore::load(&keystore_path) {
            let acct = ks
                .open(passphrase)
                .map_err(|e| anyhow::anyhow!("keystore open: {e}"))?;
            if acct.user_id() != uid {
                anyhow::bail!(
                    "profile {profile} belongs to {existing}, pick a different profile for a new account (uid={uid})",
                    existing = acct.user_id()
                );
            }
            let device = DeviceIdentity::load_or_create(profile)?;
            let c = Self::from_parts(
                acct.clone(),
                device,
                dir,
                &DeviceIdentity::home_dir(),
                profile,
            )
            .await?;
            c.refresh_directory_auto(uid.clone()).await?;
            return Ok((c, acct));
        }

        let acct = Account::generate(&uid);
        let ks = acct
            .to_keystore(passphrase, account::KDF_ITERATIONS)
            .ok_or_else(|| anyhow::anyhow!("account holds no secret"))?;
        ks.save(&keystore_path)?;

        let device = DeviceIdentity::generate();
        device.save(&DeviceIdentity::device_path(profile))?;

        let c = Self::from_parts(
            acct.clone(),
            device,
            dir,
            &DeviceIdentity::home_dir(),
            profile,
        )
        .await?;
        c.refresh_directory_auto(uid.clone()).await?;
        Ok((c, acct))
    }

    pub async fn login(
        profile: &str,
        passphrase: &str,
        label: impl Into<String>,
        dir: Arc<D>,
    ) -> anyhow::Result<(Self, Account)> {
        let keystore_path = DeviceIdentity::keystore_path(profile);
        let ks = match account::Keystore::load(&keystore_path) {
            Ok(ks) => ks,
            Err(e) => {
                anyhow::bail!(
                    "not found locally: {path}\n  cause: {e}\n  fix: generate it on an approved\
                     device, then copy keystore.json into this profile dir (USB drive/cloud drive/email all work)",
                    path = keystore_path.display()
                )
            }
        };
        let acct = ks
            .open(passphrase)
            .map_err(|e| anyhow::anyhow!("keystore open: {e}"))?;
        let device = DeviceIdentity::load_or_create(profile)?;
        let c = Self::from_parts(
            acct.clone(),
            device,
            dir,
            &DeviceIdentity::home_dir(),
            profile,
        )
        .await?;
        c.refresh_directory_auto(label).await?;
        Ok((c, acct))
    }

    /// Like `login`, but unseals the keystore with a pre-derived 32-byte key
    /// (the PBKDF2 output of the password) instead of the password string.
    /// Used by auto-login so the plaintext password never needs to be cached.
    pub async fn login_key(
        profile: &str,
        key: &[u8; 32],
        label: impl Into<String>,
        dir: Arc<D>,
    ) -> anyhow::Result<(Self, Account)> {
        let keystore_path = DeviceIdentity::keystore_path(profile);
        let ks = account::Keystore::load(&keystore_path)
            .map_err(|e| anyhow::anyhow!("keystore load: {e}"))?;
        let acct = ks
            .open_key(key)
            .map_err(|e| anyhow::anyhow!("keystore open: {e}"))?;
        let device = DeviceIdentity::load_or_create(profile)?;
        let c = Self::from_parts(
            acct.clone(),
            device,
            dir,
            &DeviceIdentity::home_dir(),
            profile,
        )
        .await?;
        c.refresh_directory_auto(label).await?;
        Ok((c, acct))
    }

    pub async fn bootstrap_in(
        base: &std::path::Path,
        profile: &str,
        user_id: impl Into<String>,
        passphrase: &str,
        dir: Arc<D>,
    ) -> anyhow::Result<(Self, Account)> {
        let uid = user_id.into();
        let keystore_path = DeviceIdentity::base_keystore_path(base, profile);
        let device_path = DeviceIdentity::base_device_path(base, profile);

        if let Ok(ks) = account::Keystore::load(&keystore_path) {
            let acct = ks
                .open(passphrase)
                .map_err(|e| anyhow::anyhow!("keystore open: {e}"))?;
            if acct.user_id() != uid {
                anyhow::bail!(
                    "profile {profile} belongs to {existing}, pick a different one (uid={uid})",
                    existing = acct.user_id()
                );
            }
            let device = DeviceIdentity::load(&device_path)
                .map_err(|e| anyhow::anyhow!("load device: {e}"))?;
            let c = Self::from_parts(acct.clone(), device, dir, base, profile).await?;
            c.refresh_directory_auto(uid.clone()).await?;
            return Ok((c, acct));
        }

        let acct = Account::generate(&uid);
        let ks = acct
            .to_keystore(passphrase, account::KDF_ITERATIONS)
            .ok_or_else(|| anyhow::anyhow!("account holds no secret"))?;
        ks.save(&keystore_path)?;

        let device = DeviceIdentity::generate();
        device.save(&device_path)?;

        let c = Self::from_parts(acct.clone(), device, dir, base, profile).await?;
        c.refresh_directory_auto(uid.clone()).await?;
        Ok((c, acct))
    }

    pub async fn login_in(
        base: &std::path::Path,
        profile: &str,
        passphrase: &str,
        label: impl Into<String>,
        dir: Arc<D>,
    ) -> anyhow::Result<(Self, Account)> {
        let keystore_path = DeviceIdentity::base_keystore_path(base, profile);
        let device_path = DeviceIdentity::base_device_path(base, profile);
        let ks = match account::Keystore::load(&keystore_path) {
            Ok(ks) => ks,
            Err(e) => {
                anyhow::bail!(
                    "not found locally: {path}\n  cause: {e}",
                    path = keystore_path.display()
                )
            }
        };
        let acct = ks
            .open(passphrase)
            .map_err(|e| anyhow::anyhow!("keystore open: {e}"))?;
        let device = match DeviceIdentity::load(&device_path) {
            Ok(d) => d,
            Err(_) => {
                let d = DeviceIdentity::generate();
                d.save(&device_path)?;
                d
            }
        };
        let c = Self::from_parts(acct.clone(), device, dir, base, profile).await?;
        c.refresh_directory_auto(label).await?;
        Ok((c, acct))
    }

    pub fn approve_device(&self, target_peer: &str) -> anyhow::Result<Attestation> {
        let att = self.sign_attestation_for_resolve(target_peer, AttestationAction::Approve)?;
        let mut rec = self.dir.resolve_device(&att.device)?;
        rec.status = DeviceStatus::Approved;
        rec.attestation = Some(att.clone());
        rec.approved_at = att.approved_at;
        rec.approved_by = att.approver.clone();
        self.dir.upsert_device(&rec);

        self.heartbeat();
        Ok(att)
    }

    pub fn revoke_device(&self, target_peer: &str) -> anyhow::Result<Attestation> {
        let att = self.sign_attestation_for_resolve(target_peer, AttestationAction::Revoke)?;
        let mut rec = self.dir.resolve_device(&att.device)?;
        rec.status = DeviceStatus::Revoked;
        rec.attestation = Some(att.clone());
        rec.approved_at = att.approved_at;
        rec.approved_by = att.approver.clone();
        self.dir.upsert_device(&rec);
        Ok(att)
    }

    /// Delete a `Revoked` device record from the directory so it can escape
    /// what is otherwise a dead state (the state machine forbids
    /// `Revoked → Approved` and `Revoked → Pending`; only a fresh record via
    /// deletion re-enters the lifecycle).
    ///
    /// - If `target_peer` is the **current** device (the row the user taps
    ///   Reset on in their own account's device list), also re-register it
    ///   immediately: `refresh_directory_auto` re-derives the status from the
    ///   post-deletion directory state — root (only device) → auto-`Approved`,
    ///   or a freshly-`Pending` member another approved device can now Approve.
    /// - If it is a **sibling** device we also own, we can only delete its
    ///   record (we don't hold its keypair to re-register it); the sibling
    ///   re-registers on its own next launch.
    ///
    /// Returns the peer id that was removed.
    pub async fn reset_device(&self, target_peer: &str) -> anyhow::Result<String> {
        let deleted = self.dir.delete_device(target_peer)?;
        if !deleted {
            anyhow::bail!("no device record found for {target_peer} to reset");
        }
        let me = self.device.peer_base58().to_string();
        if target_peer == me {
            // Re-register our own device. `refresh_directory_auto` reads the
            // directory after deletion to decide root vs. member, so the old
            // `Revoked` record's absence is the whole point.
            self.refresh_directory_auto("member").await?;
        }
        Ok(target_peer.to_string())
    }

    fn sign_attestation_for_resolve(
        &self,
        target_peer: &str,
        action: AttestationAction,
    ) -> anyhow::Result<Attestation> {
        let me = self.dir.resolve_device(self.device.peer_base58())?;
        if me.user_id != self.account.user_id() {
            anyhow::bail!(
                "this device is not registered under user {}",
                self.account.user_id()
            );
        }
        if me.status != DeviceStatus::Approved {
            anyhow::bail!(
                "this device is {:?} — only APPROVED can issue attestations",
                me.status
            );
        }

        let target = self.dir.resolve_device(target_peer)?;
        if target.user_id != self.account.user_id() {
            anyhow::bail!(
                "target {} belongs to user {}, account {} has no permission to attest",
                target_peer,
                target.user_id,
                self.account.user_id()
            );
        }
        match (action, target.status) {
            (AttestationAction::Approve, DeviceStatus::Pending) => {}
            (AttestationAction::Revoke, DeviceStatus::Approved)
            | (AttestationAction::Revoke, DeviceStatus::Revoked) => {}
            (a, s) => anyhow::bail!("action={:?} inconsistent with target status {:?}", a, s),
        }

        let base = Attestation {
            user_id: self.account.user_id().to_string(),
            device: target.peer_id.clone(),
            device_pk: target.device_pk.clone(),
            action,
            approver: me.peer_id.clone(),
            approver_sign_pk: self.account.sign_pk().to_string(),
            approved_at: message::now_ms(),
            signature: String::new(),
        };
        let sig = self
            .account
            .sign_attestation(&base)
            .map_err(|e| anyhow::anyhow!("sign attestation: {e}"))?;
        Ok(Attestation {
            signature: sig,
            ..base
        })
    }

    pub fn heartbeat(&self) {
        let ep = self.endpoints_with_egress();
        // NAT diagnostics (transition-based, warn once per state change):
        // surface the "registered behind NAT, nobody can dial me" failure mode
        // only when we cross into / out of the non-routable state. If every
        // advertised endpoint is private and we have no relay circuit, cross-NAT
        // peers cannot reach us. Once we recover (public IP / relay appears) we
        // log info-level so the operator can see the state flip — but we do NOT
        // spam the same warn line every 31s heartbeat while still behind NAT.
        let has_public = ep.iter().any(|e| is_routable_public_or_circuit(e));
        static NAT_WARNED: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(false);
        if !has_public {
            if NAT_WARNED
                .compare_exchange(
                    false,
                    true,
                    std::sync::atomic::Ordering::Relaxed,
                    std::sync::atomic::Ordering::Relaxed,
                )
                .is_ok()
            {
                let stun_state = match stun::discover_cached() {
                    Some(profiles) if !profiles.is_empty() => profiles
                        .iter()
                        .map(|p| p.to_string())
                        .collect::<Vec<_>>()
                        .join(" | "),
                    _ => {
                        "STUN miss (outbound UDP blocked / offline / prewarm not done)".to_string()
                    }
                };
                tracing::warn!(
                    endpoints = %ep.join(","),
                    stun = %stun_state,
                    "no public or relay endpoint advertised — reachable only on the local LAN; \
                     cross-network dialing will fail. \
                     Check: (1) outbound UDP to ephemeral ports (2) CHATX_RELAYS configured \
                     (3) server /v1/relays has a usable relay"
                );
            }
        } else {
            if NAT_WARNED
                .compare_exchange(
                    true,
                    false,
                    std::sync::atomic::Ordering::Relaxed,
                    std::sync::atomic::Ordering::Relaxed,
                )
                .is_ok()
            {
                tracing::info!(
                    endpoints = %ep.join(","),
                    "routable public endpoint now advertised — cross-NAT dialing should succeed"
                );
            }
        }
        let user_rec = UserRecord {
            user_id: self.account.user_id().to_string(),
            e2e_public: self.account.e2e_public().to_string(),
            sign_pk: self.account.sign_pk().to_string(),
            seen: message::now_ms(),
        };
        self.dir.upsert_user(&user_rec);

        match self.dir.resolve_device(self.device.peer_base58()) {
            Ok(mut rec) => {
                rec.endpoints = ep;
                rec.seen = message::now_ms();
                self.dir.upsert_device(&rec);
            }
            Err(_) => {
                self.fallback_register();
            }
        }
    }

    /// Signal this account's background loops to exit. Idempotent and safe to
    /// call from any thread. Used on logout / user switch so a previous
    /// account's presence heartbeat, wake long-poll and DM redelivery no
    /// longer announce. Each `Client` owns its own flag, so a freshly
    /// logged-in account is unaffected and starts its own loops fresh.
    pub fn stop(&self) {
        self.loops.stop();
    }

    pub fn is_stopped(&self) -> bool {
        self.loops.stopped()
    }

    /// Start the presence-heartbeat thread. Idempotent per `Client` instance
    /// (the per-instance latch means re-calling this on the same account is a
    /// no-op); the thread exits on the next 31 s tick after `stop()` is
    /// called. A different `Client` (a new login) has its own latch and
    /// therefore starts its own thread.
    pub fn start_presence_loop(self: &Arc<Self>) {
        if !self.loops.try_start(&self.loops.presence_started) {
            return;
        }
        let client = self.clone();

        // Prewarm the STUN cache off the login/UI thread: `stun::discover()`
        // does blocking UDP I/O for up to ~18 s worst case (6 servers × 3 s
        // each). Run it in the presence thread before the first heartbeat so
        // endpoints already carry the public IP by the first announce.
        let prewarm = client.clone();
        let _ = std::thread::Builder::new()
            .name("chatx-stun-prewarm".to_string())
            .spawn(move || {
                let res = stun::discover();
                match res {
                    Ok(profiles) if !profiles.is_empty() => {
                        tracing::info!(
                            profiles = ?profiles,
                            "STUN prewarm OK (NAT fingerprint(s))"
                        )
                    }
                    Ok(_) => tracing::debug!(
                        "STUN prewarm: no fingerprint (outbound UDP blocked / offline)"
                    ),
                    Err(e) => tracing::warn!(%e, "STUN prewarm failed"),
                }
                // Trigger one immediate heartbeat so the directory learns our
                // new endpoints without waiting the 31 s tick. Skipped if the
                // account logged out before prewarm finished.
                if !prewarm.is_stopped() {
                    prewarm.heartbeat();
                }
            })
            .expect("spawn stun prewarm thread");

        let handle = std::thread::Builder::new()
            .name("chatx-presence".to_string())
            .spawn(move || {
                let mut tick = 0u32;
                loop {
                    tick = tick.wrapping_add(1);
                    std::thread::sleep(std::time::Duration::from_secs(31));
                    if client.is_stopped() {
                        break;
                    }
                    client.heartbeat();
                }
            })
            .expect("spawn presence thread");
        let _ = handle;
    }

    /// Build the endpoint list advertised to the directory.
    ///
    /// Layers, in order of preference by libp2p's dialer:
    ///   1. `listen_addrs` (UPnP-mapped, relay-circuit, or other
    ///      `ExternalAddrConfirmed` entries) — already public and dialable.
    ///   2. Per-family STUN `NatProfile` public IP + our real TCP/UDP listen
    ///      ports — one candidate per address family (IPv4 and IPv6), only
    ///      included when that family's fingerprint is **not EDM** (symmetric).
    ///      On EDM, the STUN-mapped port is the probe socket's port, not
    ///      our listen port, and destination-specific mappings mean the
    ///      advertised address would mislead dialers (the dialer would hit a
    ///      port the NAT assigned to a *different* destination).
    ///   3. LAN egress fallback — same-subnet peers.
    ///
    /// Lookup is non-blocking: [`stun::discover()`] does UDP I/O, so it
    /// runs in the prewarm thread started by
    /// [`Self::start_presence_loop`]. `endpoints()` returns the `base` (see
    /// above) without doing any network I/O.
    fn endpoints_with_egress(&self) -> Vec<String> {
        let mut base = self.endpoints();
        let profiles = stun::discover_cached().unwrap_or_default();

        // Pull the local listen ports straight off the Multiaddrs so we can
        // synthesize one public candidate per family against the *same* port
        // the corresponding stack is actually bound to (the dialer tries v4
        // and v6 independently; either one hitting a live listener is enough).
        let (tcp_port, udp_port) = {
            let addrs = self.running.listen_addrs.lock().unwrap();
            let mut t = None;
            let mut u = None;
            for m in addrs.iter() {
                for c in m.iter() {
                    if let libp2p::multiaddr::Protocol::Tcp(n) = c {
                        if n != 0 {
                            t = Some(n);
                        }
                    } else if let libp2p::multiaddr::Protocol::Udp(n) = c {
                        if n != 0 {
                            u = Some(n);
                        }
                    }
                }
            }
            (t, u)
        };

        if !profiles.is_empty() {
            if tcp_port.is_none() && udp_port.is_none() {
                tracing::warn!(
                    profiles = ?profiles,
                    "STUN public IP(s) known but no listening port known yet; \
                     advertising local endpoints only"
                );
            }
            for profile in &profiles {
                let is_edm = profile.mapping == crate::stun::Mapping::Edm;
                if is_edm {
                    tracing::debug!(
                        profile = %profile,
                        "EDM (symmetric NAT) fingerprint — skipping the STUN public \
                         candidate (it would advertise the STUN probe socket's \
                         mapped port, not our listen port). Relying on UPnP / \
                         relay-mapped addresses in `listen_addrs`, which are the \
                         only trustworthy public candidates on this host. TURN is \
                         the recommended path for this link."
                    );
                    continue;
                }
                let ip_proto = match profile.ip {
                    std::net::IpAddr::V4(_) => "ip4",
                    std::net::IpAddr::V6(_) => "ip6",
                };
                let public_ip = profile.ip;
                if let Some(port) = udp_port {
                    let cand = format!("/{ip_proto}/{public_ip}/udp/{port}/quic-v1");
                    if !base.iter().any(|a| a == &cand) {
                        base.push(cand);
                    }
                }
                if let Some(port) = tcp_port {
                    let cand = format!("/{ip_proto}/{public_ip}/tcp/{port}");
                    if !base.iter().any(|a| a == &cand) {
                        base.push(cand);
                    }
                }
            }
            // Order: LAN first, public STUN/egress in the middle, relay last.
            // `sort_by_key` is stable, so within each priority tier the
            // original (lexicographic) order is preserved.
            base.sort_by_key(|a| {
                a.parse::<Multiaddr>()
                    .map(|addr| endpoint_priority(&addr))
                    .unwrap_or(EndpointPriority::Lan)
            });
            return base;
        }

        // Fallback / same-subnet: the legacy LAN egress endpoint. Order LAN
        // first, relay last (stable within tier).
        let mut v = base;
        v.sort_by_key(|a| {
            a.parse::<Multiaddr>()
                .map(|addr| endpoint_priority(&addr))
                .unwrap_or(EndpointPriority::Lan)
        });
        if let Some(ip) = current_egress_ip() {
            if let Some(pos) = v.iter().position(|a| a.contains(&ip)) {
                v.swap_remove(pos);
            }
            if let Some(p) = v.iter().find_map(|a| tcp_port_of(a)) {
                v.insert(0, format!("/ip4/{ip}/tcp/{p}"));
            }
        }
        v
    }

    fn fallback_register(&self) {
        let is_approved = self
            .status()
            .map(|s| s == DeviceStatus::Approved)
            .unwrap_or(false);
        let status = if is_approved {
            DeviceStatus::Approved
        } else {
            DeviceStatus::Pending
        };
        self.register_device_rec("member", status);
    }

    fn register_device_rec(&self, label: &str, status: DeviceStatus) {
        let rec = DeviceRecord {
            user_id: self.account.user_id().to_string(),
            peer_id: self.device.peer_base58().to_string(),
            device_pk: self.device.public_base64(),
            e2e_public: self.account.e2e_public().to_string(),
            label: label.into(),
            endpoints: self.endpoints_with_egress(),
            status,
            proposer: String::new(),
            approved_by: String::new(),
            attestation: None,
            seen: message::now_ms(),
            approved_at: 0,
        };
        self.dir.upsert_device(&rec);
    }

    async fn refresh_directory_as_root(&self) -> anyhow::Result<()> {
        let user_rec = UserRecord {
            user_id: self.account.user_id().to_string(),
            e2e_public: self.account.e2e_public().to_string(),
            sign_pk: self.account.sign_pk().to_string(),
            seen: message::now_ms(),
        };
        self.dir.upsert_user(&user_rec);

        let my = self.device.peer_base58();
        let base = Attestation {
            user_id: self.account.user_id().to_string(),
            device: my.to_string(),
            device_pk: self.device.public_base64(),
            action: AttestationAction::Approve,
            approver: my.to_string(),
            approver_sign_pk: self.account.sign_pk().to_string(),
            approved_at: message::now_ms(),
            signature: String::new(),
        };
        let sig = self
            .account
            .sign_attestation(&base)
            .map_err(|e| anyhow::anyhow!("sign attestation (root): {e}"))?;
        let att = Attestation {
            signature: sig,
            ..base
        };

        let approved_at = message::now_ms();
        let device_rec = DeviceRecord {
            user_id: self.account.user_id().to_string(),
            peer_id: my.to_string(),
            device_pk: self.device.public_base64(),
            e2e_public: self.account.e2e_public().to_string(),
            label: "primary".into(),
            endpoints: self.endpoints_with_egress(),
            status: DeviceStatus::Approved,
            proposer: String::new(),
            approved_by: att.approver.clone(),
            attestation: Some(att),
            seen: message::now_ms(),
            approved_at,
        };
        self.dir.upsert_device(&device_rec);
        tracing::info!(
            user_id = %self.account.user_id(),
            me = my,
            "root device registered (APPROVED)"
        );
        Ok(())
    }

    async fn refresh_directory_as_member(&self, label: impl Into<String>) -> anyhow::Result<()> {
        let user_rec = UserRecord {
            user_id: self.account.user_id().to_string(),
            e2e_public: self.account.e2e_public().to_string(),
            sign_pk: self.account.sign_pk().to_string(),
            seen: message::now_ms(),
        };
        self.dir.upsert_user(&user_rec);

        let my = self.device.peer_base58();
        let existing = self
            .dir
            .resolve_device(my)
            .ok()
            .filter(|d| d.user_id == self.account.user_id());
        let (status, approved_by, attestation, approved_at) = match existing {
            Some(d) if d.status == DeviceStatus::Approved => (
                DeviceStatus::Approved,
                d.approved_by.clone(),
                d.attestation.clone(),
                d.approved_at,
            ),
            Some(d) => (
                d.status,
                d.approved_by.clone(),
                d.attestation.clone(),
                d.approved_at,
            ),
            None => (DeviceStatus::Pending, String::new(), None, 0),
        };

        let device_rec = DeviceRecord {
            user_id: self.account.user_id().to_string(),
            peer_id: my.to_string(),
            device_pk: self.device.public_base64(),
            e2e_public: self.account.e2e_public().to_string(),
            label: label.into(),
            endpoints: self.endpoints_with_egress(),
            status,
            proposer: String::new(),
            approved_by,
            attestation,
            seen: message::now_ms(),
            approved_at,
        };
        self.dir.upsert_device(&device_rec);
        tracing::info!(
            user_id = %self.account.user_id(),
            me = my,
            status = ?device_rec.status,
            "member device registered"
        );
        Ok(())
    }

    async fn refresh_directory_auto(&self, label: impl Into<String>) -> anyhow::Result<()> {
        self.dir.check()?;
        // Best-effort: learn the directory's circuit relays before we register,
        // so the freshly-announced endpoints already include a relay-circuit
        // address (the only NAT-traversal fallback when direct dial fails).
        self.discover_relays().await;
        // Same idea for STUN: pull the operator's own STUN server (if any) so
        // the prewarm probe (spawned by `start_presence_loop` after this
        // returns) can prefer it over the built-in public list — critical on
        // restricted networks where public STUN hosts are not UDP-reachable.
        self.discover_stun().await;
        // And TURN: the last-resort media relay for symmetric-NAT pairs that
        // STUN can't punch through. The announcement is cached and used by
        // the next `PeerCall::offer` / `PeerCall::answer` to build ICE.
        self.discover_turn().await;
        let my = self.device.peer_base58();
        if let Ok(existing) = self.dir.resolve_device(&my) {
            if existing.user_id == self.account.user_id() {
                return self.refresh_directory_as_member(label).await;
            }
        }

        let others = self
            .dir()
            .list_devices(self.account.user_id())
            .into_iter()
            .filter(|d| d.peer_id != my)
            .count();

        if others == 0 {
            self.refresh_directory_as_root().await
        } else {
            self.refresh_directory_as_member(label).await
        }
    }

    pub fn account(&self) -> &Account {
        &self.account
    }

    pub fn user_id(&self) -> &str {
        self.account.user_id()
    }

    pub fn device(&self) -> &DeviceIdentity {
        &self.device
    }

    pub fn peer_id(&self) -> PeerId {
        self.device.peer_id()
    }

    pub fn peer_base58(&self) -> String {
        self.device.peer_base58().to_string()
    }

    /// The currently-logged-in user's username (account id). Empty if not
    /// logged in or not derivable. Distinct from `peer_base58` — the username
    /// is shared across a user's devices; the peer id is per-device.
    pub fn current_username(&self) -> String {
        self.account.user_id().to_string()
    }

    pub fn e2e_public(&self) -> &str {
        self.account.e2e_public()
    }

    pub fn my_sign_pk(&self) -> &str {
        self.account.sign_pk()
    }

    pub fn status(&self) -> anyhow::Result<DeviceStatus> {
        let d = self.dir.resolve_device(self.device.peer_base58())?;
        Ok(d.status)
    }

    pub fn running(&self) -> Arc<Running> {
        Arc::clone(&self.running)
    }

    pub fn dir(&self) -> Arc<D> {
        Arc::clone(&self.dir)
    }

    pub fn store(&self) -> Arc<Store> {
        Arc::clone(&self.store)
    }

    /// Live AutoNAT reachability verdict — `true` iff an outside node dialed
    /// us back successfully on one of our advertised candidates. `false`
    /// covers both "behind a private / symmetric NAT" and "AutoNAT hasn't
    /// probed yet" — callers should treat the unknown state as *conservative*
    /// (advertise public candidate but flag lower confidence), not as
    /// "definitely symmetric".
    pub fn nat_public(&self) -> bool {
        self.running
            .nat_public
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn endpoints(&self) -> Vec<String> {
        let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        self.running
            .listen_addrs
            .lock()
            .unwrap()
            .iter()
            .map(|a| a.to_string())
            .for_each(|a| {
                seen.insert(a);
            });
        seen.into_iter().collect()
    }

    pub fn resolve_user(&self, user_id: &str) -> anyhow::Result<UserResolve> {
        self.dir.resolve_user_and_device(user_id)
    }

    pub fn resolve_user_registered(&self, user_id: &str) -> anyhow::Result<UserResolve> {
        self.dir.resolve_user_registered(user_id)
    }

    pub fn online_users(&self) -> Vec<UserResolve> {
        self.dir.list_users(self.device.peer_base58())
    }

    pub fn list_user_devices(&self, user_id: &str) -> Vec<DeviceRecord> {
        self.dir.list_devices(user_id)
    }

    pub fn my_devices(&self) -> Vec<DeviceRecord> {
        self.dir.list_devices(self.account.user_id())
    }

    pub fn pending_devices(&self) -> Vec<DeviceRecord> {
        self.dir.list_pending(self.account.user_id())
    }

    pub fn connect(&self, ur: &UserResolve) -> anyhow::Result<(PeerId, Multiaddr)> {
        let peer: PeerId = ur
            .device
            .peer_id
            .parse()
            .map_err(|e| anyhow::anyhow!("bad peer: {e}"))?;
        let first_addr = ur
            .device
            .endpoints
            .first()
            .ok_or_else(|| anyhow::anyhow!("device reported no endpoints"))?;
        let addr: Multiaddr = first_addr
            .parse()
            .map_err(|e| anyhow::anyhow!("bad endpoint: {e}"))?;
        self.running.cmd_tx.send(Cmd::Connect {
            peer,
            addr: addr.clone(),
        })?;
        Ok((peer, addr))
    }

    pub fn send_text(&self, peer: PeerId, text: &str) -> anyhow::Result<()> {
        let from = self.peer_base58();
        let e2e = self.e2e_public().to_string();
        self.running.cmd_tx.send(Cmd::SendText {
            peer,
            from,
            e2e,
            text: text.to_string(),
            ack_tx: None,
            client_id: None,
        })?;
        Ok(())
    }

    pub fn dial_peer(&self, peer_base58: &str) -> anyhow::Result<PeerId> {
        let rec = self
            .dir
            .resolve_device(peer_base58)
            .map_err(|e| anyhow::anyhow!("peer {peer_base58} not in directory: {e}"))?;
        let endpoint = rec
            .endpoints
            .first()
            .ok_or_else(|| anyhow::anyhow!("peer {peer_base58} is offline (no endpoints)"))?;
        let peer: PeerId = peer_base58
            .parse()
            .map_err(|e| anyhow::anyhow!("bad peer id: {e}"))?;
        let addr: Multiaddr = endpoint
            .parse()
            .map_err(|e| anyhow::anyhow!("bad endpoint: {e}"))?;
        self.running.cmd_tx.send(Cmd::Connect {
            peer: peer.clone(),
            addr,
        })?;
        Ok(peer)
    }

    pub fn send_audio(
        &self,
        peer: PeerId,
        rate: u32,
        ch: u32,
        data: Vec<u8>,
    ) -> anyhow::Result<()> {
        let from = self.peer_base58();
        let e2e = self.e2e_public().to_string();
        self.running.cmd_tx.send(Cmd::SendAudio {
            peer,
            from,
            e2e,
            rate,
            ch,
            data,
        })?;
        Ok(())
    }

    pub fn send_webrtc_signal(&self, peer: PeerId, payload: &str) -> anyhow::Result<()> {
        let from = self.peer_base58();
        let e2e = self.e2e_public().to_string();
        self.running.cmd_tx.send(Cmd::SendWebrtc {
            peer,
            from,
            e2e,
            payload: payload.to_string(),
        })?;
        Ok(())
    }

    /// Common dial + send-over-blob-channel plumbing. Resolves the peer's
    /// dialable endpoints in the directory, then for each endpoint dials and
    /// sends the binary request, waiting for the matching `PostResponse`.
    async fn dial_and_send_blob(
        &self,
        peer_base58: &str,
        op: crate::moment::PostReqOp,
        timeout: std::time::Duration,
    ) -> anyhow::Result<crate::moment::PostResponse> {
        let rec = self
            .dir
            .resolve_device(peer_base58)
            .map_err(|e| anyhow::anyhow!("device {peer_base58} not found: {e}"))?;
        if rec.endpoints.is_empty() {
            anyhow::bail!("device {peer_base58} is offline (no endpoints)");
        }
        let peer: PeerId = peer_base58
            .parse()
            .map_err(|e| anyhow::anyhow!("bad peer: {e}"))?;

        let mut candidates: Vec<Multiaddr> = Vec::new();
        for endpoint in &rec.endpoints {
            let Ok(addr) = endpoint.parse::<Multiaddr>() else {
                tracing::debug!("[moment] skip unparseable endpoint: {endpoint}");
                continue;
            };
            if let Some(reason) = unroutable_reason(&addr) {
                tracing::debug!("[moment] skip unroutable endpoint ({reason}): {addr}");
                continue;
            }
            candidates.push(addr);
        }
        if candidates.is_empty() {
            anyhow::bail!("device {peer_base58} has no dialable endpoint");
        }

        let mut last_err = String::new();
        for addr in &candidates {
            let id: u64 = rand::random();
            let req = crate::moment::PostRequest { id, op: op.clone() };
            let (tx, rx) = oneshot::channel::<anyhow::Result<crate::moment::PostResponse>>();
            if let Err(e) = self.running.cmd_tx.send(Cmd::Connect {
                peer: peer.clone(),
                addr: addr.clone(),
            }) {
                last_err = format!("cmd channel closed: {e}");
                continue;
            }
            if let Err(e) = self.running.cmd_tx.send(Cmd::SendBlob {
                peer,
                req,
                ack_tx: tx,
            }) {
                last_err = format!("cmd channel closed: {e}");
                continue;
            }
            match tokio::time::timeout(timeout, rx).await {
                Ok(Ok(Ok(resp))) => {
                    tracing::debug!("[moment] blob ok id={id} via {addr}");
                    return Ok(resp);
                }
                Ok(Ok(Err(e))) => {
                    tracing::warn!("[moment] blob to {addr} failed: {e}");
                    last_err = e.to_string();
                }
                Ok(Err(_)) => last_err = "peer dropped connection before response".to_string(),
                Err(_) => {
                    tracing::warn!("[moment] no response within {timeout:?} via {addr}");
                    last_err =
                        format!("no response within {timeout}s", timeout = timeout.as_secs());
                }
            }
        }
        anyhow::bail!("failed to sync from {peer_base58}: {last_err}");
    }

    /// Request metadata for posts in `(since, until]` from a friend's device.
    pub async fn request_post_list(
        &self,
        peer_base58: &str,
        since: i64,
        until: i64,
    ) -> anyhow::Result<Vec<crate::moment::PostMeta>> {
        let resp = self
            .dial_and_send_blob(
                peer_base58,
                crate::moment::PostReqOp::List { since, until },
                std::time::Duration::from_secs(10),
            )
            .await?;
        match resp.payload {
            crate::moment::PostPayload::List { posts } => Ok(posts),
            crate::moment::PostPayload::Image { .. } => {
                anyhow::bail!("unexpected Image response to a List request")
            }
            crate::moment::PostPayload::ReactAck { .. } => {
                anyhow::bail!("unexpected ReactAck response to a List request")
            }
            crate::moment::PostPayload::Err { msg } => anyhow::bail!("remote error: {msg}"),
        }
    }

    /// Request raw bytes of one image (`kind` 0=original, 1=preview).
    pub async fn request_post_image(
        &self,
        peer_base58: &str,
        ts: i64,
        which: u32,
        kind: u32,
    ) -> anyhow::Result<Vec<u8>> {
        let resp = self
            .dial_and_send_blob(
                peer_base58,
                crate::moment::PostReqOp::Image { ts, which, kind },
                std::time::Duration::from_secs(20),
            )
            .await?;
        match resp.payload {
            crate::moment::PostPayload::Image { bytes } => Ok(bytes),
            crate::moment::PostPayload::List { .. } => {
                anyhow::bail!("unexpected List response to an Image request")
            }
            crate::moment::PostPayload::ReactAck { .. } => {
                anyhow::bail!("unexpected ReactAck response to an Image request")
            }
            crate::moment::PostPayload::Err { msg } => anyhow::bail!("remote error: {msg}"),
        }
    }

    /// Send a viewer reaction (like / recommend / comment) to a post's
    /// canonical owner. `post_uid` is the post's immutable cross-device
    /// identity. We await the owner's `ReactAck` to log success, but the ack
    /// does not gate the local action (which already happened).
    pub async fn request_post_react(
        &self,
        peer_base58: &str,
        post_uid: i64,
        reaction: crate::moment::ReactionWire,
    ) -> anyhow::Result<bool> {
        let resp = self
            .dial_and_send_blob(
                peer_base58,
                crate::moment::PostReqOp::React {
                    post_uid,
                    reaction,
                },
                std::time::Duration::from_secs(10),
            )
            .await?;
        match resp.payload {
            crate::moment::PostPayload::ReactAck { applied, .. } => Ok(applied),
            crate::moment::PostPayload::Err { msg } => {
                tracing::warn!("[moment] react to {peer_base58} rejected: {msg}");
                Ok(false)
            }
            _ => {
                tracing::warn!("[moment] react to {peer_base58}: unexpected response");
                Ok(false)
            }
        }
    }

    /// Send a DM to `peer_base58` and wait for the peer's ack.
    ///
    /// Behaviour:
    /// 1. Pre-insert a local `status = SENDING` row (UI-visible immediately,
    ///    "发送中" bubble).
    /// 2. Enqueue the row into the DM send queue (so the redelivery task can
    ///    retry it if the peer is offline right now).
    /// 3. Attempt a live dial (round 1 = all known endpoints, round 2 = wake
    ///    peer and re-try).
    /// 4a. On ack: bump row to `sent`, drop the queue row, return chat id.
    /// 4b. On failure: keep both the local row and the queue row (attempts
    ///     remain 0 — the redelivery task will own the backoff). Return an
    ///     `Err` describing the last attempt; the UI shows a transient
    ///     "sending in background" notice and the bubble stays in SENDING
    ///     state until the peer acks or the 12-attempt budget (~10 h) is
    ///     exhausted, at which point the row flips to `failed`.
    ///
    /// **Text only** — media (voice/image/file) keeps the legacy "fail and
    /// let the user retry" semantics: `send_dm` is only used for
    /// `Kind::Text` rows and the queue table is only populated with text
    /// rows.
    /// Stage a text DM for delivery WITHOUT dialing: pre-insert the local
    /// `status = SENDING` row and enqueue it for redelivery, then return the
    /// chat id + local message id immediately. This is the part the UI calls
    /// **before** any network I/O so the "发送中" bubble appears instantly,
    /// even when the peer is offline.
    ///
    /// Returns `Ok((chat_id, msg_id))`. The local-row insert is the contract
    /// (the UI relies on the row existing right after this returns), so a db
    /// failure here is a hard error; the enqueue is best-effort on top.
    /// Resolve a peer's base58 id to its username (the stable key for DM
    /// conversations). Falls back to the raw base58 when the directory has
    /// no record, which still yields one row per *device* rather than per
    /// message — a known, acceptable degradation for peers that never
    /// announced a username.
    ///
    /// The directory stores (user_id -> devices). We know the peer's
    /// base58 device id but not their user id; `resolve_device` returns the
    /// device record carrying `user_id`. The account's `user_id` string is
    /// the username (a 1:1 account id); the local `users` table keeps the
    /// pretty display value under `users.username`, but the directory's
    /// `user_id` is the canonical stable key used across the wire.
    pub fn resolve_peer_username(&self, peer_base58: &str) -> String {
        match self.dir.resolve_device(peer_base58) {
            Ok(dev) if !dev.user_id.is_empty() => dev.user_id,
            _ => peer_base58.to_string(),
        }
    }

    /// Local-first variant of [`Self::resolve_peer_username`].
    ///
    /// Prefers the local `devices` + `users` tables (zero network) before
    /// falling back to the directory HTTP lookup. The local tables are
    /// populated the moment a contact is added, so this keeps resolving a
    /// peer's real username even when the signaling/directory server is
    /// down — without it, an inbound DM falls back to `dm:<base58>` and
    /// spawns a duplicate conversation instead of landing in the existing
    /// `dm:<username>` one.
    pub async fn resolve_peer_username_local(&self, peer_base58: &str) -> String {
        if let Some(pool) = self.store.pool() {
            if let Ok(Some(user_id)) =
                sqlite::devices::ensure_user_by_peer(&pool, peer_base58).await
            {
                if let Ok(Some(username)) = sqlite::users::username(&pool, user_id).await {
                    if !username.trim().is_empty() {
                        return username;
                    }
                }
            }
        }
        self.resolve_peer_username(peer_base58)
    }

    /// Enumerate every **approved device** the user `username` currently has
    /// registered in the directory. This is the fan-out list for a DM from
    /// the current user to that person: each entry is the dial target for
    /// one of the recipient's clients. The current user's own base58 is
    /// excluded (we never deliver a DM to ourselves) and empty ids are
    /// dropped.
    ///
    /// NOTE: uses the directory HTTP endpoint, which may be briefly empty.
    /// Callers that need the authoritative local device list (e.g. the DM
    /// status dot) should enumerate via the local SQLite `devices` table
    /// instead — the app layer has direct access to the pool and can do so
    /// without going through the directory.
    pub fn dm_devices_of_username(&self, username: &str) -> Vec<String> {
        if username.is_empty() {
            return Vec::new();
        }
        let me = self.peer_base58();
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for d in self.dir.list_devices(username) {
            if !d.peer_id.is_empty() && d.peer_id != me && seen.insert(d.peer_id.clone()) {
                out.push(d.peer_id);
            }
        }
        out
    }

    /// Enumerate **every approved, dial-able device** of `username` from the
    /// local SQLite `users` + `devices` tables — zero network. Intersection of
    /// the local `devices` table (rows exist when we saw/bind the device
    /// locally, e.g. at add-contact) and the in-memory `approved` set
    /// (peers we've actually completed an E2E handshake with — which itself
    /// only succeeds if the device's owner has approved it). This is the
    /// strongest local guarantee of "Approved" without a round-trip.
    ///
    /// Returns an empty `Vec` when the username is unknown locally, has no
    /// device rows, or none have completed an E2E handshake yet — callers
    /// fall back to the directory in that case (first-ever exchange with a
    /// fresh contact, or a newly-approved device we haven't connected to
    /// since).
    pub async fn local_dm_devices(&self, username: &str) -> Vec<String> {
        let Some(pool) = self.store.pool() else {
            return Vec::new();
        };
        let me = self.peer_base58();
        let approved: std::collections::HashSet<String> = {
            let set = self.running.approved.lock().unwrap();
            let mut out = std::collections::HashSet::new();
            for p in set.iter() {
                out.insert(p.to_base58());
            }
            out
        };
        let local = match sqlite::devices::peers_by_username(&pool, username).await {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!("[dm] local devices query failed for {username}: {e}");
                return Vec::new();
            }
        };
        local
            .into_iter()
            .filter(|p| !p.trim().is_empty() && *p != me && approved.contains(p.as_str()))
            .collect()
    }

    /// Stage a text DM for delivery to **every approved device** of the
    /// target user, and return the (chat_id, msg_id) pair so the caller can
    /// immediately drive the live-delivery phase.
    ///
    /// The local `messages` row is single (one row per logical DM); only the
    /// redelivery queue is per-(message, device): each device of the target
    /// user gets its own retry budget.
    ///
    /// `peer_base58` is the base58 id the caller already knows — typically
    /// the contact's primary device. When the user's full device list isn't
    /// reachable through the directory (e.g. user not yet announced), we
    /// fall back to enqueuing for that single known device.
    pub async fn queue_dm_text(
        &self,
        peer_base58: &str,
        text: &str,
    ) -> anyhow::Result<(String, i64)> {
        // Legacy path: two directory HTTP round-trips
        // (`GET /v1/devices/{peer}` + `GET /v1/users/{username}/devices`).
        // `queue_dm_text_ex` is the HTTP-free variant for callers that
        // already know the username + device list (the chat app's hot path
        // always does — it reads them from the local `contacts` table).
        let username = self.resolve_peer_username(peer_base58);
        let devices = {
            let ds = self.dm_devices_of_username(&username);
            if ds.is_empty() {
                vec![peer_base58.to_string()]
            } else {
                ds
            }
        };
        self.queue_dm_text_ex(&username, &devices, text).await
    }

    /// Fast-path variant of [`Self::queue_dm_text`] for callers that already
    /// know the target user's **username** and the **device fan-out list**.
    ///
    /// Used by the chat app's send path (`send_chat_message`), which builds
    /// `username` from the `dm:<username>` conversation key and `devices`
    /// from the local `chats` / `contacts` tables — neither value requires
    /// a directory round-trip, so this saves **two HTTP requests per DM
    /// send** versus [`Self::queue_dm_text`].
    ///
    /// Semantics are otherwise identical: one local `messages` row in state
    /// `SENDING` (msg id returned), plus one `dm_send_queue` row per device
    /// for redelivery. Returns `(chat_id, msg_id)`.
    ///
    /// Caller invariants (enforced in this fn, not just by convention):
    ///   - `username` must be non-empty; the `dm:` chat id is derived directly
    ///     from it (`store::dm_chat_id`).
    ///   - `devices` must be non-empty and must not contain the sender's own
    ///     base58 (delivered to self would loop the message); this fn guards
    ///     both.
    pub async fn queue_dm_text_ex(
        &self,
        username: &str,
        devices: &[String],
        text: &str,
    ) -> anyhow::Result<(String, i64)> {
        let username = username.trim();
        if username.is_empty() {
            anyhow::bail!("queue_dm_text_ex: empty username");
        }
        let me = self.peer_base58();
        let mut dev_set: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for d in devices {
            let d = d.trim();
            if d.is_empty() || *d == me {
                continue;
            }
            dev_set.insert(d.to_string());
        }
        if dev_set.is_empty() {
            anyhow::bail!(
                "queue_dm_text_ex: no valid device for username={username} \
                 (devices passed in were empty, blank, or all self)"
            );
        }
        let chat = store::dm_chat_id(username);
        let msg_id = self.store.insert_mine_sending(&chat, text).await?;
        if let Some(pool) = self.store.pool() {
            let deadline = sqlite::now_ms() + sqlite::queue::DM_DEADLINE_MS;
            for dev in &dev_set {
                let _ = sqlite::queue::enqueue(&pool, msg_id, dev, &chat, Some(deadline)).await;
            }
        }
        tracing::debug!(
            "[dm] queued(username) username={username} devices={} msg_id={msg_id} chat={chat}",
            dev_set.len()
        );
        Ok((chat, msg_id))
    }

    /// Attempt live delivery of an already-queued text DM to **one** device
    /// of the target user. Returns `Ok(true)` on ack (the (msg, device)
    /// pair is dropped from the redelivery queue), `Ok(false)` on failure
    /// (this device stays queued; the redelivery task owns its backoff).
    ///
    /// Delivery to a user's other devices is the caller's responsibility —
    /// invoke this once per device in the fan-out list.
    ///
    /// When a device is successfully delivered, the local `messages` row
    /// flips to `SENT` only if **no other** devices for this message are
    /// still pending — otherwise it stays `SENDING` until every device has
    /// acked or been given up on (driven by `redeliver_due`).
    pub async fn deliver_dm(
        &self,
        msg_id: i64,
        peer_base58: &str,
        text: &str,
    ) -> anyhow::Result<bool> {
        // Fast path: a live connection is already up → send and wait for the
        // peer's ack WITHOUT dialing. Saves the entire dial sequence (up to
        // ~6s × N candidate addresses) for the common case where the peer is
        // still reachable over the existing transport.
        //
        // On any miss (no link yet, or the in-flight Send timed out / the peer
        // dropped us) fall through to the dialing `try_send_dm_once` path, which
        // owns round-1 (fresh endpoints) + round-2 (wake + retry). This is safe
        // against the theoretical double-deliver from a fastpath Send that made
        // it over but lost its ACK: the receiver dedups redeliveries by
        // `client_id` (see `process_event`'s inbound dedup), so a duplicate is
        // dropped, not stored twice. Recovering here (dial now) is also faster
        // than deferring to the 1.5s redelivery tick.
        let outcome = match self
            .send_dm_fastpath(peer_base58, text, msg_id as u64)
            .await
        {
            Ok(()) => Ok(()),
            Err(_) => {
                self.try_send_dm_once(peer_base58, text, msg_id as u64)
                    .await
            }
        };
        let acked = outcome.is_ok();
        // Track consecutive failures and force-reset a wedged link once the run
        // crosses the threshold. Hooked here (once per user-visible send) rather
        // than at each `send_with_ack` — the dialing path retries internally
        // (round 1 + round 2), which would over-count and trip the threshold on
        // a single send.
        if let Ok(pid) = peer_base58.parse::<PeerId>() {
            self.note_dm_ack(&pid, acked);
        }
        match outcome {
            Ok(()) => {
                if let Some(pool) = self.store.pool() {
                    let _ = sqlite::queue::give_up_pair(&pool, msg_id, peer_base58).await; // drop this device's queue row
                    // Only mark the local message row SENT once every device
                    // for this message has acked (or been given up on). If any
                    // other device is still pending, leave the row as SENDING
                    // so the UI keeps showing a "sending" badge until the last
                    // device lands.
                    let still_pending = sqlite::queue::pending_peers_for_msg(&pool, msg_id)
                        .await
                        .unwrap_or_default();
                    if still_pending.is_empty() {
                        let _ = self.store.set_status(msg_id, sqlite::STATUS_SENT).await;
                        tracing::info!("[dm] all devices acked — row → SENT (msg={msg_id})");
                    } else {
                        tracing::debug!(
                            "[dm] device acked peer={peer_base58}; {} device(s) still pending",
                            still_pending.len()
                        );
                    }
                } else {
                    tracing::debug!("[dm] delivered peer={peer_base58} (no sql pool)");
                }
                Ok(true)
            }
            Err(why) => {
                tracing::info!(
                    "[dm] live deliver failed peer={peer_base58} ({why}); redelivery loop owns it"
                );
                Ok(false)
            }
        }
    }

    /// Send a DM in one shot: [`queue_dm_text`] + [`deliver_dm`].
    ///
    /// **Text only** — media (voice/image/file) keeps the legacy "fail and
    /// let the user retry" semantics: `send_dm` is only used for
    /// `Kind::Text` rows and the `dm_send_queue` table is only populated with
    /// text rows.
    /// Send a text DM in one shot to **every approved device** of the target
    /// user (the username is resolved from `peer_base58` when the directory
    /// knows it, otherwise the raw base58 is used as the fallback recipient).
    ///
    /// Returns the chat id (`dm:<username>`). Individual devices that failed
    /// a live attempt are left in the redelivery queue — their retry is
    /// owned by `start_dm_redeliver` / `redeliver_due`.
    ///
    /// **Text only** — media (voice/image/file) has a separate "fail and let
    /// the user retry" path per device.
    pub async fn send_dm(&self, peer_base58: &str, text: &str) -> anyhow::Result<String> {
        let (chat, msg_id) = self.queue_dm_text(peer_base58, text).await?;
        let username = self.resolve_peer_username(peer_base58);
        let devices = {
            let ds = self.dm_devices_of_username(&username);
            if ds.is_empty() {
                vec![peer_base58.to_string()]
            } else {
                ds
            }
        };
        let mut any_ok = false;
        for dev in &devices {
            match self.deliver_dm(msg_id, dev, text).await {
                Ok(true) => {
                    any_ok = true;
                }
                Ok(false) => {
                    // Live attempt missed — the device is still queued;
                    // redelivery task owns its backoff.
                }
                Err(e) => {
                    tracing::warn!("[dm] deliver_dm({dev}) failed: {e}");
                }
            }
        }
        if !any_ok {
            tracing::debug!(
                "[dm] no device acked on the live pass ({devices:?}); redelivery task owns it"
            );
        }
        Ok(chat)
    }

    /// Fast path: if a live connection to `peer` is already established (green
    /// or yellow dot — see `peer_link`), send the DM and wait for the peer's
    /// ack WITHOUT any dialing. Saves the entire dial sequence (up to ~6s per
    /// candidate address × N candidates) for the common case where the peer is
    /// still reachable over the existing transport.
    ///
    /// Returns `Ok(())` on peer ack. Any `Err` — no link yet (the `"NO_PATH"`
    /// sentinel), a failed in-flight Send, a dropped connection, or an ack
    /// timeout — is indistinguishable to the caller: [`Self::deliver_dm`] falls
    /// through to the dialing [`Self::try_send_dm_once`] path in every case,
    /// which owns round-1 (fresh endpoints) + round-2 (wake + retry). Safe
    /// against a lost-ACK double-deliver because the receiver dedups by
    /// `client_id`.
    async fn send_dm_fastpath(
        &self,
        peer_base58: &str,
        text: &str,
        client_id: u64,
    ) -> Result<(), String> {
        let Ok(pid) = peer_base58.parse::<PeerId>() else {
            return Err("NO_PATH".into());
        };
        if self
            .running
            .connected
            .lock()
            .unwrap()
            .get(&pid)
            .copied()
            .unwrap_or(0)
            == 0
        {
            return Err("NO_PATH".into());
        }
        let from = self.peer_base58();
        let e2e = self.e2e_public().to_string();
        let (tx, rx) = oneshot::channel::<anyhow::Result<()>>();
        let text_owned = text.to_string();
        if let Err(e) = self.running.cmd_tx.send(swarm::Cmd::SendText {
            peer: pid,
            from,
            e2e,
            text: text_owned,
            ack_tx: Some(tx),
            client_id: Some(client_id),
        }) {
            // Command channel closed (swarm runtime gone). Return an error; the
            // caller falls through to the dialing path, which will fail fast
            // here too (no runtime) and hand off to the redelivery loop.
            return Err(format!("cmd channel closed: {e}"));
        }
        let timeout = std::time::Duration::from_secs(8);
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(()))) => {
                tracing::debug!(peer = peer_base58, "[dm] fastpath delivered (no dial)");
                Ok(())
            }
            Ok(Ok(Err(e))) => Err(e.to_string()),
            Ok(Err(_)) => Err("peer connection dropped before ack".into()),
            Err(_) => Err(format!("no ack from peer within {}s", timeout.as_secs())),
        }
    }

    /// Dial `peer` in **priority tiers** (LAN → Public → Relay) and await up
    /// to `wait` per tier for the connection to come up. Returns `true` when
    /// at least one link is established. Used by `try_send_dm_once` round 1 / 2
    /// in place of the old serial `Connect` + `SendText` loop.
    ///
    /// Addresses within a tier race in parallel (libp2p's dialer contended
    /// over the whole peer address book); we only advance to the next, more
    /// expensive tier once the current one has had its full `wait` window and
    /// nothing landed. Relay circuits are the last-resort fallback — we do not
    /// want the relay to win the race on a LAN pair just because it was in
    /// the candidate list.
    ///
    /// The wait is a polling loop on the `connected` map (cheap: a single
    /// mutex read per 50 ms); libp2p's actual dial fan-out runs independently
    /// on the swarm's own task, so this never blocks the event loop.
    async fn dial_and_wait(
        &self,
        peer: &PeerId,
        addrs: Vec<Multiaddr>,
        wait: std::time::Duration,
    ) -> bool {
        if self.peer_connected(peer) {
            return true;
        }
        if addrs.is_empty() {
            return false;
        }
        let mut tiers: Vec<(EndpointPriority, Vec<Multiaddr>)> = Vec::new();
        for addr in addrs {
            let prio = endpoint_priority(&addr);
            match tiers.iter_mut().find(|(p, _)| *p == prio) {
                Some((_, v)) => v.push(addr),
                None => tiers.push((prio, Vec::new())),
            }
        }
        tiers.sort_by_key(|(p, _)| *p);
        for (prio, tier_addrs) in tiers {
            if self.peer_connected(peer) {
                return true;
            }
            tracing::debug!(%peer, ?prio, n = tier_addrs.len(), "[dm] dial tier fan-out");
            for addr in tier_addrs {
                if let Err(e) = self
                    .running
                    .cmd_tx
                    .send(Cmd::Connect { peer: *peer, addr })
                {
                    tracing::warn!(%peer, err = %e, "[dm] Cmd::Connect dropped (channel closed)");
                    return self.peer_connected(peer);
                }
            }
            let deadline = std::time::Instant::now() + wait;
            loop {
                if self.peer_connected(peer) {
                    return true;
                }
                let now = std::time::Instant::now();
                if now >= deadline {
                    break;
                }
                let remaining = deadline - now;
                let poll = std::time::Duration::from_millis(50).min(remaining);
                tokio::time::sleep(poll).await;
            }
        }
        let connected = self.peer_connected(peer);
        if !connected {
            // Every tier failed: the cached address (typically a stale relay
            // circuit) is dead. Invalidate it so the next send re-resolves the
            // peer's endpoints from the directory instead of redialing the same
            // stale slot — without this the stale entry would keep masking the
            // directory (up to `ADDR_CACHE_TTL_MS`) and the DM would stay red.
            self.running.known_addrs.lock().unwrap().remove(peer);
        }
        connected
    }

    /// Live dial attempt (round 1 = all endpoints, round 2 = wake + retry).
    /// Returns `Ok(())` on peer ack or `Err(last_err_description)`. Does NOT
    /// touch the local message row or queue — that's the caller's job so
    /// both the sync `send_dm` path and the async redelivery path can share
    /// the same dial logic.
    ///
    /// `client_id` is the stable sender-local id of this logical message; it
    /// is carried on every attempt so the receiver can dedup a redelivery.
    async fn try_send_dm_once(
        &self,
        peer_base58: &str,
        text: &str,
        client_id: u64,
    ) -> Result<(), String> {
        let peer: PeerId = peer_base58.parse().map_err(|e| format!("bad peer: {e}"))?;

        let from = self.peer_base58();
        let e2e = self.e2e_public().to_string();
        let send_timeout = std::time::Duration::from_secs(8);
        let dial_wait = sw::DIAL_BACKOFF_DUR;

        let mut last_err: String;

        // Step 1 — resolve candidate endpoints. Prefer the local
        // `known_addrs` cache (written on `ConnectionEstablished` and
        // `NewExternalAddrOfPeer` events — see `swarm.rs`) to skip the
        // `GET /v1/devices/{peer}` HTTP round-trip. On a miss / TTL expiry,
        // fall back to the directory; this path also covers first-contact
        // peers and the case where the peer's NAT mapping has rotated.
        let cached: Vec<Multiaddr> = {
            let m = self.running.known_addrs.lock().unwrap();
            let now = crate::message::now_ms();
            let a = m.get(&peer);
            if let Some(v) = a {
                if now.saturating_sub(v.at_ms) < sw::ADDR_CACHE_TTL_MS {
                    let addr = v.addr.clone();
                    if unroutable_reason(&addr).is_none() {
                        vec![addr]
                    } else {
                        Vec::new()
                    }
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            }
        };
        let cached_count = cached.len();
        let candidates: Vec<Multiaddr> = if !cached.is_empty() {
            cached
        } else {
            let rec = self
                .dir
                .resolve_device(peer_base58)
                .map_err(|e| format!("device {peer_base58} not found in directory: {e}"))?;
            if rec.endpoints.is_empty() {
                return Err(format!(
                    "device {peer_base58} is offline (no endpoints; no cached address either)"
                ));
            }
            let mut out = Vec::new();
            for endpoint in &rec.endpoints {
                let Ok(addr) = endpoint.parse::<Multiaddr>() else {
                    tracing::debug!("[dm] skip unparseable endpoint: {endpoint}");
                    continue;
                };
                if let Some(reason) = unroutable_reason(&addr) {
                    tracing::debug!("[dm] skip unroutable endpoint ({reason}): {addr}");
                    continue;
                }
                out.push(addr);
            }
            out
        };
        if candidates.is_empty() {
            return Err(
                "device {peer_base58} has no dialable endpoint (only loopback/tcp0 addrs are registered — restart the peer with a LAN-reachable address)"
                    .to_string(),
            );
        }

        // Round 1: fan out every candidate address in parallel (`Cmd::Dial` →
        // `swarm.add_peer_address` × N + one `swarm.dial(peer)`), wait up to
        // `dial_wait` for any one to come up, then issue a single
        // `Cmd::SendText` and wait once for the ack.
        if self
            .dial_and_wait(&peer, candidates.clone(), dial_wait)
            .await
        {
            match self
                .send_with_ack(&peer, &from, &e2e, text, client_id, send_timeout)
                .await
            {
                Ok(()) => {
                    tracing::info!(
                        n = candidates.len(),
                        cached = cached_count,
                        "[dm] send delivered (parallel fan-out)"
                    );
                    return Ok(());
                }
                Err(e) => {
                    last_err = e;
                }
            }
        } else {
            last_err = format!(
                "no candidate dial connected to {peer_base58} within {} s ({} candidates, {} cached)",
                dial_wait.as_secs(),
                candidates.len(),
                cached_count
            );
        }
        tracing::info!(last_err, "[dm] round 1 missed; trying wake+retry");
        // Round 2: hole-punch. Ask the directory to poke the peer, wait a
        // short window for it to be woken and dial us back, then re-resolve
        // the candidates and fan out again. Without this the message is lost
        // because libp2p request-response doesn't buffer in-flight messages.
        //
        // The wake/retry path must always re-resolve from the directory —
        // the cache holds a *pre-wake* view of the peer's endpoints, which
        // is exactly the stale state we are trying to escape.
        if self.wake_peer(peer_base58) {
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            if let Ok(rec2) = self.dir.resolve_device(peer_base58) {
                let mut fresh: Vec<Multiaddr> = Vec::new();
                for endpoint in &rec2.endpoints {
                    let Ok(addr) = endpoint.parse::<Multiaddr>() else {
                        continue;
                    };
                    if let Some(reason) = unroutable_reason(&addr) {
                        tracing::debug!("[dm] retry: skip unroutable ({reason}): {addr}");
                        continue;
                    }
                    if !fresh.iter().any(|a| a == &addr) {
                        fresh.push(addr);
                    }
                }
                if fresh.is_empty() {
                    last_err = format!("no dialable endpoints after wake for {peer_base58}");
                } else if self.dial_and_wait(&peer, fresh, dial_wait).await {
                    match self
                        .send_with_ack(&peer, &from, &e2e, text, client_id, send_timeout)
                        .await
                    {
                        Ok(()) => {
                            tracing::info!("[dm] retry delivered (post-wake fan-out)");
                            return Ok(());
                        }
                        Err(e) => {
                            last_err = e;
                        }
                    }
                } else {
                    last_err = format!(
                        "post-wake dial did not connect to {peer_base58} within {} s",
                        dial_wait.as_secs()
                    );
                }
            } else {
                last_err = format!("cannot re-resolve {peer_base58} after wake");
            }
        }
        Err(format!("failed to deliver to {peer_base58}: {last_err}"))
    }

    /// Issue a single `Cmd::SendText` on a (presumed) live connection to
    /// `peer` and await up to `timeout` for the receiver's ack. Returns
    /// `Ok(())` on peer ack.
    async fn send_with_ack(
        &self,
        peer: &PeerId,
        from: &str,
        e2e: &str,
        text: &str,
        client_id: u64,
        timeout: std::time::Duration,
    ) -> Result<(), String> {
        let (tx, rx) = oneshot::channel::<anyhow::Result<()>>();
        if let Err(e) = self.running.cmd_tx.send(Cmd::SendText {
            peer: *peer,
            from: from.to_string(),
            e2e: e2e.to_string(),
            text: text.to_string(),
            ack_tx: Some(tx),
            client_id: Some(client_id),
        }) {
            return Err(format!("cmd channel closed: {e}"));
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(e))) => Err(e.to_string()),
            Ok(Err(_)) => Err("peer connection dropped before ack".into()),
            Err(_) => Err(format!("no ack from peer within {}s", timeout.as_secs())),
        }
    }

    /// Passive voice delivery: send ONLY if `peer_base58` is already
    /// connected inbound; never resolves endpoints and never dials. Used by the
    /// background redelivery loop so a queued voice clip is flushed the moment
    /// the peer connects in, without the loop producing outbound dials (and the
    /// noisy dial-fail retries). Returns `Err` when not connected so the caller
    /// leaves the row queued.
    pub async fn send_voice_nodial(
        &self,
        peer_base58: &str,
        data: Vec<u8>,
        rate: u32,
        ch: u32,
        duration_ms: u64,
        client_id: Option<u64>,
    ) -> anyhow::Result<()> {
        if !self.peer_connected_str(peer_base58) {
            anyhow::bail!("voice nodial: peer {peer_base58} not connected");
        }
        let peer: PeerId = peer_base58.parse()?;
        let from = self.peer_base58();
        let e2e = self.e2e_public().to_string();
        let timeout = std::time::Duration::from_secs(8);
        let (tx, rx) = oneshot::channel::<anyhow::Result<()>>();
        self.running
            .cmd_tx
            .send(Cmd::SendVoice {
                peer,
                from,
                e2e,
                rate,
                ch,
                duration_ms,
                data,
                ack_tx: Some(tx),
                client_id,
            })
            .map_err(|e| anyhow::anyhow!("cmd channel closed: {e}"))?;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(e))) => Err(anyhow::anyhow!("send failed: {e}")),
            Ok(Err(_)) => anyhow::bail!("peer connection dropped before ack"),
            Err(_) => anyhow::bail!("no ack within {timeout:?}"),
        }
    }

    /// Passive image delivery: send ONLY if `peer_base58` is already connected
    /// inbound; never resolves endpoints and never dials. Returns `Err` when not
    /// connected so the caller leaves the row queued.
    pub async fn send_image_nodial(
        &self,
        peer_base58: &str,
        data: Vec<u8>,
        client_id: Option<u64>,
    ) -> anyhow::Result<()> {
        if !self.peer_connected_str(peer_base58) {
            anyhow::bail!("image nodial: peer {peer_base58} not connected");
        }
        let peer: PeerId = peer_base58.parse()?;
        let from = self.peer_base58();
        let timeout = std::time::Duration::from_secs(15);
        let (tx, rx) = oneshot::channel::<anyhow::Result<()>>();
        self.running
            .cmd_tx
            .send(Cmd::SendImage {
                peer,
                from,
                data,
                ack_tx: Some(tx),
                client_id,
            })
            .map_err(|e| anyhow::anyhow!("cmd channel closed: {e}"))?;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(e))) => Err(anyhow::anyhow!("send failed: {e}")),
            Ok(Err(_)) => anyhow::bail!("peer connection dropped before ack"),
            Err(_) => anyhow::bail!("no ack within {timeout:?}"),
        }
    }

    /// Passive file delivery: send ONLY if `peer_base58` is already connected
    /// inbound; never resolves endpoints and never dials. Returns `Err` when not
    /// connected so the caller leaves the row queued.
    pub async fn send_file_nodial(
        &self,
        peer_base58: &str,
        name: String,
        data: Vec<u8>,
        client_id: Option<u64>,
    ) -> anyhow::Result<()> {
        if !self.peer_connected_str(peer_base58) {
            anyhow::bail!("file nodial: peer {peer_base58} not connected");
        }
        let peer: PeerId = peer_base58.parse()?;
        let from = self.peer_base58();
        // Match the file channel's 120s rr timeout (`swarm.rs`); large files or
        // a relayed peer can exceed 15s.
        let timeout = std::time::Duration::from_secs(120);
        let (tx, rx) = oneshot::channel::<anyhow::Result<()>>();
        self.running
            .cmd_tx
            .send(Cmd::SendFile {
                peer,
                from,
                name,
                data,
                ack_tx: Some(tx),
                client_id,
            })
            .map_err(|e| anyhow::anyhow!("cmd channel closed: {e}"))?;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(e))) => Err(anyhow::anyhow!("send failed: {e}")),
            Ok(Err(_)) => anyhow::bail!("peer connection dropped before ack"),
            Err(_) => anyhow::bail!("no ack within {timeout:?}"),
        }
    }

    /// Enqueue an outbound media message (voice / image / file row created via
    /// the `persist_*` helpers) for passive redelivery to `peer_base58`, with a
    /// hard 3-day deadline. Text rows set their deadline at enqueue in
    /// `queue_dm_text_ex`; media rows use this helper. On deadline the
    /// background loop drops the queue row and flips the local `messages` row
    /// to `FAILED` so the app's queue/status-driven badge can render "failed".
    pub async fn enqueue_media_deadline(
        &self,
        msg_id: i64,
        peer_base58: &str,
        chat_id: &str,
    ) -> anyhow::Result<()> {
        let pool = self
            .store
            .pool()
            .ok_or_else(|| anyhow::anyhow!("no pool"))?;
        let deadline = sqlite::now_ms() + sqlite::queue::DM_DEADLINE_MS;
        sqlite::queue::enqueue(&pool, msg_id, peer_base58, chat_id, Some(deadline)).await
    }

    /// Ack a live-delivered media pair. Drops the queue row for
    /// `(msg_id, peer_base58)` and, if no other device for this message is
    /// still pending, flips the local `messages` row to `SENT` (which is what
    /// the app's badge reads as "sent"). Safe to call multiple times.
    pub async fn media_delivered(&self, msg_id: i64, peer_base58: &str) -> anyhow::Result<()> {
        let Some(pool) = self.store.pool() else {
            return Ok(());
        };
        let _ = sqlite::queue::give_up_pair(&pool, msg_id, peer_base58).await;
        let remaining = sqlite::queue::pending_peers_for_msg(&pool, msg_id)
            .await
            .unwrap_or_default();
        if remaining.is_empty() {
            let _ = self.store.set_status(msg_id, sqlite::STATUS_SENT).await;
        }
        Ok(())
    }

    /// Send a voice message to `peer_base58` over the DM channel and wait for
    /// the peer's ack. The clip itself is NOT persisted by core — the caller
    /// is expected to have already written the s16le bytes to a local path and
    /// to record the row OPTIMISTICALLY via [`Self::persist_voice`] BEFORE the
    /// wire send (mirroring the image path's `persist_image`), so the bubble
    /// appears immediately with a send badge.
    pub async fn send_voice_cmd(
        &self,
        peer_base58: &str,
        data: Vec<u8>,
        rate: u32,
        ch: u32,
        duration_ms: u64,
        client_id: Option<u64>,
    ) -> anyhow::Result<()> {
        tracing::debug!(
            "[voice] send_voice peer={peer_base58} bytes={} rate={rate} ch={ch} dur={duration_ms}ms",
            data.len()
        );
        let peer: PeerId = peer_base58
            .parse()
            .map_err(|e| anyhow::anyhow!("bad peer: {e}"))?;
        // Cache-first: prefer the locally-known multiaddr (populated by a
        // prior `ConnectionEstablished` / `NewExternalAddrOfPeer`) so a warm
        // connection sends with zero directory HTTP. Only on a miss (or TTL
        // expiry) do we fall back to `resolve_device`, matching the text path.
        let endpoints: Vec<String> = {
            let m = self.running.known_addrs.lock().unwrap();
            let now = crate::message::now_ms();
            if let Some(v) = m.get(&peer) {
                if now.saturating_sub(v.at_ms) < sw::ADDR_CACHE_TTL_MS {
                    if unroutable_reason(&v.addr).is_none() {
                        vec![v.addr.to_string()]
                    } else {
                        Vec::new()
                    }
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            }
        };
        let rec_owned;
        let endpoints = if endpoints.is_empty() {
            rec_owned = self
                .dir
                .resolve_device(peer_base58)
                .map_err(|e| anyhow::anyhow!("device {peer_base58} not found: {e}"))?;
            rec_owned.endpoints.clone()
        } else {
            endpoints
        };
        if endpoints.is_empty() {
            anyhow::bail!("device {peer_base58} is offline (no endpoints)");
        }
        let from = self.peer_base58();
        let e2e = self.e2e_public().to_string();
        let timeout = std::time::Duration::from_secs(8);
        let candidates: Vec<Multiaddr> = endpoints
            .iter()
            .filter_map(|s| s.parse::<Multiaddr>().ok())
            .filter(|a| unroutable_reason(a).is_none())
            .collect();
        if candidates.is_empty() {
            anyhow::bail!("device {peer_base58} has no dialable endpoint (all unroutable)");
        }
        // `dial_and_wait` already short-circuits when the peer is connected
        // (`peer_connected && addrs empty → true`), so a warm link sends with
        // no extra dial. On a miss it fans out all candidates in parallel
        // (one `Cmd::Dial`), waits up to `DIAL_BACKOFF_DUR`, then we issue
        // the payload once. Same shape as text's `try_send_dm_once`.
        if !self
            .dial_and_wait(&peer, candidates.clone(), sw::DIAL_BACKOFF_DUR)
            .await
        {
            anyhow::bail!(
                "failed to deliver to {peer_base58} (no candidate dial connected within {} s, {} candidates)",
                sw::DIAL_BACKOFF_DUR.as_secs(),
                candidates.len()
            );
        }
        let (tx, rx) = oneshot::channel::<anyhow::Result<()>>();
        self.running
            .cmd_tx
            .send(Cmd::SendVoice {
                peer: peer.clone(),
                from: from.clone(),
                e2e: e2e.clone(),
                rate,
                ch,
                duration_ms,
                data: data.clone(),
                ack_tx: Some(tx),
                client_id,
            })
            .map_err(|e| anyhow::anyhow!("cmd channel closed: {e}"))?;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(()))) => {
                tracing::info!("[voice] delivered");
                Ok(())
            }
            Ok(Ok(Err(e))) => Err(anyhow::anyhow!("send to {peer_base58} failed: {e}")),
            Ok(Err(_)) => Err(anyhow::anyhow!("peer connection dropped before ack")),
            Err(_) => Err(anyhow::anyhow!(
                "no ack from {peer_base58} within {timeout:?}"
            )),
        }
    }

    /// Record a voice message in the chat store (after the clip is on disk).
    /// Returns the row's timestamp id so the caller can tag an optimistic
    /// send badge (mirrors `persist_image`).
    pub async fn persist_voice(
        &self,
        chat_id: &str,
        sender: &str,
        local_path: &str,
        duration_ms: u64,
    ) -> i64 {
        self.store
            .push(
                chat_id,
                sender,
                "",
                false,
                store::Kind::Voice {
                    path: local_path.to_string(),
                    duration_ms,
                },
            )
            .await
    }

    /// Record a photo in the chat store (after the image is on disk). Returns
    /// the row's timestamp id so the caller can tag an optimistic send badge.
    pub async fn persist_image(&self, chat_id: &str, sender: &str, local_path: &str) -> i64 {
        self.store
            .push(
                chat_id,
                sender,
                "",
                false,
                store::Kind::Image {
                    path: local_path.to_string(),
                },
            )
            .await
    }

    /// Record a file message in the chat store (after the file is on disk).
    /// Returns the row's timestamp id so the caller can tag an optimistic
    /// send badge (mirrors `persist_image`).
    pub async fn persist_file(
        &self,
        chat_id: &str,
        sender: &str,
        name: &str,
        local_path: &str,
    ) -> i64 {
        self.store
            .push(
                chat_id,
                sender,
                "",
                false,
                store::Kind::File {
                    path: local_path.to_string(),
                    name: name.to_string(),
                },
            )
            .await
    }

    pub async fn send_image_cmd(
        &self,
        peer_base58: &str,
        data: Vec<u8>,
        client_id: Option<u64>,
    ) -> anyhow::Result<()> {
        tracing::debug!("[image] send_image peer={peer_base58} bytes={}", data.len());
        let peer: PeerId = peer_base58
            .parse()
            .map_err(|e| anyhow::anyhow!("bad peer: {e}"))?;
        let endpoints: Vec<String> = {
            let m = self.running.known_addrs.lock().unwrap();
            let now = crate::message::now_ms();
            if let Some(v) = m.get(&peer) {
                if now.saturating_sub(v.at_ms) < sw::ADDR_CACHE_TTL_MS {
                    if unroutable_reason(&v.addr).is_none() {
                        vec![v.addr.to_string()]
                    } else {
                        Vec::new()
                    }
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            }
        };
        let rec_owned;
        let endpoints = if endpoints.is_empty() {
            rec_owned = self
                .dir
                .resolve_device(peer_base58)
                .map_err(|e| anyhow::anyhow!("device {peer_base58} not found: {e}"))?;
            rec_owned.endpoints.clone()
        } else {
            endpoints
        };
        if endpoints.is_empty() {
            anyhow::bail!("device {peer_base58} is offline (no endpoints)");
        }
        let from = self.peer_base58();
        let timeout = std::time::Duration::from_secs(15);
        let candidates: Vec<Multiaddr> = endpoints
            .iter()
            .filter_map(|s| s.parse::<Multiaddr>().ok())
            .filter(|a| unroutable_reason(a).is_none())
            .collect();
        if candidates.is_empty() {
            anyhow::bail!("device {peer_base58} has no dialable endpoint (all unroutable)");
        }
        // `dial_and_wait` short-circuits when already connected; otherwise it
        // fans out all candidates in parallel then a single payload send
        // follows. Same shape as text's `try_send_dm_once`.
        if !self
            .dial_and_wait(&peer, candidates.clone(), sw::DIAL_BACKOFF_DUR)
            .await
        {
            anyhow::bail!(
                "failed to deliver to {peer_base58} (no candidate dial connected within {} s, {} candidates)",
                sw::DIAL_BACKOFF_DUR.as_secs(),
                candidates.len()
            );
        }
        let (tx, rx) = oneshot::channel::<anyhow::Result<()>>();
        self.running
            .cmd_tx
            .send(Cmd::SendImage {
                peer,
                from,
                data,
                ack_tx: Some(tx),
                client_id,
            })
            .map_err(|e| anyhow::anyhow!("cmd channel closed: {e}"))?;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(()))) => {
                tracing::info!("[image] delivered");
                Ok(())
            }
            Ok(Ok(Err(e))) => Err(anyhow::anyhow!("send to {peer_base58} failed: {e}")),
            Ok(Err(_)) => Err(anyhow::anyhow!("peer connection dropped before ack")),
            Err(_) => Err(anyhow::anyhow!(
                "no ack from {peer_base58} within {timeout:?}"
            )),
        }
    }

    /// Acknowledge an inbound photo to `peer_base58` **after** the app has
    /// durably written the image file and persisted its row. Unblocks the
    /// sender's `send_image_cmd` waiter (flipping its badge to "sent"). A no-op
    /// if the inbound channel has already been acked or expired.
    pub async fn ack_image(&self, peer_base58: &str, id: u64) -> anyhow::Result<()> {
        let peer: PeerId = peer_base58
            .parse()
            .map_err(|e| anyhow::anyhow!("bad peer: {e}"))?;
        self.running
            .cmd_tx
            .send(Cmd::AckImage { peer, id })
            .map_err(|e| anyhow::anyhow!("swarm command sender closed: {e}"))?;
        tracing::debug!("[image] ack_image to={peer_base58} id={id}");
        Ok(())
    }

    /// Send a document file (pdf/docx/xlsx/pptx) to `peer_base58` over the DM channel and wait for the peer's ack; the caller writes `data` locally first and records the row OPTIMISTICALLY via [`Self::persist_file`] BEFORE the wire send (mirrors `persist_image`), so the bubble appears immediately with a send badge.
    pub async fn send_file_cmd(
        &self,
        peer_base58: &str,
        name: String,
        data: Vec<u8>,
        client_id: Option<u64>,
    ) -> anyhow::Result<()> {
        tracing::debug!("[file] send_file peer={peer_base58} bytes={}", data.len());
        let peer: PeerId = peer_base58
            .parse()
            .map_err(|e| anyhow::anyhow!("bad peer: {e}"))?;
        let endpoints: Vec<String> = {
            let m = self.running.known_addrs.lock().unwrap();
            let now = crate::message::now_ms();
            if let Some(v) = m.get(&peer) {
                if now.saturating_sub(v.at_ms) < sw::ADDR_CACHE_TTL_MS {
                    if unroutable_reason(&v.addr).is_none() {
                        vec![v.addr.to_string()]
                    } else {
                        Vec::new()
                    }
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            }
        };
        let rec_owned;
        let endpoints = if endpoints.is_empty() {
            rec_owned = self
                .dir
                .resolve_device(peer_base58)
                .map_err(|e| anyhow::anyhow!("device {peer_base58} not found: {e}"))?;
            rec_owned.endpoints.clone()
        } else {
            endpoints
        };
        if endpoints.is_empty() {
            anyhow::bail!("device {peer_base58} is offline (no endpoints)");
        }
        let from = self.peer_base58();
        // Match the file channel's 120s rr timeout (`swarm.rs`); large files or a
        // relayed peer can exceed 15s.
        let timeout = std::time::Duration::from_secs(120);
        let candidates: Vec<Multiaddr> = endpoints
            .iter()
            .filter_map(|s| s.parse::<Multiaddr>().ok())
            .filter(|a| unroutable_reason(a).is_none())
            .collect();
        if candidates.is_empty() {
            anyhow::bail!("device {peer_base58} has no dialable endpoint (all unroutable)");
        }
        // `dial_and_wait` short-circuits when already connected; otherwise it
        // fans out all candidates in parallel then a single payload send
        // follows. Same shape as text's `try_send_dm_once`.
        if !self
            .dial_and_wait(&peer, candidates.clone(), sw::DIAL_BACKOFF_DUR)
            .await
        {
            anyhow::bail!(
                "failed to deliver to {peer_base58} (no candidate dial connected within {} s, {} candidates)",
                sw::DIAL_BACKOFF_DUR.as_secs(),
                candidates.len()
            );
        }
        let (tx, rx) = oneshot::channel::<anyhow::Result<()>>();
        self.running
            .cmd_tx
            .send(Cmd::SendFile {
                peer,
                from,
                name,
                data,
                ack_tx: Some(tx),
                client_id,
            })
            .map_err(|e| anyhow::anyhow!("cmd channel closed: {e}"))?;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(()))) => {
                tracing::info!("[file] delivered");
                Ok(())
            }
            Ok(Ok(Err(e))) => Err(anyhow::anyhow!("send to {peer_base58} failed: {e}")),
            Ok(Err(_)) => Err(anyhow::anyhow!("peer connection dropped before ack")),
            Err(_) => Err(anyhow::anyhow!(
                "no ack from {peer_base58} within {timeout:?}"
            )),
        }
    }

    /// Send a friend-related operation (Inquire / Accept / Reject) to the
    /// signaling server, which fans the resulting `Notice` (kind
    /// `fr_inquire`) to the counter-party's online devices. The peer does NOT
    /// call this directly — they receive the change as a
    /// [`ChatEvent::FriendAction`] on their next long-poll round
    /// (`start_notify_pump`).
    ///
    /// Returns `Ok(())` on acceptance (HTTP 2xx) and `Err(anyhow)` on any
    /// other failure (server unreachable, HTTP 4xx/5xx, malformed body). The
    /// UI surfaces the error to the user.
    pub fn send_friend_request(&self, recipient_username: &str) -> anyhow::Result<()> {
        let me_user = self.current_username();
        let me_peer = self.peer_base58();
        if me_user.is_empty() {
            anyhow::bail!("not logged in");
        }
        self.dir
            .fr_send(&me_user, recipient_username, &me_peer, &me_user)
    }

    /// Confirm (accept) or decline (reject) a pending friend request with the
    /// signaling server. The counter-party receives the decision as a
    /// [`ChatEvent::FriendAction`] on their next long-poll tick; the fan-out
    /// payload carries `actor_peer` (this device's base58 peer id) so the
    /// counter-party can bind `devices.peer_id` directly.
    pub fn decide_friend_request(&self, other_username: &str, accept: bool) -> anyhow::Result<()> {
        let me_user = self.current_username();
        if me_user.is_empty() {
            anyhow::bail!("not logged in");
        }
        let me_peer = self.peer_base58();
        self.dir
            .fr_decide(&me_user, &me_peer, other_username, accept)
    }

    pub fn all_messages(&self) -> Vec<store::StoredMsg> {
        self.store.all()
    }

    pub async fn history(
        &self,
        chat_id: &str,
        limit: usize,
        offset: usize,
    ) -> anyhow::Result<Vec<store::StoredMsg>> {
        self.store.load(chat_id, limit, offset).await
    }

    pub fn shared_key(&self, their_e2e_public: &str) -> anyhow::Result<[u8; 32]> {
        let k = self
            .account
            .derive_session_key(their_e2e_public)
            .map_err(|e| anyhow::anyhow!("derive: {e}"))?;
        Ok(k)
    }

    pub async fn next_event(&self) -> Option<sw::ChatEvent> {
        self.events.lock().await.recv().await
    }

    pub async fn try_next_event(&self) -> Option<sw::ChatEvent> {
        self.events.lock().await.try_recv().ok()
    }

    pub async fn process_inbound(
        &self,
        evt: &sw::ChatEvent,
    ) -> anyhow::Result<Option<InboundGroup>> {
        match evt {
            sw::ChatEvent::Text { req, .. } => self.apply_inbound(req).await,
            _ => Ok(None),
        }
    }

    pub async fn apply_inbound(
        &self,
        req: &message::ChatRequest,
    ) -> anyhow::Result<Option<InboundGroup>> {
        match req.kind {
            message::MsgKind::Dm => Ok(None),
            message::MsgKind::Audio => Ok(None),
            message::MsgKind::Webrtc => Ok(None),
            // Voice messages are persisted by the application layer
            // once it has written the clip to disk, so core does
            // nothing here.
            message::MsgKind::Voice => Ok(None),
            message::MsgKind::GroupKey => {
                let group_id = req
                    .group_id
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("GroupKey missing group_id"))?;
                let bundle = req
                    .sealed
                    .as_deref()
                    .and_then(crate::account::from_b64)
                    .ok_or_else(|| anyhow::anyhow!("bad group key bundle"))?;
                let secret = group::open_secret(self.account(), &req.e2e, &bundle)
                    .map_err(|e| anyhow::anyhow!("open group key: {e}"))?;
                let pubinfo = self
                    .dir
                    .resolve_group(&group_id)
                    .map_err(|e| anyhow::anyhow!("resolve group dir: {e}"))?;
                let mut g = group::Group::with_secret(pubinfo.group_id, pubinfo.owner, secret);
                // Carry the directory's mode over. Crucial: every group is now
                // delivered dual-path (live + server inbox), so the member MUST
                // be marked `Server` or `poll_group_server_inbox` (which filters
                // on `mode == Server`) will skip this group and the offline
                // catch-up messages will never be pulled.
                g.set_mode(pubinfo.mode);
                for (pid, mi) in pubinfo.members {
                    g.set_member(mi);
                    let _ = pid;
                }
                let me = self.peer_base58();
                if !g.has(&me) {
                    g.set_member(group::MemberInfo {
                        peer_id: me.clone(),
                        sign_pk: self.account.sign_pk().to_string(),
                        e2e_public: self.account.e2e_public().to_string(),
                    });
                }
                self.save_group(&g)?;
                let _ = self.running.cmd_tx.send(Cmd::GroupSubscribe {
                    group_id: group_id.clone(),
                });
                Ok(Some(InboundGroup::Key { group_id }))
            }
            message::MsgKind::GroupMsg => {
                let group_id = req
                    .group_id
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("GroupMsg missing group_id"))?;
                let wire = req
                    .sealed
                    .as_deref()
                    .and_then(crate::account::from_b64)
                    .ok_or_else(|| anyhow::anyhow!("bad group msg blob"))?;
                let env: group::SealedGroupMsg =
                    serde_json::from_slice(&wire).map_err(|e| anyhow::anyhow!("group msg: {e}"))?;
                let from = env.from.clone();
                let plain = self.open_group_message(&group_id, &env)?;
                self.store_group_inbound(&env).await?;
                Ok(Some(InboundGroup::Message {
                    group_id,
                    from,
                    text: plain.text,
                }))
            }
        }
    }

    pub fn create_group(
        &self,
        group_id: impl Into<String>,
        members: Vec<MemberInfo>,
    ) -> anyhow::Result<group::Group> {
        let group_id = group_id.into();
        let me_peer = self.peer_base58();
        let mut g = group::Group::create(&group_id, me_peer.clone());
        g.set_mode(group::GroupMode::Server);
        g.set_member(MemberInfo {
            peer_id: me_peer.clone(),
            sign_pk: self.account.sign_pk().to_string(),
            e2e_public: self.account.e2e_public().to_string(),
        });
        let secret = g.secret();
        let my_e2e = self.account.e2e_public().to_string();
        let mut last_err: Option<String> = None;
        for m in members {
            if m.peer_id == me_peer {
                continue;
            }
            match group::seal_secret(&self.account, &m.e2e_public, &secret) {
                Ok(bundle) => {
                    let sealed = crate::account::b64(&bundle);
                    if let Err(e) = self
                        .dir
                        .put_group_key_slot(&group_id, &m.peer_id, &my_e2e, &sealed)
                    {
                        tracing::warn!(
                            peer = %m.peer_id,
                            group = %group_id,
                            err = %e,
                            "create_group: key slot write failed for one member; continuing"
                        );
                        last_err = Some(format!("member {}: {e}", m.peer_id));
                    }
                    g.set_member(m);
                }
                Err(e) => {
                    tracing::warn!(
                        peer = %m.peer_id,
                        group = %group_id,
                        err = %e,
                        "create_group: seal failed for one member; continuing"
                    );
                    last_err = Some(format!("member {}: seal — {e}", m.peer_id));
                    g.set_member(m);
                }
            }
        }
        self.save_group(&g)?;
        if let Err(e) = self.running.cmd_tx.send(Cmd::GroupSubscribe {
            group_id: group_id.clone(),
        }) {
            tracing::warn!("GroupSubscribe cmd failed: {e}");
        }
        self.announce_group(&group_id)?;
        if let Some(err) = last_err {
            tracing::warn!(group = %group_id, "create_group completed with per-member errors: {err}");
        }
        Ok(g)
    }

    /// Distribute the current group secret to each member via the server's
    /// per-member key slots (E2E-sealed to the member's e2e public key).
    /// Per-member isolation: one bad member must not abort the rest.
    fn distribute_group_key_slots(&self, group_id: &str, members: &[(String, MemberInfo)]) {
        let secret = match self.get_group(group_id) {
            Some(g) => g.secret(),
            None => return,
        };
        let me = self.peer_base58();
        let my_e2e = self.e2e_public().to_string();
        let mut any_err = String::new();
        for (peer, mi) in members {
            if peer.is_empty() || *peer == me {
                continue;
            }
            let bundle = match group::seal_secret(&self.account, &mi.e2e_public, &secret) {
                Ok(b) => b,
                Err(e) => {
                    tracing::warn!(
                        peer = %peer,
                        group = %group_id,
                        err = %e,
                        "group key distribution: seal failed for one member; continuing"
                    );
                    if any_err.is_empty() {
                        any_err = format!("member {}: seal — {e}", peer);
                    }
                    continue;
                }
            };
            let sealed = crate::account::b64(&bundle);
            if let Err(e) = self
                .dir
                .put_group_key_slot(group_id, peer, &my_e2e, &sealed)
            {
                tracing::warn!(
                    peer = %peer,
                    group = %group_id,
                    err = %e,
                    "group key distribution: slot write failed for one member; continuing"
                );
                if any_err.is_empty() {
                    any_err = format!("member {}: slot — {e}", peer);
                }
            }
        }
        if !any_err.is_empty() {
            tracing::warn!(group = %group_id, "group key distribution completed with per-member errors: {any_err}");
        }
    }

    pub fn add_member(self: &Arc<Self>, group_id: &str, info: MemberInfo) -> anyhow::Result<()> {
        self.add_members(group_id, vec![info])
    }

    /// Add one or several members at once and publish/announce the group key
    /// **once** (not once per member). Multi-device users arrive here as one
    /// call with several `MemberInfo`s sharing the same account keys; this
    /// avoids N broadcast rounds of `publish_group_key` plus N redundant
    /// `Dial` attempts on the swarm loop when the app fans out a contact's
    /// approved devices.
    pub fn add_members(
        self: &Arc<Self>,
        group_id: &str,
        infos: Vec<MemberInfo>,
    ) -> anyhow::Result<()> {
        if infos.is_empty() {
            return Ok(());
        }
        let mut g = self
            .groups
            .write()
            .get_mut(group_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown group {group_id}"))?;
        for m in &infos {
            g.set_member(m.clone());
        }
        self.save_group(&g)?;
        // Two independent key-distribution channels:
        //  1. `publish_group_key` — pushes the secret to members who are
        //     ONLINE NOW (and gives a passive invitee a reason to come online).
        //  2. `distribute_group_key_slots` — writes an E2E-sealed copy to the
        //     server for every member, so an OFFLINE member can `join_server_group`
        //     (claim its slot) the next time it's around.
        let slots: Vec<(String, MemberInfo)> = infos
            .iter()
            .map(|m| (m.peer_id.clone(), m.clone()))
            .collect();
        self.distribute_group_key_slots(group_id, &slots);
        if infos
            .iter()
            .any(|i| !i.peer_id.is_empty() && i.peer_id != self.peer_base58())
        {
            self.publish_group_key(group_id)?;
        }
        self.announce_group(group_id)?;
        Ok(())
    }

    pub fn rotate_group(self: &Arc<Self>, group_id: &str) -> anyhow::Result<group::Group> {
        let mut g = self
            .groups
            .read()
            .get(group_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown group {group_id}"))?;
        let members = g.members.clone();
        g.rotate();
        self.save_group(&g)?;
        let slots: Vec<(String, MemberInfo)> = members
            .iter()
            .map(|(p, m)| (p.clone(), m.clone()))
            .collect();
        self.distribute_group_key_slots(group_id, &slots);
        if slots
            .iter()
            .any(|(p, _)| !p.is_empty() && *p != self.peer_base58())
        {
            self.publish_group_key(group_id)?;
        }
        self.announce_group(group_id)?;
        Ok(g)
    }

    pub fn kick_member(&self, group_id: &str, peer_id: &str) -> anyhow::Result<bool> {
        let mut g = self
            .groups
            .read()
            .get(group_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown group {group_id}"))?;
        let existed = g.remove_member(peer_id);
        if !existed {
            return Ok(false);
        }
        self.save_group(&g)?;
        // The kicked member can never re-join in P2P mode — stop the pending
        // key redelivery for this pair (otherwise the loop keeps retrying a
        // peer that is no longer a member). This caller is sync and may run
        // where no tokio runtime exists (Slint thread), so spawn a worker
        // thread with its own runtime — same pattern as `publish_group_key`.
        if let Some(pool) = self.store.pool() {
            let gid = group_id.to_string();
            let pid = peer_id.to_string();
            let _ = std::thread::Builder::new()
                .name(format!("chatx-gkeyq-clean-{gid}"))
                .spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("build gkeyq-clean runtime");
                    if let Err(e) = rt.block_on(sqlite::gkeyq::remove(&pool, &gid, &pid)) {
                        tracing::warn!(group = %gid, peer = %pid, "kick_member: gkeyq remove failed: {e}");
                    }
                });
        }
        let _ = self.dir.delete_group_key_slot(group_id, peer_id);
        self.announce_group(group_id)?;
        Ok(true)
    }

    pub fn leave_group(&self, group_id: &str) -> anyhow::Result<()> {
        if !self.groups.read().contains_key(group_id) {
            anyhow::bail!("unknown group {group_id}");
        }
        let _ = self.running.cmd_tx.send(Cmd::GroupUnsubscribe {
            group_id: group_id.into(),
        });
        self.groups.write().remove(group_id);
        let _ = std::fs::remove_file(self.groups_dir.join(format!("{group_id}.json")));
        Ok(())
    }

    pub fn join_group(&self, group_id: &str) -> anyhow::Result<()> {
        let _ = self.running.cmd_tx.send(Cmd::GroupSubscribe {
            group_id: group_id.into(),
        });
        Ok(())
    }

    pub fn get_group(&self, group_id: &str) -> Option<group::Group> {
        self.groups.read().get(group_id).cloned()
    }

    pub fn list_groups(&self) -> Vec<group::Group> {
        self.groups.read().values().cloned().collect()
    }

    pub fn other_peer_of(&self, chat_id: &str) -> Option<String> {
        chat_id
            .split('|')
            .filter(|p| !p.is_empty())
            .find(|p| *p != self.peer_base58())
            .map(|s| s.to_string())
    }

    pub fn seal_group_message(
        &self,
        group_id: &str,
        text: &str,
    ) -> anyhow::Result<group::SealedGroupMsg> {
        let g = self
            .get_group(group_id)
            .ok_or_else(|| anyhow::anyhow!("unknown group {group_id}"))?;
        let me = self.peer_base58();
        group::seal_message(&g, &self.account, &me, text)
            .map_err(|e| anyhow::anyhow!("seal group msg: {e}"))
    }

    pub fn open_group_message(
        &self,
        group_id: &str,
        env: &group::SealedGroupMsg,
    ) -> anyhow::Result<group::GroupPlain> {
        if env.group_id != group_id {
            anyhow::bail!("group id mismatch");
        }
        let g = self
            .get_group(group_id)
            .ok_or_else(|| anyhow::anyhow!("unknown group {group_id}"))?;
        group::open_message(&g.secret(), env).map_err(|e| anyhow::anyhow!("open group msg: {e}"))
    }

    pub fn open_stored_group_message(
        &self,
        group_id: &str,
        stored_b64: &str,
    ) -> anyhow::Result<group::GroupPlain> {
        let bytes = crate::account::from_b64(stored_b64)
            .ok_or_else(|| anyhow::anyhow!("stored group msg is not base64"))?;
        let env: group::SealedGroupMsg =
            serde_json::from_slice(&bytes).map_err(|e| anyhow::anyhow!("stored group msg: {e}"))?;
        self.open_group_message(group_id, &env)
    }

    fn seal_group_message_typed(
        &self,
        group_id: &str,
        kind: &group::GroupMsgKind,
        text: &str,
        data: Option<&[u8]>,
    ) -> anyhow::Result<group::SealedGroupMsg> {
        let g = self
            .get_group(group_id)
            .ok_or_else(|| anyhow::anyhow!("unknown group {group_id}"))?;
        let me = self.peer_base58();
        group::seal_message_typed(&g, &self.account, &me, kind, text, data)
            .map_err(|e| anyhow::anyhow!("seal group msg: {e}"))
    }

    /// Write a group media body to the app's local media dir and return its
    /// on-disk path. Mirrors the DM voice/image layout (`CHAV`+rate/ch PCM,
    /// `img-{ts}.<ext>` photo) so the chat renderer + viewer handle both
    /// identically regardless of whether it arrived by DM or group.
    fn write_group_media(
        &self,
        kind: &group::GroupMsgKind,
        data: &[u8],
    ) -> anyhow::Result<std::path::PathBuf> {
        use std::time::{SystemTime, UNIX_EPOCH};
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let home = DeviceIdentity::home_dir();
        match kind {
            group::GroupMsgKind::Voice { rate, ch, .. } => {
                let ch = u32::max(*ch, 1);
                let dir = home.join("voice");
                std::fs::create_dir_all(&dir)?;
                let path = dir.join(format!("v-{ts}.pcm"));
                let mut out = Vec::with_capacity(12 + data.len());
                out.extend_from_slice(b"CHAV");
                out.extend_from_slice(&rate.to_le_bytes());
                out.extend_from_slice(&ch.to_le_bytes());
                out.extend_from_slice(data);
                std::fs::write(&path, out)?;
                Ok(path)
            }
            group::GroupMsgKind::Image => {
                let dir = home.join("images");
                std::fs::create_dir_all(&dir)?;
                // Slint decodes by extension, so sniff the real format from
                // the magic bytes (PNG/JPEG/WebP) instead of blindly .jpg.
                let ext = if data.starts_with(&[0x89, 0x50, 0x4E, 0x47]) {
                    "png"
                } else if data.len() >= 2 && data[0] == 0xFF && data[1] == 0xD8 {
                    "jpg"
                } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
                    "webp"
                } else {
                    "jpg"
                };
                let path = dir.join(format!("img-{ts}.{ext}"));
                std::fs::write(&path, data)?;
                Ok(path)
            }
            group::GroupMsgKind::File { name } => {
                let dir = home.join("files");
                std::fs::create_dir_all(&dir)?;
                // Sanitize the sender's basename (path separators / control / Windows-invalid chars) but keep the extension — viewers detect the format by suffix.
                let base = name.rsplit(['/', '\\', '\0']).next().unwrap_or(name).trim();
                let (stem_raw, ext) = match base.rfind('.') {
                    Some(i) if i > 0 => (&base[..i], base[i..].to_string()),
                    _ => (base, String::new()),
                };
                let stem: String = stem_raw
                    .chars()
                    .filter(|c| {
                        !c.is_control() && !matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|')
                    })
                    .collect();
                let stem = if stem.trim().is_empty() {
                    "file".to_string()
                } else {
                    stem
                };
                let path = dir.join(format!("f-{ts}__{stem}{ext}"));
                std::fs::write(&path, data)?;
                Ok(path)
            }
            group::GroupMsgKind::Text => anyhow::bail!("text has no media body"),
        }
    }

    /// Derive a `store::Kind` + local path for a group media body (or `None`
    /// for text). Writes the media file to disk and returns the Kind so the
    /// chat row renders a voice/image bubble instead of text.
    fn group_media_storage(
        &self,
        plain: &group::GroupPlain,
    ) -> anyhow::Result<Option<store::Kind>> {
        let Some(data) = &plain.data else {
            return Ok(None);
        };
        match &plain.kind {
            group::GroupMsgKind::Voice { duration_ms, .. } => {
                let path = self.write_group_media(&plain.kind, data)?;
                Ok(Some(store::Kind::Voice {
                    path: path.to_string_lossy().into_owned(),
                    duration_ms: *duration_ms,
                }))
            }
            group::GroupMsgKind::Image => {
                let path = self.write_group_media(&plain.kind, data)?;
                Ok(Some(store::Kind::Image {
                    path: path.to_string_lossy().into_owned(),
                }))
            }
            group::GroupMsgKind::File { name } => {
                let path = self.write_group_media(&plain.kind, data)?;
                Ok(Some(store::Kind::File {
                    path: path.to_string_lossy().into_owned(),
                    name: name.clone(),
                }))
            }
            group::GroupMsgKind::Text => Ok(None),
        }
    }

    /// Persist one group message row. Best-effort: if we can't open the
    /// envelope (e.g. group key not known yet), we still store it as an opaque
    /// Text envelope so the message is not lost and can be decrypted later
    /// once we hold the group.
    async fn store_group_row(
        &self,
        env: &group::SealedGroupMsg,
        plain: Option<&group::GroupPlain>,
    ) -> anyhow::Result<()> {
        let kind = match plain {
            Some(p) => self.group_media_storage(p)?.unwrap_or(store::Kind::Text),
            None => store::Kind::Text,
        };
        // Media rows (voice/image) keep their body in `media_path` (the on-disk
        // file) — exactly like DMs, whose media rows store an empty `text`.
        // We must NOT put the sealed envelope in `text` for media rows: it
        // embeds the WHOLE original as base64, so a single `store.load(chat)`
        // would pull tens/hundreds of MB of it into memory while the bubble
        // renders from the tiny preview on disk and never reads this column.
        // Text rows keep the sealed envelope in `text` so the chat window can
        // decrypt a plaintext preview.
        let (text_field, sealed) = match &kind {
            store::Kind::Voice { .. } | store::Kind::Image { .. } | store::Kind::File { .. } => {
                (String::new(), false)
            }
            store::Kind::Text => {
                let wire = serde_json::to_string(env)?;
                (crate::account::b64(wire.as_bytes()), true)
            }
        };
        let _ = self
            .store
            .push(&env.group_id, &env.from, &text_field, sealed, kind)
            .await;
        Ok(())
    }

    pub async fn store_group_outbound(&self, env: &group::SealedGroupMsg) -> anyhow::Result<()> {
        let plain = self.open_group_message(&env.group_id, env).ok();
        self.store_group_row(env, plain.as_ref()).await
    }

    pub async fn store_group_inbound(&self, env: &group::SealedGroupMsg) -> anyhow::Result<()> {
        let plain = self.open_group_message(&env.group_id, env).ok();
        self.store_group_row(env, plain.as_ref()).await
    }

    pub fn announce_group(&self, group_id: &str) -> anyhow::Result<group::GroupPublic> {
        let g = self
            .get_group(group_id)
            .ok_or_else(|| anyhow::anyhow!("unknown group {group_id}"))?;
        let pubinfo = g.to_public();
        self.dir.upsert_group(&pubinfo);
        Ok(pubinfo)
    }

    /// Rename the group's display name. Updates the local `Group`, persists it,
    /// and announces to the server (which fans out a `group_meta` notice to the
    /// member's other devices + other online members). Any member may rename —
    /// no owner check. The receiver side (see `handle_group_meta`) re-pulls the
    /// name via `resolve_group` and refreshes its own views.
    pub fn rename_group(&self, group_id: &str, name: &str) -> anyhow::Result<()> {
        if name.trim().is_empty() {
            anyhow::bail!("rename_group: empty name");
        }
        let mut g = self
            .get_group(group_id)
            .ok_or_else(|| anyhow::anyhow!("unknown group {group_id}"))?;
        g.set_name(name);
        self.save_group(&g)?;
        self.announce_group(group_id)?;
        Ok(())
    }

    /// Set a member's in-group display nickname (empty value clears it).
    /// Same sync path as [`Self::rename_group`]. The change is local to this
    /// group's `Group.nicknames` map, so it only affects how `peer_id` is shown
    /// *inside* this group — other groups and the member's global profile are
    /// untouched.
    pub fn set_group_member_nickname(
        &self,
        group_id: &str,
        peer_id: &str,
        nickname: &str,
    ) -> anyhow::Result<()> {
        let mut g = self
            .get_group(group_id)
            .ok_or_else(|| anyhow::anyhow!("unknown group {group_id}"))?;
        g.set_member_nickname(peer_id, nickname);
        self.save_group(&g)?;
        self.announce_group(group_id)?;
        Ok(())
    }

    /// Apply freshly-pulled group metadata (display name + member in-group
    /// nicknames + the authoritative member set) to the local in-memory group
    /// and persist it. Used by the receiver side after a `group_meta` notice:
    /// the sender already pushed the new meta to the server, so we read it back
    /// via `resolve_group` and fold it into our local `Group` here.
    ///
    /// Members: any member present in the server record but missing locally is
    /// added (this is how a freshly-added member reaches the receiver — without
    /// it the receiver's `group_members` table / member list would never learn
    /// the new peer). Members the receiver already has are left untouched (we
    /// don't drop local-only members here; removal is a separate, explicit flow).
    ///
    /// No re-announce (we're not the change originator). Unknown group is a
    /// no-op (we're not a member).
    pub fn apply_group_meta(
        &self,
        group_id: &str,
        name: &str,
        nicknames: &std::collections::BTreeMap<String, String>,
        members: &std::collections::BTreeMap<String, group::MemberInfo>,
    ) {
        if let Some(mut g) = self.get_group(group_id) {
            if !name.trim().is_empty() {
                g.set_name(name);
            }
            for (peer_id, nick) in nicknames {
                g.set_member_nickname(peer_id, nick);
            }
            // Add any members we don't have locally.
            for (peer_id, info) in members {
                if !g.has(peer_id) {
                    g.set_member(info.clone());
                }
            }
            let _ = self.save_group(&g);
        }
    }

    /// Publish the group key to every other member. Spawned onto a
    /// background thread (like `start_dm_redeliver`) because every known
    /// caller (create_group_flow, add_members, rotate_group) is sync and runs
    /// on the Slint/UI thread or a bare thread where `Handle::current()` may
    /// not exist. Takes `self: &Arc<Self>` so we can move an `Arc` clone into
    /// the worker; callers that already hold the client in an `Arc`
    /// (the app's `CLIENT: Mutex<Option<Arc<Client<Directory>>>) pay no
    /// extra cost (the clone is just a ref-count bump — all the
    /// `Arc<D>`/`Arc<Running>`/`Arc<Store>` internals are shared).
    ///
    /// The old implementation was strictly fire-and-forget: it enqueued
    /// `Cmd::Dial` and then `Cmd::GroupKeyDirect` back-to-back into the same
    /// mpsc, and the swarm handler called `send_request` *before* the dial
    /// had completed — the request was dropped by libp2p and the invite never
    /// arrived at any device that wasn't already connected (the "one client
    /// of the same user misses the group" symptom). This new path
    /// (`deliver_group_key_all` → `deliver_group_key`) dials, awaits the link,
    /// then awaits the peer's `ChatResponse`, and retries a second round after
    /// asking the directory to wake the peer if round 1 missed.
    pub fn publish_group_key(self: &Arc<Self>, group_id: &str) -> anyhow::Result<usize> {
        let g = self
            .get_group(group_id)
            .ok_or_else(|| anyhow::anyhow!("unknown group {group_id}"))?;
        let me = self.peer_base58();
        let members = g
            .member_ids()
            .into_iter()
            .filter(|p| p != &me)
            .collect::<Vec<_>>();
        if members.is_empty() {
            return Ok(0);
        }
        let client = Arc::clone(self);
        let gid_owned = group_id.to_string();
        let members_owned = members.clone();
        let thread_name = format!("chatx-group-key-{gid_owned}");
        std::thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("build group-key delivery runtime");
                let n = rt
                    .block_on(client.deliver_group_key_all(&gid_owned, &members_owned))
                    .unwrap_or(0);
                let total = members_owned.len();
                if n < total {
                    tracing::warn!(
                        group = %gid_owned,
                        delivered = n,
                        attempted = total,
                        "group-key publish: some members did not ack"
                    );
                }
            })
            .expect("spawn group-key delivery thread");
        Ok(members.len())
    }

    /// Async version: deliver `group_id`'s key to every member in `members`
    /// (skipping self; caller filters), in parallel. Each delivery is
    /// idempotent on the receiver — `apply_inbound::GroupKey` derives the
    /// `Group` from `resolve_group` + `open_secret`, both pure of prior
    /// state — so a redelivery of the same bundle to the same peer is
    /// harmless.
    pub async fn deliver_group_key_all(
        &self,
        group_id: &str,
        members: &[String],
    ) -> anyhow::Result<usize> {
        let g = self
            .get_group(group_id)
            .ok_or_else(|| anyhow::anyhow!("unknown group {group_id}"))?;
        let me = self.peer_base58();
        let secret = g.secret();
        // Pre-compute the sealed bundle per member synchronously (it's fast
        // and pure — X25519+AES-GCM); the async work is dial+ack only.
        // A single member's seal failure (e.g. a bad e2e key) must NOT abort
        // the whole batch — isolate it and keep going. This is the
        // "user bob has two approved devices B and C" case: even if sealing
        // one of them hiccups, the other still has to receive the key.
        let mut jobs: Vec<(PeerId, String)> = Vec::new();
        for peer in members {
            if peer == &me {
                continue;
            }
            let their_e2e = match g.member(peer) {
                Some(mi) => mi.e2e_public.clone(),
                None => continue,
            };
            let bundle = match group::seal_secret(self.account(), &their_e2e, &secret) {
                Ok(b) => b,
                Err(e) => {
                    tracing::warn!(
                        peer = %peer,
                        group = group_id,
                        err = %e,
                        "group-key deliver: seal failed for one member; continuing with the rest"
                    );
                    continue;
                }
            };
            let sealed = crate::account::b64(&bundle);
            let pid = match peer.parse::<PeerId>() {
                Ok(p) => p,
                Err(_) => continue,
            };
            jobs.push((pid, sealed));
        }
        // Deliver to EVERY member. We're inside a dedicated worker runtime
        // thread (not the app's main runtime), so awaiting is safe and cheap.
        // The critical property: one peer's dial/ack failure MUST NOT stop the
        // other peers from receiving the key. `deliver_group_key` returns
        // `Ok(false)` (dial timeout / no endpoint / no ack) rather than `Err`,
        // but we still handle both arms — a single bad peer is routed to a
        // retry round while the healthy ones proceed immediately. The receiver
        // is idempotent (`apply_inbound::GroupKey` rebuilds the `Group` from
        // the directory + bundle), so a second redelivery round is harmless.
        let mut remaining: Vec<(PeerId, String)> = jobs;
        let mut delivered = 0usize;
        for _attempt in 0..2 {
            if remaining.is_empty() {
                break;
            }
            let mut still: Vec<(PeerId, String)> = Vec::new();
            for (pid, sealed) in remaining {
                let peer_b58 = pid.to_string();
                match self
                    .deliver_group_key(group_id, &peer_b58, pid, sealed.clone())
                    .await
                {
                    Ok(true) => delivered += 1,
                    Ok(false) | Err(_) => still.push((pid, sealed)),
                }
            }
            remaining = still;
            if !remaining.is_empty() && _attempt == 0 {
                // Brief settle window before the retry round — the straggler is
                // usually finishing its link handshake on round 1.
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        }
        for (pid, _) in &remaining {
            tracing::warn!(
                peer = %pid,
                group = group_id,
                "group-key deliver: peer did not ack even after a retry round"
            );
            // Durable redelivery: remember the failure so the background
            // group-key loop (`redeliver_pending_group_keys`) re-sends the key
            // once this peer is reachable again — including after the owner's
            // client restarts. The receiver is idempotent, so a later
            // redelivery is safe.
            if let Some(pool) = self.store.pool() {
                if let Err(e) = sqlite::gkeyq::enqueue(&pool, group_id, &pid.to_string()).await {
                    tracing::warn!(
                        peer = %pid,
                        group = group_id,
                        "group-key deliver: queue enqueue failed: {e}"
                    );
                }
            }
        }
        Ok(delivered)
    }

    /// Deliver `group`'s key to one `peer`, awaiting dial + ACK. Mirrors
    /// `try_send_dm_once`: round 1 = parallel dial of every candidate address
    /// (or the live link when already connected), round 2 = wake + retry via
    /// the directory. A failed delivery is logged but not fatal — the caller
    /// can retry on the next rotate/refresh, and the receiver is idempotent,
    /// so a redelivery is safe.
    async fn deliver_group_key(
        &self,
        group_id: &str,
        peer_base58: &str,
        peer: PeerId,
        sealed: String,
    ) -> anyhow::Result<bool> {
        let from = self.peer_base58();
        let e2e = self.e2e_public().to_string();
        let send_timeout = std::time::Duration::from_secs(8);
        let dial_wait = sw::DIAL_BACKOFF_DUR;

        if !self.peer_connected(&peer) {
            let rec = match self.dir.resolve_device(peer_base58) {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!(
                        peer = peer_base58,
                        group = group_id,
                        "group-key deliver: device not in directory: {e}"
                    );
                    return Ok(false);
                }
            };
            let mut addrs = Vec::new();
            for ep in &rec.endpoints {
                let Ok(addr) = ep.parse::<Multiaddr>() else {
                    continue;
                };
                if let Some(reason) = unroutable_reason(&addr) {
                    tracing::debug!(peer = peer_base58, skip = %reason, "group-key deliver");
                    continue;
                }
                if !addrs.iter().any(|a| a == &addr) {
                    addrs.push(addr);
                }
            }
            if addrs.is_empty() {
                tracing::warn!(
                    peer = peer_base58,
                    "group-key deliver: no dialable endpoint"
                );
                return Ok(false);
            }
            if !self.dial_and_wait(&peer, addrs, dial_wait).await {
                tracing::warn!(
                    peer = peer_base58,
                    group = group_id,
                    "group-key deliver: dial did not connect in {}s",
                    dial_wait.as_secs()
                );
                // Round 2: ask the directory to wake the peer, re-resolve, retry.
                if self.wake_peer(peer_base58) {
                    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    if let Ok(rec2) = self.dir.resolve_device(peer_base58) {
                        let mut fresh = Vec::new();
                        for ep in &rec2.endpoints {
                            let Ok(addr) = ep.parse::<Multiaddr>() else {
                                continue;
                            };
                            if unroutable_reason(&addr).is_some() {
                                continue;
                            }
                            if !fresh.iter().any(|a| a == &addr) {
                                fresh.push(addr);
                            }
                        }
                        if !fresh.is_empty() && self.dial_and_wait(&peer, fresh, dial_wait).await {
                            // fall through to send-with-ack below
                        } else {
                            tracing::warn!(
                                peer = peer_base58,
                                group = group_id,
                                "group-key deliver: post-wake dial did not connect"
                            );
                            return Ok(false);
                        }
                    } else {
                        tracing::warn!(
                            peer = peer_base58,
                            group = group_id,
                            "group-key deliver: cannot re-resolve after wake"
                        );
                        return Ok(false);
                    }
                } else {
                    return Ok(false);
                }
            }
        }
        // Link is established (or was): send the key on the request/response
        // channel and await the peer's ACK before declaring it delivered.
        let (tx, rx) = oneshot::channel::<anyhow::Result<()>>();
        if let Err(e) = self.running.cmd_tx.send(Cmd::GroupKeyDirect {
            peer,
            from,
            e2e,
            group_id: group_id.to_string(),
            sealed,
            ack_tx: Some(tx),
        }) {
            tracing::warn!(
                peer = peer_base58,
                group = group_id,
                "cmd channel closed: {e}"
            );
            return Ok(false);
        }
        match tokio::time::timeout(send_timeout, rx).await {
            Ok(Ok(Ok(()))) => {
                tracing::info!(
                    peer = peer_base58,
                    group = group_id,
                    "group key delivered (ack)"
                );
                Ok(true)
            }
            Ok(Ok(Err(e))) => {
                tracing::warn!(peer = peer_base58, group = group_id, ack_err = %e, "group key not acked");
                Ok(false)
            }
            Ok(Err(_)) => {
                // The waiter was dropped (e.g. peer disconnected before ack).
                tracing::warn!(
                    peer = peer_base58,
                    group = group_id,
                    "group key: peer dropped before ack"
                );
                Ok(false)
            }
            Err(_) => {
                tracing::warn!(
                    peer = peer_base58,
                    group = group_id,
                    "group key: no ack within {}s",
                    send_timeout.as_secs()
                );
                Ok(false)
            }
        }
    }

    pub async fn send_group_message(&self, group_id: &str, text: &str) -> anyhow::Result<()> {
        self.send_group_typed(group_id, &group::GroupMsgKind::Text, text, None)
            .await
    }

    /// Send a group voice / image body over the same sealed + broadcast path as
    /// text. `data` is the raw payload (s16le PCM for voice, photo bytes for
    /// image); `kind` must match.
    pub async fn send_group_media(
        &self,
        group_id: &str,
        kind: &group::GroupMsgKind,
        data: Vec<u8>,
    ) -> anyhow::Result<()> {
        self.send_group_typed(group_id, kind, "", Some(data.as_slice()))
            .await
    }

    async fn send_group_typed(
        &self,
        group_id: &str,
        kind: &group::GroupMsgKind,
        text: &str,
        data: Option<&[u8]>,
    ) -> anyhow::Result<()> {
        let bytes = data.map(|d| d.len()).unwrap_or(0);
        tracing::debug!(
            "[group] send_group group={group_id} kind={:?} text_len={} bytes={bytes}",
            kind,
            text.len()
        );
        let env = self.seal_group_message_typed(group_id, kind, text, data)?;

        // Dual delivery: fire BOTH the live gossipsub path (for members who
        // are online now) AND the server inbox (so members who are offline
        // can catch up when they next come online). Neither channel alone is
        // sufficient — gossipsub drops messages sent while no peer is
        // subscribed, and the server inbox is only read when a member polls.
        //
        // A failure on ONE channel is tolerated: the other channel still
        // delivers the message. Both failing means the message cannot reach
        // anyone (offline or online), so we surface the error.
        let mut server_ok = false;
        match self.dir.post_group_message(group_id, &env) {
            Ok(seq) => {
                tracing::debug!(group_id, seq, "sent group msg via server");
                server_ok = true;
            }
            Err(e) => {
                tracing::warn!(group_id, err = %e, "server inbox post failed; live path still delivers")
            }
        }
        let mut live_ok = false;
        match group::msg_wire(&env) {
            Ok(wire) => {
                let topic = sw::IdentTopic::new(sw::group_topic_name(group_id));
                match self
                    .running
                    .cmd_tx
                    .send(Cmd::GroupPublish { topic, data: wire })
                {
                    Ok(()) => live_ok = true,
                    Err(e) => {
                        tracing::warn!(group_id, err = %e, "gossipsub publish failed; server path still delivers")
                    }
                }
            }
            Err(e) => {
                tracing::warn!(group_id, err = %e, "group wire encode failed; server path still delivers")
            }
        }
        if !server_ok && !live_ok {
            anyhow::bail!("group {group_id}: both server and live delivery failed");
        }
        self.store_group_outbound(&env).await?;
        tracing::debug!("[group] send_group_message done group={group_id}");
        Ok(())
    }

    pub fn create_server_group(
        &self,
        group_id: impl Into<String>,
        members: Vec<MemberInfo>,
    ) -> anyhow::Result<group::Group> {
        let group_id = group_id.into();
        let me_peer = self.peer_base58();
        let mut g = group::Group::create(&group_id, me_peer.clone());
        g.set_mode(group::GroupMode::Server);
        g.set_member(MemberInfo {
            peer_id: me_peer.clone(),
            sign_pk: self.my_sign_pk().to_string(),
            e2e_public: self.e2e_public().to_string(),
        });
        let secret = g.secret();
        let my_e2e = self.e2e_public().to_string();
        let mut last_err: Option<String> = None;
        for m in members {
            if m.peer_id == me_peer {
                continue;
            }
            // Per-member isolation: a single bad member (bad e2e key, transient
            // directory failure) must not abort the whole group creation —
            // every other approved device still has to get its key slot.
            match group::seal_secret(&self.account, &m.e2e_public, &secret) {
                Ok(bundle) => {
                    let sealed = crate::account::b64(&bundle);
                    if let Err(e) = self
                        .dir
                        .put_group_key_slot(&group_id, &m.peer_id, &my_e2e, &sealed)
                    {
                        tracing::warn!(
                            peer = %m.peer_id,
                            group = %group_id,
                            err = %e,
                            "create_server_group: key slot write failed for one member; continuing"
                        );
                        last_err = Some(format!("member {}: {e}", m.peer_id));
                    }
                    g.set_member(m);
                }
                Err(e) => {
                    tracing::warn!(
                        peer = %m.peer_id,
                        group = %group_id,
                        err = %e,
                        "create_server_group: seal failed for one member; continuing"
                    );
                    last_err = Some(format!("member {}: {e}", m.peer_id));
                    g.set_member(m);
                }
            }
        }
        self.save_group(&g)?;
        self.announce_group(&group_id)?;
        if let Some(err) = last_err {
            tracing::warn!(group = %group_id, "create_server_group completed with per-member errors: {err}");
        }
        Ok(g)
    }

    pub fn join_server_group(&self, group_id: &str) -> anyhow::Result<group::Group> {
        let pubinfo = self.dir.resolve_group(group_id)?;
        let me = self.peer_base58();
        let my_info = pubinfo.members.get(&me).cloned().ok_or_else(|| {
            anyhow::anyhow!("not a member of group {group_id} (ask the owner to add you)")
        })?;

        let (sender_e2e, sealed_b64) = self.dir.get_group_key_slot(group_id, &me)?;
        let bundle = crate::account::from_b64(&sealed_b64)
            .ok_or_else(|| anyhow::anyhow!("bad server key slot for {group_id}"))?;

        let secret = group::open_secret(&self.account, &sender_e2e, &bundle)
            .map_err(|e| anyhow::anyhow!("open group key: {e}"))?;
        let mut g = group::Group::with_secret(pubinfo.group_id, pubinfo.owner, secret);
        g.set_mode(pubinfo.mode);
        for (pid, mi) in pubinfo.members {
            g.set_member(mi);
            let _ = pid;
        }
        if !g.has(&me) {
            g.set_member(my_info);
        }
        self.save_group(&g)?;
        Ok(g)
    }

    pub async fn fetch_server_inbox_from(&self, group_id: &str, from_seq: u64) -> Vec<String> {
        let entries = match self.dir.poll_group_messages(group_id, from_seq) {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!("fetch_server_inbox_from {group_id}: {e}");
                return Vec::new();
            }
        };
        let me = self.peer_base58();
        let mut touched = Vec::new();
        for entry in entries {
            if entry.from == me {
                continue;
            }
            let wire_b = match crate::account::from_b64(&entry.wire) {
                Some(b) => b,
                None => continue,
            };
            let _ = group::parse_group_wire(&wire_b);
            let _ = self.running.injected.send(sw::ChatEvent::GroupMail {
                topic: sw::group_topic_name(group_id),
                from: PeerId::random(),
                data: wire_b,
                seq: entry.seq,
            });
            touched.push(group_id.to_string());
        }
        touched
    }

    /// How often the "discover groups I'm a member of" sync may run. The
    /// catch-up pulls fire on every `Connected`/`GroupPeerSubscribed` event AND
    /// a 30s backstop, so an unthrottled `list_groups` would spam the directory
    /// on a busy account. 5s keeps discovery responsive without load.
    const GROUPS_SYNC_INTERVAL_MS: u64 = 5_000;

    /// Discover groups where I am a member but have NO local record yet, and
    /// claim my key slot for each (via the directory's `groups` directory).
    ///
    /// This is the missing piece for offline catch-up: a member who was added
    /// to a group while offline has no local `Group` row, so
    /// `poll_group_server_inbox` (which iterates the local group map) has
    /// nothing to pull. Claiming the key materializes the group locally so the
    /// subsequent inbox poll can deliver the messages they missed.
    ///
    /// Returns the ids of groups we newly claimed. Idempotent — re-claiming an
    /// existing group is a no-op, and the whole step is rate-limited.
    fn sync_membership(&self) -> Vec<String> {
        let me = self.peer_base58();
        // Cheap throttle check before touching the directory.
        let now = crate::message::now_ms();
        {
            let last = *self.groups_sync_last.lock().unwrap();
            if now.saturating_sub(last) < Self::GROUPS_SYNC_INTERVAL_MS {
                return Vec::new();
            }
        }
        let directory_groups = self.dir.list_groups();
        let known = {
            let g = self.groups.read();
            let s: std::collections::HashSet<String> = g.keys().cloned().collect();
            s
        };
        let mut claimed = Vec::new();
        for pubinfo in directory_groups {
            if known.contains(&pubinfo.group_id) {
                continue;
            }
            if !pubinfo.members.contains_key(&me) && pubinfo.owner != me {
                continue;
            }
            match self.join_server_group(&pubinfo.group_id) {
                Ok(_) => {
                    tracing::info!(group = %pubinfo.group_id, "claimed group membership for offline catch-up");
                    claimed.push(pubinfo.group_id);
                }
                Err(e) => {
                    // Not fatal: e.g. slot missing, or a P2P-mode group whose
                    // key is only distributed live. Live delivery still works;
                    // we just can't catch up offline.
                    tracing::debug!(group = %pubinfo.group_id, err = %e, "skip claiming group on sync");
                }
            }
        }
        if !claimed.is_empty() {
            *self.groups_sync_last.lock().unwrap() = crate::message::now_ms();
        }
        claimed
    }

    pub async fn poll_group_server_inbox(&self) -> Vec<String> {
        // Materialize any group memberships we're missing BEFORE polling, so a
        // member added to a group while offline can actually pull it.
        let _newly = self.sync_membership();
        let work: Vec<(String, u64)> = {
            let groups = self.groups.read();
            groups
                .values()
                .filter(|g| g.mode == group::GroupMode::Server)
                .map(|g| (g.group_id.clone(), g.last_server_seq))
                .collect()
        };

        let me = self.peer_base58();
        let mut touched: Vec<String> = Vec::new();
        for (sid, after) in work {
            let entries = match self.dir.poll_group_messages(&sid, after) {
                Ok(e) => e,
                Err(e) => {
                    tracing::warn!("poll server inbox {sid}: {e}");
                    continue;
                }
            };
            for entry in &entries {
                if entry.from == me {
                    continue;
                }
                let wire_b = match crate::account::from_b64(&entry.wire) {
                    Some(b) => b,
                    None => {
                        tracing::warn!(
                            "malformed server inbox entry (b64) for {sid} @ seq {}",
                            entry.seq
                        );
                        continue;
                    }
                };
                let wire = match group::parse_group_wire(&wire_b) {
                    Ok(w) => w,
                    Err(e) => {
                        tracing::warn!(
                            "malformed server inbox wire {sid} @ seq {}: {e}",
                            entry.seq
                        );
                        continue;
                    }
                };
                if wire.env.group_id != sid {
                    continue;
                }
                let _ = self.running.injected.send(sw::ChatEvent::GroupMail {
                    topic: sw::group_topic_name(&sid),
                    from: PeerId::random(),
                    data: wire_b,
                    seq: entry.seq,
                });
                touched.push(sid.clone());
            }
        }
        touched
    }

    fn advance_group_cursor(&self, group_id: &str, seq: u64) {
        if let Some(g) = self.groups.write().get_mut(group_id) {
            if seq > g.last_server_seq {
                g.last_server_seq = seq;
                let _ = self.persist_group_to_disk(g);
            }
        }
    }

    fn save_group(&self, g: &group::Group) -> anyhow::Result<()> {
        self.persist_group_to_disk(g)?;
        self.groups.write().insert(g.group_id.clone(), g.clone());
        Ok(())
    }

    fn persist_group_to_disk(&self, g: &group::Group) -> anyhow::Result<()> {
        g.save(
            &self.account,
            &self.groups_dir.join(format!("{}.json", g.group_id)),
        )?;
        Ok(())
    }

    pub async fn process_event(&self, evt: sw::ChatEvent) -> Option<String> {
        use sw::ChatEvent as E;
        // Fast-path for offline DM redelivery: the moment a peer's address is
        // re-discovered (mDNS / new relay endpoint), push any pending rows
        // without waiting for the 1.5 s poll tick. Best-effort — the
        // redelivery task remains the backstop if this fails.
        if let sw::ChatEvent::Discovered { peer, .. } = &evt {
            let b58 = peer.to_base58();
            self.redeliver_due(Some(b58.as_str())).await;
            self.redeliver_pending_group_keys(Some(b58.as_str())).await;
        }
        // A peer just connected inbound: flush any DMs we had queued for it.
        // `redeliver_due` is now fastpath-only (no dial), so this succeeds
        // only because a live link exists — exactly the "wait until they
        // connect in, then send" path. Same for pending group keys: the
        // member missed its invite and this is their (re)connection — the
        // only moment a passive redelivery can succeed.
        if let sw::ChatEvent::Connected(peer) = &evt {
            let b58 = peer.to_base58();
            self.redeliver_due(Some(b58.as_str())).await;
            self.redeliver_pending_group_keys(Some(b58.as_str())).await;
        }
        match evt {
            E::Text { peer, req } => {
                let peer_b58 = peer.to_base58();
                match req.kind {
                    message::MsgKind::Dm => {
                        let text = req.text.clone().unwrap_or_default();
                        // Receiver-side idempotency. `req.client_id` is the
                        // sender's stable local id for this logical message,
                        // carried on every redelivery. On first sight we record
                        // it and persist; on a repeat of the same id (a
                        // redelivery that the sender re-sent because its ACK
                        // was lost/timed out) we drop the copy so the user
                        // never sees the same message twice. `None` means the
                        // sender is legacy or it's a control frame (friend
                        // request) — those are never deduplicated here.
                        let chat =
                            store::dm_chat_id(&self.resolve_peer_username_local(&peer_b58).await);
                        if let (Some(cid), Some(pool)) = (req.client_id, self.store.pool()) {
                            let fresh = match sqlite::inbound_seen::mark(
                                &pool, cid as i64, &peer_b58,
                            )
                            .await
                            {
                                Ok(f) => f,
                                Err(e) => {
                                    // Table query failed — degrade to "persist it"
                                    // rather than silently dropping a real message.
                                    tracing::warn!("[dm] dedup mark failed: {e}; persisting");
                                    true
                                }
                            };
                            if !fresh {
                                tracing::debug!(
                                    client_id = cid,
                                    peer = %peer_b58,
                                    "[dm] duplicate redelivery dropped"
                                );
                                return None;
                            }
                            // Opportunistic retention sweep (cheap, indexed).
                            let _ = sqlite::inbound_seen::prune(&pool).await;
                        }
                        let _ = self
                            .store
                            .push(
                                &chat,
                                &peer_b58,
                                &text,
                                req.sealed.is_some(),
                                store::Kind::Text,
                            )
                            .await;
                        Some(chat)
                    }
                    _ => {
                        match self.apply_inbound(&req).await {
                            Ok(Some(r)) => match r {
                                InboundGroup::Key { group_id } => Some(group_id),
                                InboundGroup::Message { group_id, .. } => Some(group_id),
                            },
                            Ok(None) => None,
                            // The swarm already sent the ACK to the sender before
                            // we got here (`swarm.rs:1437` — `send_response` fires
                            // on receipt, not on successful apply). So if apply
                            // fails, the sender's console shows "delivered" while
                            // this device never creates the group row / never
                            // subscribes to the gossip topic — exactly the "I'm a
                            // member, I got the key, but I can't see messages"
                            // symptom users report for multi-device group joins.
                            // Log the full error so operators can distinguish
                            // transient (directory 404 / resolve_group timeout
                            // while the owner's announce is still propagating)
                            // from permanent (corrupt bundle, missing e2e key).
                            Err(e) => {
                                tracing::warn!(
                                    kind = ?req.kind,
                                    group_id = %req.group_id.as_deref().unwrap_or("<none>"),
                                    error = %e,
                                    "apply_inbound failed — sender already ACKed"
                                );
                                None
                            }
                        }
                    }
                }
            }
            E::GroupPacket { topic, from, data } => {
                self.inbound_group_wire(&topic, from, &data, 0).await
            }
            E::GroupMail {
                topic,
                from,
                data,
                seq,
            } => {
                let gid = self.inbound_group_wire(&topic, from, &data, seq).await;
                if let Some(gid) = &gid {
                    self.advance_group_cursor(gid, seq);
                }
                gid
            }
            // `ExternalAddrConfirmed` is surfaced to the application layer (the
            // event pump) so it can immediately re-announce endpoints via
            // `heartbeat()`; the core deliberately does not act on it here
            // since `self` is a bare `&Client`, not the owning `Arc`.
            _ => None,
        }
    }

    async fn inbound_group_wire(
        &self,
        topic: &str,
        from: PeerId,
        data: &[u8],
        _seq: u64,
    ) -> Option<String> {
        let group_id = sw::topic_to_group_id(topic)?;
        if from.to_base58() == self.peer_base58() {
            return None;
        }
        if !self.group_member(&group_id) {
            return None;
        }
        let wire = match group::parse_group_wire(data) {
            Ok(w) => w,
            Err(e) => {
                tracing::warn!("parse group wire for {group_id}: {e}");
                return None;
            }
        };
        if wire.env.group_id != group_id {
            return None;
        }
        match self.open_group_message(&group_id, &wire.env) {
            Ok(plain) => {
                // Receiver-side idempotency. A group message now travels BOTH
                // the live gossipsub path and the server inbox (offline
                // catch-up), so the same logical message arrives twice. The
                // sender's stable `client_id` is identical on both copies —
                // on first sight we record it and persist; on the second
                // copy we drop it so the user never sees a duplicate. `None`
                // (legacy v<=2 sender) is never deduplicated.
                if let (Some(cid), Some(pool)) = (plain.client_id, self.store.pool()) {
                    let fresh =
                        match sqlite::group_seen::mark(&pool, cid as i64, &wire.env.from).await {
                            Ok(f) => f,
                            Err(e) => {
                                tracing::warn!("[group] dedup mark failed: {e}; persisting");
                                true
                            }
                        };
                    if !fresh {
                        tracing::debug!(group_id, client_id = cid, "drop duplicate group delivery");
                        return Some(group_id);
                    }
                    let _ = sqlite::group_seen::prune(&pool).await;
                }
                let _ = self.store_group_inbound(&wire.env).await;
                Some(group_id)
            }
            Err(e) => {
                tracing::warn!("open group msg {group_id}: {e}");
                None
            }
        }
    }

    pub async fn drain_inbound(&self) -> Vec<String> {
        let mut out = Vec::new();
        while let Some(evt) = self.try_next_event().await {
            if let Some(id) = self.process_event(evt).await {
                out.push(id);
            }
        }
        out
    }

    fn group_member(&self, group_id: &str) -> bool {
        let guard = self.groups.read();
        guard
            .get(group_id)
            .map(|g| g.has(&self.peer_base58()))
            .unwrap_or(false)
    }
}

fn tcp_port_of(addr: &str) -> Option<u16> {
    addr.parse::<Multiaddr>()
        .ok()
        .as_ref()
        .and_then(|a| {
            a.iter().find_map(|c| {
                if let libp2p::multiaddr::Protocol::Tcp(p) = c {
                    Some(p)
                } else {
                    None
                }
            })
        })
        .filter(|p| *p != 0)
}

/// True when a multiaddr is dial-able from *another* network — i.e. it carries
/// a public (non-link-local / non-RFC1918, non-loopback) IPv4, or it is a
/// relay-circuit address (`/p2p-circuit/...`). Private LAN addresses such as
/// `192.168.*`, `10.*`, `172.16-31.*`, `127.*` and `::1` are NOT routable.
fn is_routable_public_or_circuit(addr: &str) -> bool {
    let Ok(m) = addr.parse::<Multiaddr>() else {
        return false;
    };
    let mut has_public_ip = false;
    for c in m.iter() {
        match c {
            libp2p::multiaddr::Protocol::P2pCircuit => return true,
            libp2p::multiaddr::Protocol::Ip4(ip) => {
                if !ip.is_loopback()
                    && !ip.is_unspecified()
                    && !ip.is_private()
                    && !ip.is_link_local()
                    && !is_cgnat(ip)
                {
                    has_public_ip = true;
                }
            }
            libp2p::multiaddr::Protocol::Ip6(ip) => {
                if !ip.is_loopback() && !ip.is_unspecified() && !ip.is_unicast_link_local() {
                    has_public_ip = true;
                }
            }
            _ => {}
        }
    }
    has_public_ip
}

/// Priority class of an announced endpoint, lowest value = tried first.
/// LAN < public STUN/egress < relay circuit, so the dialer burns its budget
/// on the cheapest, most likely-to-succeed paths before falling through to
/// the relay tunnel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EndpointPriority {
    Lan = 0,
    Public = 1,
    Relay = 2,
}

pub fn endpoint_priority(addr: &Multiaddr) -> EndpointPriority {
    // A relay-circuit route carries `/p2p-circuit`; it is the most expensive
    // path (a full third-party hop) so it sorts last.
    if addr
        .iter()
        .any(|c| matches!(c, libp2p::multiaddr::Protocol::P2pCircuit))
    {
        return EndpointPriority::Relay;
    }
    // Public (globally-routable) IP => direct public candidate; a private /
    // link-local / unspecified / **CGNAT** IP => LAN-tier candidate (tried
    // first). CGNAT (100.64.0.0/10, RFC 6598) is carrier-grade NAT: the
    // address looks public but is only reachable behind the operator's own
    // carrier, so it is NOT a cross-network dial target and must not sort
    // above the relay fallback.
    let mut has_public = false;
    let mut has_private = false;
    for c in addr.iter() {
        match c {
            libp2p::multiaddr::Protocol::Ip4(ip) => {
                if ip.is_loopback() || ip.is_unspecified() || ip.is_private() || is_cgnat(ip) {
                    has_private = true;
                } else {
                    has_public = true;
                }
            }
            libp2p::multiaddr::Protocol::Ip6(ip) => {
                if ip.is_loopback() || ip.is_unspecified() || ip.is_unicast_link_local() {
                    has_private = true;
                } else {
                    has_public = true;
                }
            }
            _ => {}
        }
    }
    if has_public && !has_private {
        EndpointPriority::Public
    } else {
        EndpointPriority::Lan
    }
}

/// True when `ip` falls in the CGNAT range (RFC 6598, `100.64.0.0/10`).
/// These addresses are not globally routable — they sit behind carrier-grade
/// NAT — so they must not be mistaken for a public dial target.
fn is_cgnat(ip: std::net::Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 100 && (o[1] & 0xC0) == 64
}

fn unroutable_reason(addr: &Multiaddr) -> Option<&'static str> {
    let mut saw_tcp0 = false;
    for comp in addr.iter() {
        match comp {
            libp2p::multiaddr::Protocol::Tcp(0) => saw_tcp0 = true,
            libp2p::multiaddr::Protocol::Ip4(ip) if ip.is_loopback() || ip.is_unspecified() => {
                return Some("loopback/wildcard ip");
            }
            libp2p::multiaddr::Protocol::Ip6(ip) if ip.is_loopback() || ip.is_unspecified() => {
                return Some("loopback/wildcard ip");
            }
            // Note: we intentionally do NOT drop RFC1918 / link-local IPs here.
            // Peers on the same LAN only share a private `192.168.x` /
            // `10.x` / `172.16-31.x` address with each other — stripping it
            // breaks same-subnet direct connects.
            _ => {}
        }
    }
    if saw_tcp0 {
        return Some("tcp/0 placeholder");
    }
    None
}

fn current_egress_ip() -> Option<String> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:53").ok()?;
    sock.local_addr().ok()?.ip().to_string().into()
}

#[cfg(test)]
mod endpoint_priority_tests {
    use super::*;

    #[test]
    fn lan_public_relay_ordering() {
        let lan = "/ip4/192.168.1.10/tcp/4001".parse::<Multiaddr>().unwrap();
        let public = "/ip4/203.0.113.5/tcp/4001".parse::<Multiaddr>().unwrap();
        let relay = "/ip4/203.0.113.9/tcp/1883/p2p/QmYwAPJzv5CZsnA625s3Xf2nemtYgPpHdWEz79ojWnPbdG/p2p-circuit/p2p/QmYwAPJzv5CZsnA625s3Xf2nemtYgPpHdWEz79ojWnPbdG"
            .parse::<Multiaddr>()
            .unwrap();
        assert_eq!(endpoint_priority(&lan), EndpointPriority::Lan);
        assert_eq!(endpoint_priority(&public), EndpointPriority::Public);
        assert_eq!(endpoint_priority(&relay), EndpointPriority::Relay);
        assert!(EndpointPriority::Lan < EndpointPriority::Public);
        assert!(EndpointPriority::Public < EndpointPriority::Relay);
    }

    #[test]
    fn cgnat_is_not_public() {
        // RFC 6598 carrier-grade NAT: looks public, is not globally routable,
        // so it must sort as the cheap LAN tier (not the cross-network Public tier).
        let cgnat = "/ip4/100.64.0.17/tcp/4001".parse::<Multiaddr>().unwrap();
        let cgnat2 = "/ip4/100.127.255.255/tcp/4001".parse::<Multiaddr>().unwrap();
        let edge_outside = "/ip4/99.64.0.17/tcp/4001".parse::<Multiaddr>().unwrap();
        let edge_outside2 = "/ip4/101.64.0.17/tcp/4001".parse::<Multiaddr>().unwrap();
        assert_eq!(endpoint_priority(&cgnat), EndpointPriority::Lan);
        assert_eq!(endpoint_priority(&cgnat2), EndpointPriority::Lan);
        // Just outside the /10: genuinely public.
        assert_eq!(endpoint_priority(&edge_outside), EndpointPriority::Public);
        assert_eq!(endpoint_priority(&edge_outside2), EndpointPriority::Public);
        assert!(!is_routable_public_or_circuit("/ip4/100.64.0.17/tcp/4001"));
        assert!(is_routable_public_or_circuit("/ip4/203.0.113.5/tcp/4001"));
    }

    #[test]
    fn stable_sort_keeps_tier_internal_order() {
        let mut eps = vec![
            // relay (sorted last)
            "/ip4/1.2.3.4/tcp/1883/p2p/QmYwAPJzv5CZsnA625s3Xf2nemtYgPpHdWEz79ojWnPbdG/p2p-circuit/p2p/QmYwAPJzv5CZsnA625s3Xf2nemtYgPpHdWEz79ojWnPbdG".to_string(),
            // public (middle)
            "/ip4/203.0.113.5/tcp/4001".to_string(),
            // lan (first)
            "/ip4/192.168.1.10/tcp/4001".to_string(),
            // another lan (first, after the previous lan — stable)
            "/ip6/fe80::1/tcp/4001".to_string(),
        ];
        eps.sort_by_key(|a| {
            a.parse::<Multiaddr>()
                .map(|addr| endpoint_priority(&addr))
                .unwrap_or(EndpointPriority::Lan)
        });
        assert_eq!(eps[0], "/ip4/192.168.1.10/tcp/4001");
        assert_eq!(eps[1], "/ip6/fe80::1/tcp/4001");
        assert_eq!(eps[2], "/ip4/203.0.113.5/tcp/4001");
        assert_eq!(
            eps[3],
            "/ip4/1.2.3.4/tcp/1883/p2p/QmYwAPJzv5CZsnA625s3Xf2nemtYgPpHdWEz79ojWnPbdG/p2p-circuit/p2p/QmYwAPJzv5CZsnA625s3Xf2nemtYgPpHdWEz79ojWnPbdG"
        );
    }
}
