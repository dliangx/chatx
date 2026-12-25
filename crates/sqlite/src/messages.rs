use crate::conversations;
use crate::{MediaKind, MsgRow, Pool, new_id, now_ms};
use sqlx::FromRow;

/// 0=text, 1=image, 2=voice, 3=video, 4=file, 5=system
pub const MSG_TYPE_TEXT: i64 = 0;
pub const MSG_TYPE_IMAGE: i64 = 1;
pub const MSG_TYPE_VOICE: i64 = 2;
pub const MSG_TYPE_VIDEO: i64 = 3;
pub const MSG_TYPE_FILE: i64 = 4;
pub const MSG_TYPE_SYSTEM: i64 = 5;

/// 0=sending, 1=sent, 2=delivered, 3=read, 4=failed
pub const STATUS_SENDING: i64 = 0;
pub const STATUS_SENT: i64 = 1;
pub const STATUS_DELIVERED: i64 = 2;
pub const STATUS_READ: i64 = 3;
pub const STATUS_FAILED: i64 = 4;

#[derive(Debug, Clone, FromRow, serde::Serialize, serde::Deserialize)]
pub struct Message {
    pub id: i64,
    pub conversation_id: i64,
    pub sender_user_id: Option<i64>,
    pub sender_peer_id: Option<String>,
    pub msg_type: i64,
    pub text_content: Option<String>,
    pub media_path: Option<String>,
    pub media_size: Option<i64>,
    pub media_duration: Option<i64>,
    pub thumbnail_path: Option<String>,
    pub timestamp: i64,
    pub status: i64,
    pub reply_to: Option<i64>,
    pub is_encrypted: bool,
    pub sync_seq: Option<i64>,
    pub mentions: Option<String>,
}

#[derive(Debug, Default, Clone)]
pub struct NewMessage {
    pub id: Option<i64>,
    pub conversation_id: i64,
    pub sender_user_id: Option<i64>,
    pub sender_peer_id: Option<String>,
    pub msg_type: i64,
    pub text_content: Option<String>,
    pub media_path: Option<String>,
    pub media_size: Option<i64>,
    pub media_duration: Option<i64>,
    pub thumbnail_path: Option<String>,
    pub timestamp: Option<i64>,
    pub status: Option<i64>,
    pub reply_to: Option<i64>,
    pub is_encrypted: bool,
    pub sync_seq: Option<i64>,
    pub mentions: Option<String>,
    /// True when this message was sent by the local user (does not bump unread).
    pub from_me: bool,
}

impl NewMessage {
    /// Constructor for messages where the sender is a known local user id.
    pub fn text(conversation_id: i64, sender_user_id: i64, text: impl Into<String>) -> Self {
        Self {
            conversation_id,
            sender_user_id: Some(sender_user_id),
            msg_type: MSG_TYPE_TEXT,
            text_content: Some(text.into()),
            ..Default::default()
        }
    }
}

/// Insert a message and bump the owning conversation's denormalized fields.
pub async fn insert(pool: &Pool, m: &NewMessage) -> anyhow::Result<i64> {
    let id = m.id.unwrap_or_else(new_id);
    let ts = m.timestamp.unwrap_or_else(now_ms);
    let status = m.status.unwrap_or(STATUS_SENT);

    let mut trans = pool.begin().await?;
    {
        let unread_bump = if m.from_me || m.msg_type == MSG_TYPE_SYSTEM {
            0
        } else {
            1
        };
        sqlx::query(
            "INSERT INTO conversations (id, type, last_message_time, unread_count)
             VALUES (?1, 0, ?2, ?3)
             ON CONFLICT(id) DO UPDATE SET
                last_message_time = MAX(COALESCE(last_message_time, 0), ?2),
                unread_count      = MAX(0, unread_count + ?3)",
        )
        .bind(m.conversation_id)
        .bind(ts)
        .bind(unread_bump)
        .execute(trans.as_mut())
        .await?;

        sqlx::query(
            "UPDATE conversations SET
                last_message_id   = ?1,
                last_message_preview = ?2
             WHERE id = ?3",
        )
        .bind(id)
        .bind(m.text_content.as_deref().unwrap_or_default())
        .bind(m.conversation_id)
        .execute(trans.as_mut())
        .await?;

        sqlx::query(
            "INSERT INTO messages
                (id, conversation_id, sender_user_id, sender_peer_id, msg_type, text_content, media_path, media_size,
                  media_duration, thumbnail_path, timestamp, status, reply_to, is_encrypted, sync_seq, mentions)
              VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
        )
        .bind(id)
        .bind(m.conversation_id)
        .bind(m.sender_user_id)
        .bind(&m.sender_peer_id)
        .bind(m.msg_type)
        .bind(&m.text_content)
        .bind(&m.media_path)
        .bind(m.media_size)
        .bind(m.media_duration)
        .bind(&m.thumbnail_path)
        .bind(ts)
        .bind(status)
        .bind(m.reply_to)
        .bind(m.is_encrypted)
        .bind(m.sync_seq)
        .bind(&m.mentions)
        .execute(trans.as_mut())
        .await?;
    }
    trans.commit().await?;
    Ok(id)
}

pub async fn insert_row(pool: &Pool, m: &MsgRow) -> anyhow::Result<()> {
    let conversation_id = conversations::ensure_dm(pool, &m.chat_id).await?;
    let sender_user_id = crate::devices::ensure_user_by_peer(pool, &m.sender).await?;
    // DM conversations are keyed by the peer's username in `name` (set by the
    // caller's chat id, `dm:<username>`), so there is no per-conversation peer
    // id column to stamp here. The sender's device binding (peer -> user) is
    // kept for display and p2p dialing.
    let (msg_type, media_path, media_duration) = match (m.media_kind, m.media_path.as_deref()) {
        (MediaKind::Voice, Some(p)) if !p.is_empty() => (
            MSG_TYPE_VOICE,
            Some(p.to_string()),
            m.media_duration_ms.map(|d| d as i64),
        ),
        (MediaKind::Image, Some(p)) if !p.is_empty() => (MSG_TYPE_IMAGE, Some(p.to_string()), None),
        (MediaKind::File, Some(p)) if !p.is_empty() => (MSG_TYPE_FILE, Some(p.to_string()), None),
        _ => (MSG_TYPE_TEXT, None, None),
    };
    insert(
        pool,
        &NewMessage {
            // Honour a caller-provided id (set to the row's timestamp `t` by
            // `Store::push`) so the row's `id`, its in-memory `id`, and the
            // app's send-badge key all agree on one value. `0` keeps the
            // legacy auto-generated id for the few callers that don't set it.
            id: if m.id > 0 { Some(m.id) } else { None },
            conversation_id,
            sender_user_id,
            sender_peer_id: Some(m.sender.clone()),
            msg_type,
            text_content: Some(m.text.clone()),
            media_path,
            media_duration,
            timestamp: Some(m.t as i64),
            is_encrypted: m.sealed,
            from_me: m.mine,
            ..Default::default()
        },
    )
    .await?;
    Ok(())
}

pub async fn get(pool: &Pool, id: i64) -> anyhow::Result<Option<Message>> {
    let row = sqlx::query_as::<_, Message>("SELECT * FROM messages WHERE id = ?1")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

/// The first user turn's text in an AI conversation (used as its list title).
pub async fn first_user_message(pool: &Pool, name: &str) -> anyhow::Result<String> {
    let row: Option<String> = sqlx::query_scalar(
        "SELECT m.text_content
           FROM messages m
           JOIN conversations c ON c.id = m.conversation_id
          WHERE c.name = ?1 AND m.sender_peer_id = 'user'
          ORDER BY m.timestamp ASC, m.id ASC
          LIMIT 1",
    )
    .bind(name)
    .fetch_optional(pool)
    .await?;
    Ok(row.unwrap_or_default())
}

/// All AI-assistant conversations, newest activity first. Returns
/// `(name, title, last_message_time)` where `title` is the first user turn.
pub async fn ai_conversations(pool: &Pool) -> anyhow::Result<Vec<(String, String, i64)>> {
    let names: Vec<(String, i64)> = sqlx::query_as(
        "SELECT name, COALESCE(last_message_time, 0)
           FROM conversations WHERE type = 2 AND name IS NOT NULL
          ORDER BY COALESCE(last_message_time, 0) DESC, id DESC",
    )
    .fetch_all(pool)
    .await?;
    let mut out = Vec::with_capacity(names.len());
    for (name, ts) in names {
        let title = first_user_message(pool, &name).await.unwrap_or_default();
        out.push((name, title, ts));
    }
    Ok(out)
}

/// Load an AI-assistant conversation's turns in ascending order. Returns
/// `(is_assistant, text)` pairs — user turns were written with
/// `sender_peer_id = "user"`, assistant turns with `"bot"`.
pub async fn load_ai_turns(pool: &Pool, name: &str) -> anyhow::Result<Vec<(bool, String)>> {
    let rows: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT COALESCE(m.sender_peer_id, '') AS sender, m.text_content
           FROM messages m
           JOIN conversations c ON c.id = m.conversation_id
          WHERE c.name = ?1
          ORDER BY m.timestamp ASC, m.id ASC",
    )
    .bind(name)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(sender, text)| (sender == "bot", text.unwrap_or_default()))
        .collect())
}

/// One hit from [`search_ai_turns`].
#[derive(Debug, Clone, PartialEq)]
pub struct AiTurnHit {
    /// Conversation name (`ai:<id>`).
    pub conv: String,
    /// Send time, milliseconds since the epoch.
    pub ts: i64,
    /// True for assistant turns (`sender_peer_id = "bot"`).
    pub is_assistant: bool,
    /// The matching message text.
    pub text: String,
}

/// Search the AI-assistant conversations (`conversations.type = 2`) for
/// `pattern` — a case-insensitive substring of message text (LIKE
/// metacharacters in it are escaped, so they match literally). Newest
/// first; at most `limit` hits. Powers the assistant's `search_chats`
/// tool: its cross-session memory.
pub async fn search_ai_turns(
    pool: &Pool,
    pattern: &str,
    limit: u32,
) -> anyhow::Result<Vec<AiTurnHit>> {
    let escaped = pattern
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    let rows: Vec<(String, i64, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT c.name, m.timestamp, m.sender_peer_id, m.text_content
           FROM messages m
           JOIN conversations c ON c.id = m.conversation_id
          WHERE c.type = 2
            AND m.text_content LIKE '%' || ?1 || '%' ESCAPE '\\'
          ORDER BY m.timestamp DESC, m.id DESC
          LIMIT ?2",
    )
    .bind(escaped)
    .bind(limit as i64)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(conv, ts, sender, text)| AiTurnHit {
            conv,
            ts,
            is_assistant: sender.as_deref() == Some("bot"),
            text: text.unwrap_or_default(),
        })
        .collect())
}

/// Append one AI-assistant turn (user or assistant) to the conversation keyed
/// by `name` (`ai:<id>`), stamping the denormalized last-message fields.
pub async fn insert_ai_turn(
    pool: &Pool,
    name: &str,
    is_assistant: bool,
    text: &str,
) -> anyhow::Result<i64> {
    let conv = conversations::ensure_ai(pool, name).await?;
    let sender = if is_assistant { "bot" } else { "user" };
    let ts = crate::now_ms();
    let id = crate::new_id();
    let mut trans = pool.begin().await?;
    {
        sqlx::query(
            "UPDATE conversations SET
                last_message_id   = ?1,
                last_message_preview = ?2,
                last_message_time = ?3
              WHERE id = ?4",
        )
        .bind(id)
        .bind(text)
        .bind(ts)
        .bind(conv)
        .execute(trans.as_mut())
        .await?;

        sqlx::query(
            "INSERT INTO messages
                (id, conversation_id, sender_peer_id, msg_type, text_content, timestamp, status)
              VALUES (?1, ?2, ?3, 0, ?4, ?5, 1)",
        )
        .bind(id)
        .bind(conv)
        .bind(sender)
        .bind(text)
        .bind(ts)
        .execute(trans.as_mut())
        .await?;
    }
    trans.commit().await?;
    Ok(id)
}

/// Legacy shim: load all messages for a string chat id, resolving the sender's
/// text identity back from `users`.
pub async fn load_all(pool: &Pool, chat_id: &str) -> anyhow::Result<Vec<MsgRow>> {
    let Some(conversation_id) = conversations::resolve_id(pool, chat_id).await? else {
        return Ok(Vec::new());
    };
    load_rows(pool, conversation_id, chat_id, None, None).await
}

/// Legacy shim: paged load for a string chat id.
pub async fn load_page(
    pool: &Pool,
    chat_id: &str,
    limit: u32,
    offset: u32,
) -> anyhow::Result<Vec<MsgRow>> {
    let Some(conversation_id) = conversations::resolve_id(pool, chat_id).await? else {
        return Ok(Vec::new());
    };
    load_rows(
        pool,
        conversation_id,
        chat_id,
        Some(limit as i64),
        Some(offset as i64),
    )
    .await
}

async fn load_rows(
    pool: &Pool,
    conversation_id: i64,
    chat_id: &str,
    limit: Option<i64>,
    offset: Option<i64>,
) -> anyhow::Result<Vec<MsgRow>> {
    let limit = limit.unwrap_or(-1);
    let offset = offset.unwrap_or(0);

    let sql = format!(
        "SELECT m.id, COALESCE(m.sender_peer_id, u.username, '') AS sender,
                CASE WHEN m.msg_type IN ({}, {}) THEN m.text_content ELSE NULL END AS text,
                m.is_encrypted, m.timestamp,
                m.msg_type, m.media_path, m.media_duration
          FROM messages m
          LEFT JOIN users u ON u.id = m.sender_user_id
          WHERE m.conversation_id = ?1
          ORDER BY m.timestamp DESC
          LIMIT ?2 OFFSET ?3",
        MSG_TYPE_TEXT, MSG_TYPE_FILE
    );
    let rows: Vec<(
        i64,
        String,
        Option<String>,
        bool,
        i64,
        i64,
        Option<String>,
        Option<i64>,
    )> = sqlx::query_as(&sql)
        .bind(conversation_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .map(
            |(id, sender, text, sealed, t, msg_type, media_path, media_duration)| {
                let (kind, path, dur) = match msg_type {
                    MSG_TYPE_IMAGE => (MediaKind::Image, media_path, None),
                    MSG_TYPE_FILE => (MediaKind::File, media_path, None),
                    MSG_TYPE_VOICE => (
                        MediaKind::Voice,
                        media_path,
                        media_duration.map(|d| d as u64),
                    ),
                    _ => (MediaKind::None, None, None),
                };
                MsgRow {
                    id,
                    chat_id: chat_id.to_string(),
                    sender,
                    text: text.unwrap_or_default(),
                    sealed,
                    t: t as u64,
                    mine: false,
                    media_kind: kind,
                    media_path: path,
                    media_duration_ms: dur,
                }
            },
        )
        .collect())
}

/// Messages newer than `after_timestamp` (exclusive), ordered ascending.
pub async fn load_since(
    pool: &Pool,
    conversation_id: i64,
    after_timestamp: i64,
    limit: u32,
) -> anyhow::Result<Vec<Message>> {
    let rows = sqlx::query_as::<_, Message>(
        "SELECT * FROM messages
         WHERE conversation_id = ?1 AND timestamp > ?2
         ORDER BY timestamp ASC
         LIMIT ?3",
    )
    .bind(conversation_id)
    .bind(after_timestamp)
    .bind(limit as i64)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Legacy shim: count messages for a string chat id.
pub async fn count(pool: &Pool, chat_id: &str) -> anyhow::Result<u32> {
    let Some(conversation_id) = conversations::resolve_id(pool, chat_id).await? else {
        return Ok(0);
    };
    let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM messages WHERE conversation_id = ?1")
        .bind(conversation_id)
        .fetch_one(pool)
        .await?;
    Ok(n as u32)
}

pub async fn delete(pool: &Pool, id: i64) -> anyhow::Result<bool> {
    let n = sqlx::query("DELETE FROM messages WHERE id = ?1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(n.rows_affected() > 0)
}

/// Legacy shim: delete messages before a timestamp for a string chat id.
pub async fn delete_before(pool: &Pool, chat_id: &str, before_t: u64) -> anyhow::Result<usize> {
    let Some(conversation_id) = conversations::resolve_id(pool, chat_id).await? else {
        return Ok(0);
    };
    let n = sqlx::query("DELETE FROM messages WHERE conversation_id = ?1 AND timestamp < ?2")
        .bind(conversation_id)
        .bind(before_t as i64)
        .execute(pool)
        .await?;
    Ok(n.rows_affected() as usize)
}

pub async fn set_status(pool: &Pool, id: i64, status: i64) -> anyhow::Result<()> {
    sqlx::query("UPDATE messages SET status = ?2 WHERE id = ?1")
        .bind(id)
        .bind(status)
        .execute(pool)
        .await?;
    Ok(())
}

/// For a single message, return its `msg_type`, `media_path` (the on-disk
/// clip / photo / file), and `text_content`. Used by the background redelivery
/// dispatch to decide which wire channel a queued row needs and to recover the
/// file name (carried in `text_content` for `MSG_TYPE_FILE`). Returns `None`
/// when the row is gone (deleted by the user) — the caller then drops the
/// queue row.
pub async fn redeliver_payload(
    pool: &Pool,
    id: i64,
) -> anyhow::Result<Option<(i64, Option<String>, Option<String>)>> {
    let row: Option<(i64, i64, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT id, msg_type, media_path, text_content FROM messages WHERE id = ?1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(_id, msg_type, media_path, text)| (msg_type, media_path, text)))
}

/// Outbound (`sender_peer_id = me`) message ids in a chat whose delivery is
/// `FAILED` (e.g. a media row that outlived its redelivery deadline). Keyed on
/// the conversation, so the caller can stamp just that chat's rows. Mirrors
/// `queue::all_pending_ids` (which drives the "sending" state) — together the
/// two give the badge its full state space: pending → sending, failed →
/// failed, otherwise → sent.
pub async fn failed_outbound_ids(pool: &Pool, chat_id: &str, me_peer: &str) -> anyhow::Result<Vec<i64>> {
    let Some(conv) = conversations::resolve_id(pool, chat_id).await? else {
        return Ok(Vec::new());
    };
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM messages
         WHERE conversation_id = ?1 AND status = ?2 AND sender_peer_id = ?3",
    )
    .bind(conv)
    .bind(STATUS_FAILED)
    .bind(me_peer)
    .fetch_all(pool)
    .await?;
    Ok(ids)
}

/// Convenience wrapper that forwards to `conversations` for ergonomics.
pub async fn clear_unread_for(pool: &Pool, conversation_id: i64) -> anyhow::Result<()> {
    conversations::clear_unread(pool, conversation_id).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MsgRow as LegacyRow;
    use crate::open_memory;

    #[tokio::test]
    async fn insert_and_page_ordering() {
        let pool = open_memory().await.unwrap();
        let base = now_ms();
        for (i, text) in ["old", "mid", "new"].into_iter().enumerate() {
            insert_row(
                &pool,
                &LegacyRow {
                    id: 0,
                    chat_id: "c".into(),
                    sender: "s".into(),
                    text: text.into(),
                    sealed: false,
                    t: (base + i as i64) as u64,
                    mine: false,
                    media_path: None,
                    media_kind: MediaKind::None,
                    media_duration_ms: None,
                },
            )
            .await
            .unwrap();
        }

        assert_eq!(count(&pool, "c").await.unwrap(), 3);

        let all = load_all(&pool, "c").await.unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].text.as_str(), "new");
        assert_eq!(all[2].text.as_str(), "old");

        let p0 = load_page(&pool, "c", 2, 0).await.unwrap();
        assert_eq!(p0.len(), 2);
        assert_eq!(p0[0].text.as_str(), "new");

        let p1 = load_page(&pool, "c", 2, 2).await.unwrap();
        assert_eq!(p1.len(), 1);

        let removed = delete_before(&pool, "c", (base + 2) as u64).await.unwrap();
        assert_eq!(removed, 2);
        assert_eq!(count(&pool, "c").await.unwrap(), 1);
    }

    #[tokio::test]
    async fn insert_bumps_conversation_unread() {
        let pool = open_memory().await.unwrap();
        insert_row(
            &pool,
            &LegacyRow {
                id: 0,
                chat_id: "dm".into(),
                sender: "a".into(),
                text: "hi".into(),
                sealed: false,
                t: now_ms() as u64,
                mine: false,
                media_path: None,
                media_kind: MediaKind::None,
                media_duration_ms: None,
            },
        )
        .await
        .unwrap();
        let conv_id = conversations::resolve_id(&pool, "dm")
            .await
            .unwrap()
            .unwrap();
        let conv = conversations::get(&pool, conv_id).await.unwrap().unwrap();
        assert_eq!(conv.unread_count, 1);
        assert_eq!(conv.name.as_deref(), Some("dm"));
        conversations::clear_unread(&pool, conv_id).await.unwrap();
        assert_eq!(
            conversations::get(&pool, conv_id)
                .await
                .unwrap()
                .unwrap()
                .unread_count,
            0
        );
    }

    #[tokio::test]
    async fn load_group_conversation_by_name() {
        let pool = open_memory().await.unwrap();
        // A group conversation is stored with type=1 but must still resolve by name.
        crate::conversations::upsert(
            &pool,
            200,
            &crate::conversations::ConversationPatch {
                type_: Some(1),
                name: Some("g".into()),
                avatar_path: None,
            },
        )
        .await
        .unwrap();
        insert(&pool, &NewMessage::text(200, 101, "hi group"))
            .await
            .unwrap();

        let rows = load_all(&pool, "g").await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].text.as_str(), "hi group");
    }

    #[tokio::test]
    async fn ai_conversation_roundtrip() {
        let pool = open_memory().await.unwrap();
        let name = "ai:1234";

        // A fresh conversation is minted on the first user turn.
        insert_ai_turn(&pool, name, false, "hello?").await.unwrap();
        insert_ai_turn(&pool, name, true, "hi there").await.unwrap();

        // Title = first user message.
        assert_eq!(first_user_message(&pool, name).await.unwrap(), "hello?");

        // Turns load back in order, tagged by sender.
        let turns = load_ai_turns(&pool, name).await.unwrap();
        assert_eq!(turns, vec![(false, "hello?".into()), (true, "hi there".into())]);

        // Listed among AI conversations.
        let list = ai_conversations(&pool).await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].0, name);
        assert_eq!(list[0].1, "hello?");
    }

    #[tokio::test]
    async fn search_ai_turns_finds_substrings() {
        let pool = open_memory().await.unwrap();
        insert_ai_turn(&pool, "ai:1", false, "translate this webpage: https://ollama.com/x")
            .await
            .unwrap();
        insert_ai_turn(&pool, "ai:1", true, "The MedGemma 1.5 model card says ...")
            .await
            .unwrap();
        insert_ai_turn(&pool, "ai:2", false, "unrelated: 3D printing tips")
            .await
            .unwrap();

        // Case-insensitive substring hit, tagged by sender.
        let hits = search_ai_turns(&pool, "OLLAMA", 10).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].conv, "ai:1");
        assert!(!hits[0].is_assistant);
        assert!(hits[0].text.contains("ollama.com"));

        // Assistant-side hits are tagged.
        let hits = search_ai_turns(&pool, "medgemma", 10).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].is_assistant);

        // Limit caps the hits; a miss is empty.
        assert_eq!(search_ai_turns(&pool, "e", 1).await.unwrap().len(), 1);
        assert!(search_ai_turns(&pool, "zzz-no-such-text", 10).await.unwrap().is_empty());

        // LIKE metacharacters in the pattern match literally.
        assert!(search_ai_turns(&pool, "%", 10).await.unwrap().is_empty());
        assert!(search_ai_turns(&pool, "1_5", 10).await.unwrap().is_empty());
        // ...but a literal underscore in the text is findable.
        insert_ai_turn(&pool, "ai:3", false, "model card 1_5 notes")
            .await
            .unwrap();
        assert_eq!(search_ai_turns(&pool, "1_5", 10).await.unwrap().len(), 1);
    }
}
