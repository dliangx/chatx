use pinyin::ToPinyin;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Resolve a chat-list preview from the stored `last_message_preview` field.
///
/// DMs are stored in cleartext and pass through unchanged. Group text rows
/// store a base64 sealed envelope (E2E ciphertext) in this column, so the
/// plaintext is recovered with `open_stored_group_message` (the same call the
/// chat window uses). If the envelope can't be opened yet (group key not held
/// or no client) the preview is left blank rather than surfacing raw base64.
fn resolve_preview(is_group: bool, chat_id: &str, stored: Option<String>) -> String {
    let stored = stored.filter(|s| !s.is_empty()).unwrap_or_default();
    if !is_group {
        return stored;
    }
    if stored.is_empty() {
        return String::new();
    }
    let Some(client) = crate::CLIENT.lock().unwrap().clone() else {
        return String::new();
    };
    client
        .open_stored_group_message(chat_id, &stored)
        .map(|plain| plain.text)
        .unwrap_or_default()
}

#[derive(Debug, Clone)]
pub struct ChatRow {
    pub key: i32,
    /// Underlying conversation key (string chat id: DM pair hash or group id).
    pub chat_id: String,
    pub title: String,
    pub preview: String,
    pub is_group: bool,
    pub time_ms: i64,
    pub unread: i64,
    pub peer_id: String,
    /// Peer/group avatar file path (empty when none).
    pub avatar_path: String,
    pub is_pinned: bool,
    pub pinned_at: i64,
    /// Conversation type: 0=DM, 1=group, 2=AI-assistant. Drives which view the
    /// chat list opens for the row (chat room vs AI assistant).
    pub conv_type: i32,
    pub draft: String,
}

#[derive(Debug, Clone)]
pub struct ContactRow {
    pub key: i32,
    pub user_id: i64,
    pub peer_id: String,
    pub name: String,
    /// WeChat-style A-Z section the contact belongs in (pinyin initial).
    pub letter: char,
    pub is_following: bool,
    pub follows_me: bool,
    pub image: String,
}

pub fn contact_letter(name: &str) -> char {
    for c in name.chars() {
        if c.is_ascii_alphabetic() {
            return c.to_ascii_uppercase();
        }
        if let Some(p) = c.to_pinyin() {
            return p
                .first_letter()
                .chars()
                .next()
                .unwrap_or('#')
                .to_ascii_uppercase();
        }
    }
    '#'
}

/// Direction of a friend request relative to me.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrqDir {
    /// Someone asked to add me (shows in the Contacts inbox).
    Inbox,
    /// I asked to add them (shows in the add-contact flow as pending).
    Sent,
}

/// One friend request, in the inbox (they asked) or my sent list (I asked).
/// `peer_id` is always the OTHER party's libp2p peer id.
#[derive(Debug, Clone)]
pub struct FriendRequestData {
    pub id: i32,
    pub peer_id: String,
    /// Best-effort display name (username if known, else peer id).
    pub name: String,
    pub time_ms: i64,
    pub dir: FrqDir,
}

#[derive(Debug, Clone)]
pub struct DiscoverRow {
    pub key: i32,
    pub post_id: i64,
    pub title: String,
    pub author: String,
    pub likes: i64,
    pub liked: bool,
    pub recommends: i64,
    pub recommended: bool,
    /// Comment count (denormalised from `social_posts.comment_count`). Kept in
    /// sync with the DB on load / comment / reconcile so the feed card and the
    /// detail page never disagree.
    pub comments: i64,
    /// If this post was synced from a friend, the base58 peer id of the
    /// canonical owner (the publisher's device). Used to route a viewer's
    /// like/comment back to the post's author (B path). `None` when unknown.
    pub source_peer_id: Option<String>,
    /// The post's immutable cross-device identity (the publisher's `post_uid`).
    /// The key a `React` op resolves on. `0` when unknown.
    pub post_uid: i64,
    /// First media file path (cover) for the discover card. Empty when the
    /// post has no media.
    pub cover: String,
}

#[derive(Debug, Clone)]
pub struct NoteRowData {
    /// Stable 32-bit UI key (Slint `int` is 32-bit; note ids are 64-bit).
    pub key: i32,
    /// Underlying SQLite note id (64-bit), used for DB writes/deletes.
    pub note_id: i64,
    pub content: String,
    pub created_at: i64,
}

/// In-memory state for one account. All reads by the UI go through this.
/// Writes mutate this first, then fire-and-forget persistence to SQLite.
#[derive(Debug, Clone, Default)]
pub struct DataBackend {
    pub chats: Vec<ChatRow>,
    pub contacts: Vec<ContactRow>,
    pub friend_requests: Vec<FriendRequestData>,
    pub discover: Vec<DiscoverRow>,
    /// My personal notes, newest first.
    pub notes: Vec<NoteRowData>,
    chat_key_to_id: HashMap<i32, String>,
    contact_key_to_id: HashMap<i32, i64>,
    /// Shared key <-> post_id maps so one post is one row key across all feed lists.
    key_to_post: HashMap<i32, i64>,
    post_to_key: HashMap<i64, i32>,
    /// Stable key <-> note id maps (UI keys are 32-bit, note ids are 64-bit).
    key_to_note: HashMap<i32, i64>,
    note_to_key: HashMap<i64, i32>,
    /// Stable UI key -> friend request (dir + other peer) for accept/reject.
    frq_key_to: HashMap<i32, (FrqDir, String)>,
    next_key: i32,
}

impl DataBackend {
    fn bump(&mut self) -> i32 {
        self.next_key += 1;
        self.next_key
    }

    pub fn chat_id_for(&self, key: i32) -> Option<&str> {
        self.chat_key_to_id.get(&key).map(|s| s.as_str())
    }

    /// Reverse lookup: the UI key for a chat, given its string `chat_id`
    /// (e.g. `grp-123` / `dm:alice`). `None` if not in the in-memory list.
    pub fn key_for_chat_id(&self, chat_id: &str) -> Option<i32> {
        self.chat_key_to_id
            .iter()
            .find(|(_, c)| c.as_str() == chat_id)
            .map(|(k, _)| *k)
    }

    pub fn contact_id_for(&self, key: i32) -> Option<i64> {
        self.contact_key_to_id.get(&key).copied()
    }

    /// Resolve a contact list key to its stored peer/user id text (the value
    /// used for directory lookups), if the contact still exists.
    pub fn peer_id_for(&self, key: i32) -> Option<&str> {
        self.contacts
            .iter()
            .find(|r| r.key == key)
            .map(|r| r.peer_id.as_str())
    }

    /// Resolve a contact list key to its directory username (the value used
    /// for `/v1/users/` lookups), if the contact still exists.
    pub fn username_for(&self, key: i32) -> Option<&str> {
        self.contacts
            .iter()
            .find(|r| r.key == key)
            .map(|r| r.name.as_str())
    }

    pub fn post_id_for(&self, key: i32) -> Option<i64> {
        self.key_to_post.get(&key).copied()
    }

    /// True when a row for this post is already in the in-memory feed set.
    pub fn has_post(&self, post_id: i64) -> bool {
        self.post_to_key.contains_key(&post_id)
    }

    pub fn key_for_post(&mut self, post_id: i64) -> i32 {
        if let Some(k) = self.post_to_key.get(&post_id) {
            return *k;
        }
        let key = self.bump();
        self.post_to_key.insert(post_id, key);
        self.key_to_post.insert(key, post_id);
        key
    }

    pub fn key_for_note(&mut self, note_id: i64) -> i32 {
        if let Some(k) = self.note_to_key.get(&note_id) {
            return *k;
        }
        let key = self.bump();
        self.note_to_key.insert(note_id, key);
        self.key_to_note.insert(key, note_id);
        key
    }

    pub fn note_id_for(&self, key: i32) -> Option<i64> {
        self.key_to_note.get(&key).copied()
    }

    /// Apply a like/unlike toggle to every list that contains `key`.
    /// Returns the new liked state + count of the first row touched.
    pub fn toggle_like(&mut self, key: i32) -> (bool, i64) {
        let mut result = (false, 0);
        for row in self.discover.iter_mut() {
            if row.key == key {
                row.liked = !row.liked;
                row.likes += if row.liked { 1 } else { -1 };
                result = (row.liked, row.likes);
            }
        }
        result
    }

    /// Apply a recommend/unrecommend toggle. Mirrors `toggle_like` for the
    /// separate `recommend_count` / `social_recommends` path.
    pub fn toggle_recommend(&mut self, key: i32) -> (bool, i64) {
        let mut result = (false, 0);
        for row in self.discover.iter_mut() {
            if row.key == key {
                row.recommended = !row.recommended;
                row.recommends += if row.recommended { 1 } else { -1 };
                result = (row.recommended, row.recommends);
            }
        }
        result
    }

    /// Apply an unread-count bump / clear for a conversation.
    pub fn clear_unread(&mut self, key: i32) {
        if let Some(row) = self.chats.iter_mut().find(|r| r.key == key) {
            row.unread = 0;
        }
    }

    /// Remove a conversation from the list by its UI key.
    pub fn remove_chat(&mut self, key: i32) {
        self.chats.retain(|r| r.key != key);
        self.chat_key_to_id.remove(&key);
    }

    /// Change the display title of a chat row by its UI key (e.g. after a
    /// group rename). Returns true when a matching row was updated.
    pub fn set_chat_title(&mut self, key: i32, title: &str) -> bool {
        if let Some(row) = self.chats.iter_mut().find(|r| r.key == key) {
            row.title = title.to_string();
            true
        } else {
            false
        }
    }

    /// Set the in-progress draft text for a chat row (per-conversation).
    /// Returns the chat id string when a matching row was updated, `None`
    /// otherwise (so the caller can skip the DB write).
    pub fn set_chat_draft(&mut self, key: i32, draft: &str) -> Option<String> {
        self.chats
            .iter_mut()
            .find(|r| r.key == key)
            .map(|r| {
                r.draft = draft.to_string();
                r.chat_id.clone()
            })
    }

    /// Flip the pinned flag + stamp the pin time on a chat row.
    pub fn set_chat_pinned(&mut self, key: i32, pinned: bool) -> bool {
        if let Some(row) = self.chats.iter_mut().find(|r| r.key == key) {
            row.is_pinned = pinned;
            row.pinned_at = if pinned {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0)
            } else {
                0
            };
            true
        } else {
            false
        }
    }

    /// Remove a contact from the list by its UI key.
    pub fn remove_contact(&mut self, key: i32) {
        self.contact_key_to_id.remove(&key);
        self.contacts.retain(|r| r.key != key);
    }

    /// Append a new chat row to the in-memory chat list. `avatar_path` is the
    /// local path of the counterparty's 40×40 avatar (may be empty for groups
    /// or peers without one); the chat list renders it next to the title.
    pub fn append_chat(
        &mut self,
        chat_id: String,
        title: String,
        is_group: bool,
        peer_id: String,
        avatar_path: String,
    ) -> i32 {
        let key = self.bump();
        self.chat_key_to_id.insert(key, chat_id.clone());
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        self.chats.push(ChatRow {
            key,
            chat_id,
            title,
            preview: String::new(),
            is_group,
            time_ms: now_ms,
            unread: 0,
            peer_id,
            avatar_path,
            is_pinned: false,
            pinned_at: 0,
            conv_type: if is_group { 1 } else { 0 },
            draft: String::new(),
        });
        key
    }

    /// Append a new friend to the in-memory contact list.
    pub fn append_contact(
        &mut self,
        user_id: i64,
        peer_id: String,
        name: String,
        image: String,
    ) -> i32 {
        let key = self.bump();
        self.contact_key_to_id.insert(key, user_id);
        self.contacts.push(ContactRow {
            key,
            user_id,
            peer_id,
            letter: contact_letter(&name),
            name,
            is_following: false,
            follows_me: false,
            image,
        });
        key
    }

    /// True if a contact already exists for `peer_id` or `name`.
    pub fn has_contact(&self, peer_id: &str, name: &str) -> bool {
        self.contacts
            .iter()
            .any(|c| c.peer_id == peer_id || c.name == name)
    }

    /// Record a friend request in the UI state and return its stable key.
    pub fn add_friend_request(
        &mut self,
        other_peer: &str,
        name: String,
        time_ms: i64,
        dir: FrqDir,
    ) -> i32 {
        let key = self.bump();
        self.frq_key_to.insert(key, (dir, other_peer.to_string()));
        self.friend_requests.push(FriendRequestData {
            id: key,
            peer_id: other_peer.to_string(),
            name,
            time_ms,
            dir,
        });
        key
    }

    /// Resolve a friend-request UI key back to its (dir, other peer).
    pub fn frq_for(&self, key: i32) -> Option<(FrqDir, &str)> {
        self.frq_key_to
            .get(&key)
            .map(|(dir, peer)| (*dir, peer.as_str()))
    }

    /// Resolve a friend-request UI key back to its display name AND username.
    /// The `name` is what the UI shows; for friend rows stored from a P2P
    /// frame the `name` is the counterparty's *username* so we can use it
    /// directly as the second arg of `Client::decide_friend_request`.
    pub fn frq_for_name(&self, key: i32) -> Option<(FrqDir, &str, &str)> {
        let dir_peer = self.frq_for(key)?;
        let name = self
            .friend_requests
            .iter()
            .find(|r| r.id == key)
            .map(|r| r.name.as_str())
            .unwrap_or(dir_peer.1);
        Some((dir_peer.0, dir_peer.1, name))
    }

    /// Remove a friend request by UI key.
    pub fn remove_friend_request(&mut self, key: i32) {
        self.friend_requests.retain(|r| r.id != key);
        self.frq_key_to.remove(&key);
    }

    /// Remove any friend request between me and `other` of the given direction.
    pub fn remove_friend_request_if(&mut self, other: &str, dir: FrqDir) {
        let mut hit: Option<i32> = None;
        for r in &self.friend_requests {
            if r.peer_id == other && r.dir == dir {
                hit = Some(r.id);
                break;
            }
        }
        if let Some(k) = hit {
            self.remove_friend_request(k);
        }
    }
}

pub type ArcBackend = Arc<RwLock<DataBackend>>;

/// Resolve a libp2p peer id (or username) to a display name: the account's
/// nickname, falling back to its username, falling back to the raw string.
pub async fn name_for_peer(pool: &SqlitePool, peer: &str) -> String {
    if !peer.is_empty() {
        if let Ok(Some(user_id)) = sqlite::devices::ensure_user_by_peer(pool, peer).await {
            if let Ok(Some(u)) = sqlite::users::get(pool, user_id).await {
                let label = u
                    .nickname
                    .clone()
                    .filter(|s| !s.is_empty())
                    .or_else(|| u.username.clone().filter(|s| !s.is_empty()));
                if let Some(label) = label {
                    return label;
                }
            }
        }
    }
    if !peer.is_empty() {
        if let Ok(Some(u)) = sqlite::users::get_by_username(pool, peer).await {
            let label = u
                .nickname
                .clone()
                .filter(|s| !s.is_empty())
                .or_else(|| u.username.clone().filter(|s| !s.is_empty()));
            if let Some(label) = label {
                return label;
            }
        }
    }
    peer.to_string()
}

/// Load the friend-request state (inbox + sent) for `me_peer` into `b`.
pub async fn load_fr_requests(
    pool: &SqlitePool,
    me_peer: &str,
    b: &mut DataBackend,
) -> anyhow::Result<()> {
    b.friend_requests.clear();
    b.frq_key_to.clear();

    let inbox = sqlite::social::frq_inbox(pool, me_peer).await?;
    for r in inbox {
        let name = r.note.unwrap_or_else(|| r.requester.clone());
        b.add_friend_request(&r.requester, name, r.created_at, FrqDir::Inbox);
    }

    let sent = sqlite::social::frq_sent(pool, me_peer).await?;
    for r in sent {
        b.add_friend_request(
            &r.recipient,
            r.note.unwrap_or_else(|| r.recipient.clone()),
            r.created_at,
            FrqDir::Sent,
        );
    }
    Ok(())
}

pub async fn load(pool: &SqlitePool, me: &str) -> anyhow::Result<(DataBackend, String)> {
    let mut b = DataBackend::default();

    // Resolve the string account id onto an integer user row id.
    let me_id = sqlite::users::get_by_username(pool, me)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no user row for {me}; run login to create one"))?
        .id;
    // Collapse duplicate post rows left by the moment pull-back loop: a post we
    // authored can loop back to us (friend syncs it → friend reacts → their
    // copy's ts bumps → our next round pulls it back from the friend), and the
    // pull path's identity-keyed dedup used to insert it as a second row.
    // Idempotent; a failure here must not block the login load.
    match sqlite::social_feed::dedupe_posts_by_uid(pool, me_id).await {
        Ok(0) => {}
        Ok(n) => tracing::info!("[moment] removed {n} duplicate post row(s) sharing a post_uid"),
        Err(e) => tracing::warn!("[moment] dedupe_posts_by_uid failed: {e}"),
    }
    // Collapse duplicate comment rows left by the double-timestamp race (the
    // same comment arrived via the React push AND the pull-back loop with
    // millisecond-different created_at values). Idempotent; a failure here
    // must not block the login load.
    match sqlite::social_feed::dedupe_comments(pool).await {
        Ok(0) => {}
        Ok(n) => tracing::info!("[moment] collapsed {n} duplicate comment row(s)"),
        Err(e) => tracing::warn!("[moment] dedupe_comments failed: {e}"),
    }
    let my_nickname = sqlite::users::get(pool, me_id)
        .await?
        .and_then(|u| u.nickname)
        .unwrap_or_default();

    // ---- chat list ----
    let items = sqlite::joins::chat_list(pool, me, 200).await?;
    for c in items {
        let key = b.bump();
        // Chat key: the string chat id (stored in `name` for core-created rows).
        let chat_key = c.name.clone().unwrap_or_else(|| c.id.to_string());
        let is_ai = c.type_ == 2;
        // Group vs DM: the chat id is authoritative. core always names group
        // ids `grp-…` whereas DM ids are `c<hash>` (and never `grp-`), so the
        // `conversations.type` column — which `ensure_dm` forces to 0 — cannot
        // be trusted for groups. Fall back to it for legacy rows.
        let is_group = !is_ai && (chat_key.starts_with("grp-") || c.type_ == 1);
        let title = if is_ai {
            // AI-assistant conversations are titled by their first user turn.
            sqlite::messages::first_user_message(pool, &chat_key)
                .await
                .unwrap_or_else(|_| "AI assistant".to_string())
        } else if is_group {
            group_display_name(pool, &chat_key)
                .await
                .unwrap_or_else(|| "Group".to_string())
        } else {
            c.peer_nickname
                .clone()
                .filter(|s| !s.is_empty())
                .or_else(|| c.peer_username.clone().filter(|s| !s.is_empty()))
                .or_else(|| c.name.clone().filter(|s| !s.is_empty()))
                .unwrap_or_else(|| c.id.to_string())
        };
        b.chat_key_to_id.insert(key, chat_key.clone());
        // Group previews are stored as a sealed envelope (E2E ciphertext);
        // `resolve_preview` decrypts them so the list shows plaintext. AI and
        // DM previews are cleartext.
        let preview = resolve_preview(is_group, &chat_key, c.last_message_preview.clone());
        b.chats.push(ChatRow {
            key,
            chat_id: chat_key,
            title,
            preview,
            is_group,
            time_ms: c.last_message_time.unwrap_or(0),
            unread: c.unread_count,
            peer_id: c.peer_id.unwrap_or_default(),
            avatar_path: c.avatar_path.clone().unwrap_or_default(),
            is_pinned: c.is_pinned,
            pinned_at: if c.is_pinned {
                c.last_message_time.unwrap_or(0)
            } else {
                0
            },
            conv_type: if is_ai { 2 } else if is_group { 1 } else { 0 },
            draft: c.draft.clone().unwrap_or_default(),
        });
    }

    // ---- contacts (friends) ----
    let friends = sqlite::joins::friends_with_profile(pool, me_id, 500).await?;
    for f in friends {
        let key = b.bump();
        let name = f.username.clone().unwrap_or_else(|| f.user_id.to_string());
        let user_id = f.user_id;
        b.contact_key_to_id.insert(key, user_id);
        let image = f.avatar_path.clone().unwrap_or_default();

        let peer_id = f.device_peer_id.clone().unwrap_or_default();
        b.contacts.push(ContactRow {
            key,
            user_id,
            peer_id,
            letter: contact_letter(&name),
            name,
            is_following: f.i_follow_them,
            follows_me: f.they_follow_me,
            image,
        });
    }

    // WeChat-style ordering: group by letter ('#' last), alphabetical inside.
    let rank = |c: char| if c == '#' { '[' } else { c }; // '[' sorts just after 'Z'
    b.contacts.sort_by(|a, b| {
        rank(a.letter)
            .cmp(&rank(b.letter))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });

    // ---- discovery feed ----
    let posts = sqlite::joins::feed(pool, me_id, true, 200, 0).await?;
    for p in posts {
        let key = b.key_for_post(p.id);
        b.discover.push(DiscoverRow {
            key,
            post_id: p.id,
            title: p.content.unwrap_or_default(),
            author: p
                .author_nickname
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| p.author_username.clone().filter(|s| !s.trim().is_empty()))
                .or_else(|| p.user_name.clone().filter(|s| !s.trim().is_empty()))
                .unwrap_or_default(),
            likes: p.like_count,
            liked: p.i_liked,
            recommends: p.recommend_count,
            recommended: p.i_recommended,
            comments: p.comment_count,
            source_peer_id: p.source_peer_id,
            post_uid: p.post_uid,
            cover: first_preview_or_media(&p.preview_urls, &p.media_urls),
        });
    }

    Ok((b, my_nickname))
}

/// Trim `text` to a short, human-readable snippet centred on the first
/// (ASCII-case-insensitive) occurrence of `needle`, within `radius` chars of
/// it, with `…` marks at elided ends. When `needle` is empty or absent the
/// head of the string is returned, so the result is always a bounded
/// preview.
pub fn snippet_around(text: &str, needle: &str, radius: usize) -> String {
    if text.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = text.chars().collect();
    let lower: Vec<char> = chars.iter().map(|c| c.to_ascii_lowercase()).collect();
    let needle_l: Vec<char> = needle.chars().map(|c| c.to_ascii_lowercase()).collect();
    let pos = if needle_l.is_empty() {
        0
    } else {
        lower
            .windows(needle_l.len())
            .position(|w| w == needle_l.as_slice())
            .unwrap_or(0)
    };
    let start = pos.saturating_sub(radius);
    let end = (pos + needle_l.len())
        .saturating_add(radius)
        .min(chars.len());
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.push_str(&chars[start..end].iter().collect::<String>());
    if end < chars.len() {
        out.push('…');
    }
    out
}

/// Card cover path: prefer the (small) preview of a post; fall back to the
/// full-resolution original (e.g. old rows that predate `preview_urls` or
/// posts whose previews failed to generate).
pub fn first_preview_or_media(
    preview_urls: &Option<String>,
    media_urls: &Option<String>,
) -> String {
    let p = first_media(preview_urls);
    if !p.is_empty() {
        return p;
    }
    first_media(media_urls)
}

/// First non-empty file path from a stored `media_urls` column (JSON array or
/// bare path), for the discover card cover. Empty string when the post has
/// no media.
pub fn first_media(media_urls: &Option<String>) -> String {
    let Some(s) = media_urls
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    else {
        return String::new();
    };
    if let Ok(v) = serde_json::from_str::<Vec<String>>(s) {
        if let Some(first) = v.into_iter().find(|x| !x.trim().is_empty()) {
            return first;
        }
        return String::new();
    }
    if !s.starts_with('[') {
        return s.to_string();
    }
    String::new()
}

pub async fn refresh_chat_row(
    pool: &SqlitePool,
    me: &str,
    b: &mut DataBackend,
    chat_id: &str,
) -> anyhow::Result<bool> {
    // Use full chat_list to find the matching entry (cheap for a local sqlite on a single user).
    let items = sqlite::joins::chat_list(pool, me, 200).await?;
    let Some(src) = items.iter().find(|c| c.name.as_deref() == Some(chat_id)) else {
        if b.chats.iter().any(|r| r.chat_id == chat_id) {
            return Ok(false);
        }
        let is_group = chat_id.starts_with("grp-");
        let title = if is_group {
            "Group".to_string()
        } else {
            chat_id.to_string()
        };
        let key = b.bump();
        b.chat_key_to_id.insert(key, chat_id.to_string());
        b.chats.push(ChatRow {
            key,
            chat_id: chat_id.into(),
            title,
            preview: String::new(),
            is_group,
            time_ms: 0,
            unread: 0,
            peer_id: String::new(),
            avatar_path: String::new(),
            is_pinned: false,
            pinned_at: 0,
            conv_type: if is_group { 1 } else { 0 },
            draft: String::new(),
        });
        return Ok(true);
    };
    let src_chat_key = src.name.clone().unwrap_or_else(|| src.id.to_string());
    let is_new = !b.chats.iter().any(|r| r.chat_id == src_chat_key);
    if is_new {
        // The conversation exists in sqlite (created by `ensure_dm` when the
        // first message landed) but no in-memory row yet: materialize it now.
        let is_ai = src.type_ == 2;
        let is_group = !is_ai && (chat_id.starts_with("grp-") || src.type_ == 1);
        let title = if is_ai {
            sqlite::messages::first_user_message(pool, &chat_id)
                .await
                .unwrap_or_else(|_| "AI assistant".to_string())
        } else if is_group {
            group_display_name(pool, &chat_id)
                .await
                .unwrap_or_else(|| "Group".to_string())
        } else {
            src.peer_nickname
                .clone()
                .filter(|s| !s.is_empty())
                .or_else(|| src.peer_username.clone().filter(|s| !s.is_empty()))
                .or_else(|| src.name.clone().filter(|s| !s.is_empty()))
                .unwrap_or_else(|| src.id.to_string())
        };
        let key = b.bump();
        b.chat_key_to_id.insert(key, src_chat_key.clone());
        b.chats.push(ChatRow {
            key,
            chat_id: src_chat_key.clone(),
            title,
            preview: resolve_preview(
                is_group,
                &src_chat_key,
                src.last_message_preview.clone(),
            ),
            is_group,
            time_ms: src.last_message_time.unwrap_or(0),
            unread: src.unread_count,
            peer_id: src.peer_id.clone().unwrap_or_default(),
            avatar_path: src.avatar_path.clone().unwrap_or_default(),
            is_pinned: src.is_pinned,
            pinned_at: if src.is_pinned {
                src.last_message_time.unwrap_or(0)
            } else {
                0
            },
            conv_type: if src.type_ == 2 { 2 } else if is_group { 1 } else { 0 },
            draft: src.draft.clone().unwrap_or_default(),
        });
        return Ok(true);
    }
    let Some(row) = b.chats.iter_mut().find(|r| r.chat_id == src_chat_key) else {
        return Ok(false);
    };
    // Group vs DM is decided by the chat id prefix (`grp-…`), not sqlite's
    // `conversations.type` — `insert_row` always writes type=0 via
    // `ensure_dm`, so a group's type column is unreliable. AI (type 2) is
    // decided by sqlite's type column.
    let is_ai = src.type_ == 2;
    let is_group = !is_ai && chat_id.starts_with("grp-");

    let title = if is_ai {
        sqlite::messages::first_user_message(pool, &chat_id)
            .await
            .unwrap_or_else(|_| "AI assistant".to_string())
    } else if is_group {
        group_display_name(pool, &chat_id)
            .await
            .or_else(|| {
                if !row.title.is_empty() && row.title != "Group" {
                    Some(row.title.clone())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| "Group".to_string())
    } else {
        src.peer_nickname
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| src.peer_username.clone().filter(|s| !s.is_empty()))
            .or_else(|| src.name.clone().filter(|s| !s.is_empty()))
            .unwrap_or_else(|| src.id.to_string())
    };
    let peer_id = src.peer_id.clone().unwrap_or_default();

    let new = ChatRow {
        key: row.key,
        chat_id: src_chat_key.clone(),
        title,

        preview: if is_group {
            resolve_preview(true, &src_chat_key, src.last_message_preview.clone())
        } else {
            src.last_message_preview.clone().unwrap_or_default()
        },
        is_group,
        time_ms: src.last_message_time.unwrap_or(0),
        unread: src.unread_count,
        peer_id: peer_id.clone(),
        avatar_path: src.avatar_path.clone().unwrap_or_default(),
        is_pinned: row.is_pinned,
        pinned_at: row.pinned_at,
        // Preserve the row's conversation type (DM/group/AI) — `is_group` only
        // reflects the chat-id prefix, not type=2.
        conv_type: if src.type_ == 2 { 2 } else { row.conv_type },
        // The in-flight draft is managed separately (input box); a refresh of
        // the row's metadata must not clobber what the user is typing.
        draft: row.draft.clone(),
    };
    let changed = new.title != row.title
        || new.preview != row.preview
        || new.unread != row.unread
        || new.time_ms != row.time_ms
        || new.peer_id != row.peer_id
        || new.avatar_path != row.avatar_path;
    *row = new;
    Ok(changed)
}

/// Persist a discovery like/unlike toggle to SQLite (fire and forget).
pub async fn persist_like_toggle(
    pool: &SqlitePool,
    me: &str,
    post_id: i64,
    want_liked: bool,
) -> anyhow::Result<()> {
    let me_id = sqlite::users::get_by_username(pool, me)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no user row for {me}; run login to create one"))?
        .id;
    let currently = sqlite::social_feed::has_liked(pool, post_id, me_id).await?;
    if currently == want_liked {
        return Ok(());
    }
    if want_liked {
        sqlite::social_feed::like(pool, post_id, me_id).await?;
    } else {
        sqlite::social_feed::unlike(pool, post_id, me_id).await?;
    }
    Ok(())
}

/// Persist a discovery recommend/unrecommend toggle to SQLite (fire and forget).
/// Mirrors `persist_like_toggle` for the separate `social_recommends` path.
pub async fn persist_recommend_toggle(
    pool: &SqlitePool,
    me: &str,
    post_id: i64,
    want_recommended: bool,
) -> anyhow::Result<()> {
    let me_id = sqlite::users::get_by_username(pool, me)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no user row for {me}; run login to create one"))?
        .id;
    let currently = sqlite::social_feed::has_recommended(pool, post_id, me_id).await?;
    if currently == want_recommended {
        return Ok(());
    }
    if want_recommended {
        sqlite::social_feed::recommend(pool, post_id, me_id).await?;
    } else {
        sqlite::social_feed::unrecommend(pool, post_id, me_id).await?;
    }
    Ok(())
}

pub async fn group_display_name(pool: &SqlitePool, chat_id: &str) -> Option<String> {
    let num = chat_id.strip_prefix("grp-")?.parse::<i64>().ok()?;
    let name = sqlite::groups::get(pool, num).await.ok().flatten()?.name;
    (!name.is_empty()).then_some(name)
}

/// Persist a group row plus its members into the local SQLite store.
/// `members` is a list of `(peer_id, role)` tuples — pass **every** member
/// (owner + selected users' devices), not just the current user.
pub async fn persist_group(
    pool: &SqlitePool,
    chat_id: &str,
    name: &str,
    owner_user_id: i64,
    members: &[(String, i64)],
) -> Option<i64> {
    let num = chat_id.strip_prefix("grp-")?.parse::<i64>().ok()?;
    // `groups.create` upserts the group row on id.
    if let Err(e) = sqlite::groups::create(pool, num, name, owner_user_id, None).await {
        tracing::warn!("[persist_group] groups.create({num}) failed: {e}");
    }
    for (peer_id, role) in members {
        if peer_id.is_empty() {
            continue;
        }
        if let Err(e) = sqlite::groups::add_member(pool, num, peer_id, *role).await {
            tracing::warn!("[persist_group] groups.add_member({num}) failed: {e}");
        }
    }

    match sqlite::conversations::resolve_id(pool, chat_id).await {
        Ok(Some(cid)) => {
            if let Err(e) = sqlite::conversations::upsert(
                pool,
                cid,
                &sqlite::conversations::ConversationPatch {
                    type_: Some(1),
                    name: Some(chat_id.to_string()),
                    avatar_path: None,
                },
            )
            .await
            {
                tracing::warn!("[persist_group] conversations.upsert({cid}) failed: {e}");
            }
        }
        Ok(None) => {
            let id = sqlite::new_id();
            if let Err(e) = sqlite::conversations::upsert(
                pool,
                id,
                &sqlite::conversations::ConversationPatch {
                    type_: Some(1),
                    name: Some(chat_id.to_string()),
                    avatar_path: None,
                },
            )
            .await
            {
                tracing::warn!("[persist_group] conversations.upsert failed: {e}");
            }
        }
        Err(e) => tracing::warn!("[persist_group] resolve_id failed: {e}"),
    }
    Some(num)
}

/// Resolve the display name for a group-message sender. Priority: the
/// sender's **in-group nickname** (`group_members.nickname` for this group,
/// keyed by the sender's peer_id) → the sender's global profile nickname /
/// username → the raw peer id. `chat_id` is the `grp-…` conversation id; it
/// is used to scope the per-group nickname lookup so the same person can have
/// different display names in different groups.
pub async fn group_sender_name(pool: &SqlitePool, chat_id: &str, sender: &str) -> String {
    if let Some(num) = chat_id.strip_prefix("grp-").and_then(|n| n.parse::<i64>().ok()) {
        if let Ok(rows) = sqlite::groups::list_members(pool, num).await {
            for m in rows {
                if m.peer_id == sender {
                    if let Some(nick) = m.nickname.filter(|n| !n.trim().is_empty()) {
                        return nick;
                    }
                    break;
                }
            }
        }
    }
    if let Ok(Some(user_id)) = sqlite::devices::ensure_user_by_peer(pool, sender).await {
        if let Ok(Some(u)) = sqlite::users::get(pool, user_id).await {
            let label = u
                .nickname
                .clone()
                .filter(|s| !s.is_empty())
                .or_else(|| u.username.clone().filter(|s| !s.is_empty()));
            if let Some(label) = label {
                return label;
            }
        }
    }
    if !sender.is_empty() {
        if let Ok(Some(u)) = sqlite::users::get_by_username(pool, sender).await {
            let label = u
                .nickname
                .clone()
                .filter(|s| !s.is_empty())
                .or_else(|| u.username.clone().filter(|s| !s.is_empty()));
            if let Some(label) = label {
                return label;
            }
        }
    }
    sender.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn note_key_mapping() {
        let mut b = DataBackend::default();
        // These two 64-bit ids share the same low 32 bits, so a naive
        // `id as i32` would alias them; the stable key must not.
        let id_a: i64 = 0x0000_0000_0000_0001;
        let id_b: i64 = 0x0001_0000_0000_0001;
        assert_eq!(id_a as u32, id_b as u32);
        let k1 = b.key_for_note(id_a);
        let k2 = b.key_for_note(id_b);
        assert_ne!(k1, k2);
        assert_eq!(b.note_id_for(k1), Some(id_a));
        assert_eq!(b.note_id_for(k2), Some(id_b));
        // Reusing the same note id returns the same key.
        assert_eq!(b.key_for_note(id_a), k1);
        assert_eq!(b.note_id_for(999), None);
    }

    #[test]
    fn snippet_around_centres_on_match() {
        assert_eq!(snippet_around("abcdefghij", "ef", 1), "…defg…");
        assert_eq!(snippet_around("abcdef", "zz", 2), "abcd…"); // absent -> head
        assert_eq!(snippet_around("ab", "ab", 9), "ab"); // shorter than radius
    }

    #[test]
    fn snippet_around_is_case_and_script_safe() {
        // Case-insensitive on ASCII…
        assert!(snippet_around("Hello World", "world", 2).contains("World"));
        // …and exact on multichar scripts (char-count based, no UTF-8 splits).
        assert_eq!(snippet_around("苹果香蕉芒果", "香蕉", 1), "…果香蕉芒…");
        assert_eq!(snippet_around("", "x", 3), "");
    }

    #[test]
    fn toggle_like_math() {
        let mut b = DataBackend::default();
        let key = 42;
        b.post_to_key.insert(1, key);
        b.key_to_post.insert(key, 1);
        b.discover.push(DiscoverRow {
            key,
            post_id: 1,
            title: "hi".into(),
            author: "a".into(),
            likes: 3,
            liked: false,
            recommends: 0,
            recommended: false,
            comments: 0,
            source_peer_id: None,
            post_uid: 0,
            cover: String::new(),
        });
        let (liked, likes) = b.toggle_like(key);
        assert!(liked);
        assert_eq!(likes, 4);
        let (liked, likes) = b.toggle_like(key);
        assert!(!liked);
        assert_eq!(likes, 3);
    }

    #[tokio::test]
    async fn load_populates_discover() {
        let pool = sqlite::open_memory().await.unwrap();
        let me = "me";
        // seed a friend + a post
        sqlite::users::upsert(
            &pool,
            1,
            &sqlite::users::UserPatch {
                username: Some("me".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        sqlite::users::upsert(
            &pool,
            2,
            &sqlite::users::UserPatch {
                nickname: Some("One".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        sqlite::social::add(&pool, 1, 2).await.unwrap();
        let post = sqlite::social_feed::create_post(
            &pool,
            2,
            Some("One"),
            Some("hello"),
            None,
            None,
            0,
            1000,
        )
        .await
        .unwrap();
        sqlite::social_feed::like(&pool, post.id, 1).await.unwrap();

        let (b, _nickname) = load(&pool, me).await.unwrap();
        assert_eq!(b.contacts.len(), 1);
        assert_eq!(b.contacts[0].name, "2"); // username is empty -> falls back to user_id
        assert_eq!(b.discover.len(), 1);
        assert!(b.discover[0].liked);
        assert_eq!(b.discover[0].likes, 1);
    }

    #[tokio::test]
    async fn refresh_chat_row_materializes_new_dm() {
        let pool = sqlite::open_memory().await.unwrap();
        let me = "me-peer";
        let me_id = 100;
        sqlite::users::upsert(
            &pool,
            me_id,
            &sqlite::users::UserPatch {
                username: Some(me.to_string()),
                nickname: Some("Me".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let their_id = 200;
        sqlite::users::upsert(
            &pool,
            their_id,
            &sqlite::users::UserPatch {
                username: Some("them".into()),
                nickname: Some("Them".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        // Bind a device for the peer so chat_list resolves the join → title.
        sqlite::devices::bind_device(&pool, their_id, "them-peer")
            .await
            .unwrap();

        // The sender side already pushed a message into the shared store:
        // `insert_row` ensures the conversation exists in sqlite.
        // DM ids are keyed by the peer's *username*; `them-peer` is just
        // the base58 dial id, the username is the stable key.
        let dm = chatx_core::store::dm_chat_id("them");
        let _ = sqlite::messages::insert_row(
            &pool,
            &sqlite::MsgRow {
                id: 0,
                chat_id: dm.clone(),
                sender: "them-peer".into(),
                text: "hello!".into(),
                sealed: false,
                t: 1234,
                mine: false,
                media_kind: sqlite::MediaKind::None,
                media_path: None,
                media_duration_ms: None,
            },
        )
        .await
        .unwrap();

        // Receiver's in-memory state: empty.
        let mut b = DataBackend::default();
        let _me_user = me_id;
        let changed = refresh_chat_row(&pool, me, &mut b, &dm).await.unwrap();
        assert!(changed, "inbound first message must produce a new chat row");
        let row = b
            .chats
            .iter()
            .find(|r| r.chat_id == dm)
            .expect("chat row present");
        assert!(!row.is_group);
        assert_eq!(row.peer_id, "them-peer");
        assert_eq!(row.title, "Them");
        assert_eq!(row.preview, "hello!");
        assert_eq!(row.unread, 1);
        assert_eq!(row.time_ms, 1234);

        // Idempotency: a second refresh must not duplicate the row.
        let _ = refresh_chat_row(&pool, me, &mut b, &dm).await.unwrap();
        let n_dm = b.chats.iter().filter(|r| r.chat_id == dm).count();
        assert_eq!(n_dm, 1, "no duplicate rows on subsequent refresh");
    }
}
