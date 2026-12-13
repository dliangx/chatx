use slint::{Image as SlintImage, Model as _, SharedString};
use std::cell::RefCell;
use std::sync::Arc;

use chatx_core::Client;
use chatx_core::friendq::{FriendQ, FriendQAction};
use chatx_core::group::MemberInfo;
use chatx_core::signal::{DirectoryClient, HttpDirectory};
use chatx_core::store::dm_chat_id;

pub mod data;
use data::ArcBackend;
pub mod ai;
pub mod call;
pub mod call_dispatcher;
pub mod chat;
pub mod image;
pub mod models;
pub mod moment;
pub mod process;
pub mod record;
pub mod time;
pub mod trans;
pub mod tts_proc;
pub mod voice_loop;
use image::{
    ChatMsg, Image, RenderedMsg, Side, load_avatar_path_capped, load_image_cached, make_avatar,
    make_avatar_cached, make_preview_image, qr_image, render_msg, to_message_data,
};
pub mod doc_viewer;
pub mod drag_drop;
pub mod pdfrs;
pub mod xhost;
// Desktop-only Office viewer glue re-exported so the slint callbacks below keep
// calling it with the familiar short names. On mobile the re-export is a
// no-op for the `doc::`-typed helpers (they are `#[cfg]`'d out of the module).
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use doc_viewer::{doc_page_get, open_doc_page, xl_sheet_get, xl_slint_rows};
use doc_viewer::{doc_pages_clear, is_office_ext, xl_sheets_clear};

use process::{group_conn_enter, touch_chat_activity};
use time::{fmt_profile_date, fmt_time, time_label};
use trans::{set_lang as set_time_lang, translate_notify_body};

use camera::Camera;
use screen::Screen;

slint::include_modules!();

type Directory = HttpDirectory;

pub(crate) static CLIENT: std::sync::Mutex<Option<Arc<Client<Directory>>>> =
    std::sync::Mutex::new(None);
static POOL: std::sync::Mutex<Option<Arc<sqlx::SqlitePool>>> = std::sync::Mutex::new(None);
static BACKEND: std::sync::Mutex<Option<ArcBackend>> = std::sync::Mutex::new(None);

thread_local! {
    static RUNTIME: RefCell<Option<Arc<tokio::runtime::Runtime>>> = RefCell::new(None);
    static PUMP_STARTED: std::cell::Cell<bool> = std::cell::Cell::new(false);
    static CAMERA: RefCell<Option<Camera>> = RefCell::new(None);
    static SCREEN: RefCell<Option<Screen>> = RefCell::new(None);
    static DEVICE_APPROVED: std::cell::Cell<bool> = std::cell::Cell::new(false);
}

/// Set once a scanned QR is resolved, so late frames don't re-fire it.
static SCAN_RESOLVED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

// ── AI-assistant conversation (type-2) state ────────────────────────────────
/// The conversation name (`ai:<id>`) currently open in the AI-assistant view.
/// Empty = a fresh, not-yet-persisted conversation. Drives where `ai::send` and
/// the assistant done-hook persist their turns.
static AI_CONV: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// The currently-open AI conversation's name, or `""` for a fresh one.
fn ai_conv_name() -> String {
    AI_CONV.lock().unwrap().clone()
}

/// A weak UI handle, kept so background threads (the voice loop) can persist AI
/// turns on the UI thread without owning a strong reference.
static AI_WEAK_UI: std::sync::Mutex<Option<slint::Weak<MainWindow>>> =
    std::sync::Mutex::new(None);

/// Persist a user (transcript) turn for the voice loop: mint the conversation
/// on first use and save the user line. Called from the voice loop thread; hops
/// to the UI thread to use the pool/runtime. No-op if no UI is available.
pub fn persist_voice_user_turn(text: String) {
    let Some(weak) = AI_WEAK_UI.lock().unwrap().clone() else {
        return;
    };
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            let _ = ui; // ensures the weak is valid on the UI thread
            persist_ai_turn(&weak, false, text);
        }
    });
}

/// Open an AI conversation in the assistant view: set it as current, load its
/// turns into the actor, and clear the UI so the history renders fresh.
fn open_ai_conv(weak: &slint::Weak<MainWindow>, name: &str) {
    *AI_CONV.lock().unwrap() = name.to_string();
    let conv = name.to_string();
    if conv.is_empty() {
        ai::reset(weak.clone());
        return;
    }
    let pool = POOL.lock().unwrap().clone();
    let weak2 = weak.clone();
    if let Some(pool) = pool {
        let rt = runtime();
        rt.spawn(async move {
            match sqlite::messages::load_ai_turns(&pool, &conv).await {
                Ok(turns) => {
                    // Rebuild the assistant UI from the loaded history and load
                    // the same turns into the actor so the next turn continues
                    // the conversation.
                    let rows: Vec<AiMessageRow> = turns
                        .iter()
                        .map(|(is_assistant, text)| AiMessageRow {
                            side: if *is_assistant { 1 } else { 0 },
                            pending: false,
                            text: SharedString::from(text.clone()),
                        })
                        .collect();
                    ai::load(turns);
                    let dist = AI_SCROLL_POS
                        .read()
                        .unwrap()
                        .get(&conv)
                        .copied()
                        .unwrap_or(0.0);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak2.upgrade() {
                            let a = ui.global::<AiAssistantState>();
                            a.set_messages(slint::ModelRc::new(slint::VecModel::from(rows)));
                            a.set_error(SharedString::new());
                            a.set_busy(false);
                            // Restore the saved scroll position for this conversation.
                            a.set_scroll_dist(dist);
                            a.set_scroll_token(a.get_scroll_token() + 1);
                        }
                    });
                }
                Err(e) => tracing::warn!("[ai] load conv {conv} failed: {e}"),
            }
        });
    } else {
        ai::reset(weak.clone());
    }
}

/// Persist one AI turn (user or assistant) to the current conversation and
/// refresh the chat list. A fresh conversation is minted on its first user
/// turn so its first exchange is saved too. Runs on the tokio runtime; no-op
/// if there is no current conversation yet.
fn persist_ai_turn(weak: &slint::Weak<MainWindow>, is_assistant: bool, text: String) {
    let name = if is_assistant {
        ai_conv_name()
    } else {
        // Mint the conversation on its first user turn.
        let mut n = AI_CONV.lock().unwrap();
        if n.is_empty() {
            *n = format!("ai:{}", sqlite::new_id());
        }
        n.clone()
    };
    if name.is_empty() {
        return;
    }
    let pool = POOL.lock().unwrap().clone();
    let me = current_me();
    let weak2 = weak.clone();
    let Some(pool) = pool else { return };
    if me.is_empty() {
        return;
    }
    let rt = runtime();
    rt.spawn(async move {
        if let Err(e) = sqlite::messages::insert_ai_turn(&pool, &name, is_assistant, &text).await {
            tracing::warn!("[ai] persist conv {name} failed: {e}");
        }
        // Pull the (possibly new / just-touched) row back into the in-memory
        // chat list so the publish below shows it with the right title/time.
        let backend = {
            let g = BACKEND.lock().unwrap();
            g.clone()
        };
        if let Some(backend) = backend {
            let mut b = backend.read().await.clone();
            let _ = data::refresh_chat_row(&pool, &me, &mut b, &name).await;
            *backend.write().await = b;
        }
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak2.upgrade() {
                let state = ui.global::<AppState>();
                if let Some(backend) = BACKEND.lock().unwrap().clone() {
                    publish_to_views(&state, backend);
                }
            }
        });
    });
}

/// New AI conversation. Each completed turn auto-persists to the current conv
/// (user at send, assistant at done), so the current one is already in history
/// — here we just start a fresh conv and clear the actor + UI.
fn new_ai_conv(weak: &slint::Weak<MainWindow>) {
    *AI_CONV.lock().unwrap() = String::new();
    ai::reset(weak.clone());
}

/// Register the assistant-turn completion hook: persist the assistant turn to
/// the current conversation, then refresh the chat list so the row's position
/// and preview update.
fn install_ai_done_hook(weak: slint::Weak<MainWindow>) {
    ai::set_done_hook(move |assistant_text: String| {
        if assistant_text.is_empty() {
            return;
        }
        persist_ai_turn(&weak, true, assistant_text);
    });
}

/// Ordered on-disk photo paths selected for the share / publish draft.
/// The UI thumbnails (`MomentState.media`) are kept in sync from this list:
/// `add` / `remove` / `publish` all read & mutate it, then republish the
/// `[image]` model. The single source of truth so `publish` can build the
/// `media_urls` JSON array to persist.
static MOMENT_MEDIA: std::sync::LazyLock<std::sync::Mutex<Vec<String>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(Vec::new()));

fn device_is_approved() -> bool {
    DEVICE_APPROVED.with(|c| c.get())
}

static CHAT_SCROLL_POS: std::sync::LazyLock<
    std::sync::RwLock<std::collections::HashMap<i32, f32>>,
> = std::sync::LazyLock::new(|| std::sync::RwLock::new(std::collections::HashMap::new()));

/// AI-assistant list scroll position (distance from the bottom, px), keyed by
/// the conversation name. Restored on `open_ai_conv` so re-entering a
/// conversation lands where the user left off.
static AI_SCROLL_POS: std::sync::LazyLock<
    std::sync::RwLock<std::collections::HashMap<String, f32>>,
> = std::sync::LazyLock::new(|| std::sync::RwLock::new(std::collections::HashMap::new()));

static CURRENT_ME: std::sync::LazyLock<std::sync::RwLock<String>> =
    std::sync::LazyLock::new(|| std::sync::RwLock::new(String::new()));

fn set_current_me(user_id: &str) {
    *CURRENT_ME.write().unwrap() = user_id.to_string();
}

fn current_me() -> String {
    CURRENT_ME.read().unwrap().clone()
}

async fn load_persisted_theme() -> Option<ThemeMode> {
    let base = chatx_core::identity::DeviceIdentity::home_dir();
    let profile = profile().trim().to_lowercase();
    let dir = if profile.is_empty() {
        base.clone()
    } else {
        base.join(profile)
    };
    let path = dir.join("messages.db");
    if !path.exists() {
        return None;
    }
    let url = format!("sqlite:{}?mode=ro", path.display());
    let Ok(pool) = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
    else {
        return None;
    };
    let v = sqlite::settings::get(&pool, "theme").await.ok().flatten()?;
    theme_mode_from_db(&v)
}

fn theme_mode_from_db(raw: &str) -> Option<ThemeMode> {
    match raw {
        "light" => Some(ThemeMode::Light),
        "dark" => Some(ThemeMode::Dark),
        "system" => Some(ThemeMode::System),
        _ => None,
    }
}
fn theme_mode_to_db(mode: &ThemeMode) -> String {
    match mode {
        ThemeMode::Light => "light".to_string(),
        ThemeMode::Dark => "dark".to_string(),
        ThemeMode::System => "system".to_string(),
    }
}

/// Resolve the appearance mode into an effective light/dark choice.
/// `System` folds in the live OS signal (`Theme.system-dark`).
fn effective_dark(mode: ThemeMode, system_dark: bool) -> bool {
    match mode {
        ThemeMode::Light => false,
        ThemeMode::Dark => true,
        ThemeMode::System => system_dark,
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn detect_system_dark(window: &slint::Window) -> bool {
    use slint::winit_030::WinitWindowAccessor as _;
    use slint::winit_030::winit::window::Theme as WTheme;
    window
        .with_winit_window(|winit_window| match winit_window.theme() {
            Some(WTheme::Dark) => true,
            Some(WTheme::Light) => false,
            None => true,
        })
        .unwrap_or(true)
}

#[cfg(target_os = "android")]
fn detect_system_dark(_window: &slint::Window) -> bool {
    // Android: the shell (Java side) can later expose the Activity's
    // `Configuration.uiMode` via a tiny JNI static; for now default to light.
    false
}

#[cfg(target_os = "ios")]
fn detect_system_dark(_window: &slint::Window) -> bool {
    // iOS: OS-appearance bridge (UIScene / ObjC shim exposing UIUserInterfaceStyle)
    // lands later; default to light for now.
    false
}

fn apply_theme_mode(ui: &MainWindow, mode: ThemeMode) {
    let system_dark = detect_system_dark(ui.window());
    let dark = effective_dark(mode, system_dark);
    {
        let t = ui.global::<Theme>();
        t.set_mode(mode);
        t.set_system_dark(system_dark);
        t.set_dark(dark);
    }
    let active = ui.global::<AppState>().get_current_chat_peer_key();
    if active >= 0 {
        load_chat_messages(ui.as_weak(), active);
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn refresh_theme_on_change(weak: &slint::Weak<MainWindow>) {
    let Some(ui) = weak.upgrade() else {
        return;
    };
    let theme = ui.global::<Theme>();
    if theme.get_mode() != ThemeMode::System {
        return;
    }
    let now_dark = effective_dark(ThemeMode::System, detect_system_dark(ui.window()));
    if theme.get_dark() == now_dark {
        return;
    }
    apply_theme_mode(&ui, ThemeMode::System);
}

static CURRENT_CHAT: std::sync::LazyLock<std::sync::RwLock<Option<String>>> =
    std::sync::LazyLock::new(|| std::sync::RwLock::new(None));

fn set_current_chat_id(chat_id: &str) {
    *CURRENT_CHAT.write().unwrap() = Some(chat_id.to_string());
}

// ── Chat auto-translation (header "translate" button) ──────────────────────
//
// When the user flips the header translate button on, every incoming
// (non-self) text row whose language differs from the app's language is
// translated by the local AI and shown under the original. Own rows and rows
// already in the app's language are left untouched.
//
// Translations are cached by `(chat_id, message_id, target_lang)` so reopening
// a chat or a re-render never re-asks the model.

static TRANSLATION_CACHE: std::sync::LazyLock<
    std::sync::RwLock<std::collections::HashMap<(String, i64, String), Option<String>>>,
> = std::sync::LazyLock::new(|| std::sync::RwLock::new(std::collections::HashMap::new()));

/// True when the app's UI language is one of the bundled codes and `text` is
/// written in that same script — in which case translating would be a no-op.
/// Used to skip the AI call when the incoming text is already in the app's
/// language ("如果语言相同不用动").
fn same_language_as_app(lang: &str, text: &str) -> bool {
    let script = dominant_script(text);
    match lang {
        "en" => matches!(script, Some(Scr::Latin)),
        "zh_CN" => matches!(script, Some(Scr::Han)),
        "ja" => matches!(script, Some(Scr::Kana) | Some(Scr::Han)),
        "ar" => matches!(script, Some(Scr::Arabic)),
        "ru" => matches!(script, Some(Scr::Cyrillic)),
        "de" | "es" | "fr" => matches!(script, Some(Scr::Latin)),
        _ => false,
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Scr {
    Latin,
    Han,
    Kana,
    Arabic,
    Cyrillic,
}

/// Detect the dominant writing system of `text` by Unicode range. Returns
/// `None` when the text is empty or has no recognisable letters (numbers,
/// punctuation only) — in which case the caller should attempt translation.
fn dominant_script(text: &str) -> Option<Scr> {
    let mut counts: [u32; 5] = [0; 5];
    for c in text.chars() {
        let cp = c as u32;
        match cp {
            0x0041..=0x005A | 0x0061..=0x007A
            | 0x00C0..=0x024F   // Latin + Latin-1/Supplement + extended
            | 0x1E00..=0x1EFF   // Latin Extended Additional
            => counts[0] += 1,
            0x4E00..=0x9FFF
            | 0x3400..=0x4DBF
            | 0x20000..=0x2A6DF => counts[1] += 1, // CJK Han
            0x3040..=0x30FF
            | 0x31F0..=0x31FF => counts[2] += 1,   // Hiragana + Katakana
            0x0600..=0x06FF
            | 0x0750..=0x077F => counts[3] += 1,   // Arabic
            0x0400..=0x052F => counts[4] += 1,   // Cyrillic
            _ => {}
        }
    }
    let max = counts.iter().copied().max().unwrap_or(0);
    if max == 0 {
        return None;
    }
    match counts.iter().position(|&v| v == max) {
        Some(0) => Some(Scr::Latin),
        Some(1) => Some(Scr::Han),
        Some(2) => Some(Scr::Kana),
        Some(3) => Some(Scr::Arabic),
        Some(4) => Some(Scr::Cyrillic),
        _ => None,
    }
}

/// Read a cached translation entry for `(chat_id, msg_id, target)`. The outer
/// `None` means "not in cache yet" (translate it); `Some(None)` means "we
/// already tried and got nothing usable" (don't retry); `Some(Some(t))` is a
/// ready translation.
fn cached_translation(chat_id: &str, msg_id: i64, target: &str) -> Option<Option<String>> {
    TRANSLATION_CACHE
        .read()
        .unwrap()
        .get(&(chat_id.to_string(), msg_id, target.to_string()))
        .cloned()
}

/// Persist a (possibly empty) translation result into the cache.
fn store_translation(chat_id: &str, msg_id: i64, target: &str, value: Option<String>) {
    TRANSLATION_CACHE
        .write()
        .unwrap()
        .insert((chat_id.to_string(), msg_id, target.to_string()), value);
}
static PROFILE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PROFILE_LATEST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PICKING_AVATAR: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static PICKING_CHAT_IMAGE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// The chat key (from `on_moment_photos_selected`'s view) armed for a chat
/// image send, so the shared picker sink can route the selection back to it.
static CHAT_IMAGE_PICK_KEY: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

static POST_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

static POST_LATEST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) fn runtime() -> Arc<tokio::runtime::Runtime> {
    RUNTIME.with(|slot| {
        if slot.borrow().is_none() {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("tokio runtime init failed");
            *slot.borrow_mut() = Some(Arc::new(rt));
        }
        slot.borrow().as_ref().expect("runtime init").clone()
    })
}

/// Build a `UserProfile` snapshot of the current user from locally-known
/// state (username, nickname, bio, research, E2E public key, and the 40×40
/// avatar read off-disk from the persisted `users.avatar_path`). Returns
/// `Ok(None)` if no profile row exists yet.
async fn my_profile_snapshot(
    client: &Client<Directory>,
) -> anyhow::Result<chatx_core::friendq::UserProfile> {
    use chatx_core::friendq::UserProfile;
    let me = current_me();
    let pool = POOL
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| anyhow::anyhow!("no pool"))?;
    let Some(row) = sqlite::users::get_by_username(&pool, &me).await? else {
        anyhow::bail!("no user row for {me}; run login first")
    };
    let avatar_b64 = row
        .avatar_path
        .clone()
        .filter(|p| !p.is_empty())
        .and_then(|p| image::avatar_to_base64(&p, 40));
    let public_key = client.e2e_public().to_string();
    Ok(UserProfile {
        nickname: row
            .nickname
            .clone()
            .or_else(|| (!me.is_empty()).then(|| me.clone())),
        bio: row.bio.clone(),
        research: row.research.clone(),
        public_key: Some(public_key),
        avatar: avatar_b64,
    })
}

/// Publish our profile to the signaling server. Best-effort; offline or
/// non-supporting directories are warned but not treated as fatal.
pub(crate) fn publish_profile_now() {
    let Some(client) = CLIENT.lock().unwrap().clone() else {
        return;
    };
    let user_id = client.user_id().to_string();
    runtime().spawn(async move {
        match my_profile_snapshot(&client).await {
            Ok(profile) => {
                if let Err(e) = client.dir().publish_profile(&user_id, &profile) {
                    tracing::warn!("publish_profile failed: {e}");
                }
            }
            Err(e) => tracing::warn!("build profile snapshot failed: {e}"),
        }
    });
}

/// Handle a server-fanned `profile_update` Notice: refetch the counterparty's
/// profile from the directory, persist it locally (updates the local `users`
/// row's nickname / bio / research / avatar), then refresh the in-memory
/// contact list + DM chat titles + the currently-displayed profile view so the
/// user sees the change without restarting the app.
///
/// No-op when the user is ourselves (our own `save_profile_data` already
/// updated our AppState) or when the counterparty is unknown locally (we
/// have no contact row to refresh).
async fn handle_profile_update(weak: slint::Weak<MainWindow>, username: String) {
    if username.is_empty() {
        return;
    }
    let me = current_me();
    if username == me {
        return;
    }
    let (Some(client), Some(pool), Some(backend)) = (
        CLIENT.lock().unwrap().clone(),
        POOL.lock().unwrap().clone(),
        BACKEND.lock().unwrap().clone(),
    ) else {
        return;
    };
    // Pull the latest profile from the directory.
    let profile = match client.dir().fetch_profile(&username) {
        Ok(Some(p)) => p,
        Ok(None) => {
            tracing::debug!("[profile-update] {username}: no profile on directory; skipping");
            return;
        }
        Err(e) => {
            tracing::warn!("[profile-update] {username}: fetch failed: {e}");
            return;
        }
    };
    if let Err(e) = persist_inbound_profile(&pool, &username, &profile).await {
        tracing::warn!("[profile-update] {username}: persist failed: {e}");
        return;
    }
    // Refresh the in-memory rows that display this user: contacts + DM chats
    // that are titled by this username. The contacts list `name` and DM chat
    // `title` both come from the `users` table join, so rebuilding them from
    // the fresh row picks up the new nickname / avatar.
    let new_name = profile
        .nickname
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| username.to_string());
    let new_avatar_path = match sqlite::users::get_by_username(&pool, &username).await {
        Ok(Some(u)) => u.avatar_path.clone().unwrap_or_default(),
        _ => String::new(),
    };
    // Lock the backend, patch the rows, unlock, then publish. `write().await`
    // (not `blocking_write`): this runs on a tokio worker thread, so blocking
    // the thread to acquire the lock panics ("Cannot block the current thread
    // from within a runtime").
    {
        let mut g = backend.write().await;
        let letter = data::contact_letter(&new_name);
        for c in g.contacts.iter_mut() {
            if c.name == username {
                c.name = new_name.clone();
                c.letter = letter;
                if !new_avatar_path.is_empty() {
                    c.image = new_avatar_path.clone();
                }
            }
        }
        for chat in g.chats.iter_mut() {
            // DM chat ids are `dm:<username>`; refresh title if it still
            // shows the old username (a contact that has renamed).
            if chat.chat_id == format!("dm:{username}") && chat.title == username {
                chat.title = new_name.clone();
                if !new_avatar_path.is_empty() {
                    chat.avatar_path = new_avatar_path.clone();
                }
            }
        }
    }
    // Push to the UI: contacts list + chat list + the currently-displayed
    // profile page (if it is this user's).
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = weak.upgrade() else { return };
        let state = ui.global::<AppState>();
        publish_to_views(&state, backend);
        let ps = ui.global::<ProfileState>();
        if ps.get_username().to_string() == username {
            let avatar_img = load_avatar_path_capped(&new_avatar_path, 40);
            if !new_avatar_path.is_empty() {
                ps.set_avatar(avatar_img);
                ps.set_avatar_path(SharedString::from(new_avatar_path));
            }
            ps.set_nickname(SharedString::from(new_name));
        }
    });
}

/// Handle a server-fanned `group_meta` Notice: refetch the group's
/// `GroupPublic` from the directory, persist the new name + member
/// nicknames locally, then refresh the in-memory chat title + group member
/// list so the change is visible without restarting the app.
async fn handle_group_meta(weak: slint::Weak<MainWindow>, group_id: String) {
    if group_id.is_empty() {
        return;
    }
    let (Some(client), Some(pool), Some(backend)) = (
        CLIENT.lock().unwrap().clone(),
        POOL.lock().unwrap().clone(),
        BACKEND.lock().unwrap().clone(),
    ) else {
        return;
    };
    // Pull the latest GroupPublic (name + nicknames) from the directory.
    let pubinfo = match client.dir().resolve_group(&group_id) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("[group-meta] {group_id}: resolve_group failed: {e}");
            return;
        }
    };
    let name = pubinfo.name.clone();
    let nicknames = pubinfo.nicknames.clone();
    let members = pubinfo.members.clone();
    // Fold the fresh meta into the local in-memory core group (name,
    // nicknames, and any newly-added members), and persist.
    client.apply_group_meta(&group_id, &name, &nicknames, &members);
    // Persist locally.
    if let Some(num) = group_id.strip_prefix("grp-").and_then(|n| n.parse::<i64>().ok()) {
        if !name.is_empty() {
            let me_id = sqlite::users::get_by_username(&pool, &current_me())
                .await
                .ok()
                .flatten()
                .map(|u| u.id)
                .unwrap_or(0);
            let _ = sqlite::groups::create(&pool, num, &name, me_id, None).await;
        }
        for (peer_id, nick) in &nicknames {
            if !peer_id.is_empty() {
                let _ =
                    sqlite::groups::set_member_nickname(&pool, num, peer_id, Some(nick)).await;
            }
        }
        // Mirror the authoritative member set into the local `group_members`
        // table so the member list (and the per-group nickname rows) include
        // freshly-added members. `add_member` upserts on (group_id, peer_id).
        for peer_id in members.keys() {
            if !peer_id.is_empty() {
                let _ =
                    sqlite::groups::add_member(&pool, num, peer_id, sqlite::groups::ROLE_MEMBER)
                        .await;
            }
        }
    }
    // Refresh in-memory UI.
    {
        let mut g = backend.write().await;
        if let Some(key) = g.key_for_chat_id(&group_id) {
            if !name.is_empty() {
                g.set_chat_title(key, &name);
            }
        }
    }
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = weak.upgrade() else { return };
        let state = ui.global::<AppState>();
        publish_to_views(&state, backend.clone());
        // Refresh the group member list (which displays per-member nicknames)
        // if this chat exists in the in-memory list. `GroupState` is a global
        // data store — refreshing it is harmless even when the group's
        // settings page is not currently the active sub-page.
        if let Some(key) = backend.blocking_read().key_for_chat_id(&group_id) {
            refresh_group_members(weak.clone(), key);
        }
    });
}

/// Stable on-disk location for a received contact's 40×40 avatar.
fn received_avatar_dir() -> std::path::PathBuf {
    if let Some(home) = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }) {
        let dir = std::path::PathBuf::from(home)
            .join(".config")
            .join("chatx")
            .join("media")
            .join("avatars");
        let _ = std::fs::create_dir_all(&dir);
        dir
    } else {
        let dir = std::env::temp_dir().join("chatx_avatars");
        let _ = std::fs::create_dir_all(&dir);
        dir
    }
}

/// Persist a profile received over the wire (from the *other* party) into the
/// local `users` row for `username`: writes the base64 avatar to a stable
/// on-disk path and upserts nickname / bio / research / E2E public key /
/// avatar path. Returns the avatar path that was persisted (or `None`).
/// Blank / absent fields are preserved (COALESCE) so a sparse frame never
/// clobbers richer stored data.
async fn persist_inbound_profile(
    pool: &sqlx::SqlitePool,
    username: &str,
    profile: &chatx_core::friendq::UserProfile,
) -> anyhow::Result<Option<String>> {
    let avatar_path = match profile.avatar.as_deref().filter(|a| !a.is_empty()) {
        Some(b64) => {
            use base64::Engine as _;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| anyhow::anyhow!("bad avatar b64: {e}"))?;
            let file = received_avatar_dir().join(format!("received_{username}.jpg"));
            std::fs::write(&file, bytes)?;
            Some(file.to_string_lossy().to_string())
        }
        None => None,
    };
    let patch = sqlite::users::UserPatch {
        username: Some(username.to_string()),
        nickname: profile.nickname.clone(),
        bio: profile.bio.clone(),
        research: profile.research.clone(),
        public_key: profile.public_key.clone(),
        avatar_path: avatar_path.clone(),
        ..Default::default()
    };
    let id = match sqlite::users::get_by_username(pool, username).await? {
        Some(u) => u.id,
        None => sqlite::new_id(),
    };
    sqlite::users::upsert(pool, id, &patch).await?;
    Ok(avatar_path)
}

fn profile() -> String {
    chatx_core::identity::DeviceIdentity::default_profile()
}

/// The catalog name of the currently-active model, or `""` for the built-in
/// default. Prefers the `CHATX_MODEL` env var's basename; the download manager
/// otherwise records its own selection.
fn selected_model_name() -> String {
    std::env::var("CHATX_MODEL")
        .ok()
        .and_then(|v| {
            std::path::Path::new(&v)
                .file_name()
                .map(|f| f.to_string_lossy().to_string())
                .and_then(|n| n.strip_suffix(".gguf").map(|n| n.to_string()))
        })
        .unwrap_or_default()
}

fn keystore_path(profile: &str) -> std::path::PathBuf {
    chatx_core::identity::DeviceIdentity::keystore_path(profile)
}

fn default_server() -> Arc<Directory> {
    Arc::new(Directory::default_server())
}

fn autologin_path() -> std::path::PathBuf {
    keystore_path(&profile()).with_file_name("autologin")
}

fn clear_user_data() {
    let home = chatx_core::identity::DeviceIdentity::home_dir();
    // Safety: only remove a real, existing, absolute directory (never the
    // filesystem root or cwd).
    if !home.is_absolute() || home.as_os_str().is_empty() {
        return;
    }
    let Some(home_canon) = std::fs::canonicalize(&home).ok() else {
        return;
    };
    if !home_canon.is_absolute() || home_canon == std::path::Path::new("/") {
        return;
    }
    let _ = std::fs::remove_dir_all(&home_canon);
}

fn save_passphrase(_user_id: &str, pass: &str) {
    let Some(ks) = chatx_core::account::Keystore::load(&keystore_path(&profile())).ok() else {
        return;
    };
    let salt = match chatx_core::account::from_b64(&ks.salt) {
        Some(s) => s,
        None => return,
    };
    let key = chatx_core::account::derive_keystore_key(pass, &salt, ks.iterations);
    let mut hex = String::with_capacity(64);
    for b in key {
        hex.push_str(&format!("{b:02x}"));
    }
    let _ = std::fs::write(autologin_path(), hex);
}

/// Returns the cached auto-login unlock key (Option of exactly 32 bytes).
fn load_passphrase(_user_id: &str) -> Option<[u8; 32]> {
    let s = std::fs::read_to_string(autologin_path()).ok()?;
    if s.len() != 64 {
        return None;
    }
    let mut key = [0u8; 32];
    for (i, b) in key.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(key)
}

fn clear_passphrase(_user_id: &str) {
    let _ = std::fs::remove_file(autologin_path());
}

/// Map an internal auth error to a short, user-facing message. The raw error
/// (with paths, function names, keystore details) is still logged.
fn friendly_auth_error(err: &anyhow::Error) -> String {
    let s = err.to_string();
    tracing::warn!("[auth] internal error: {s}");
    let lower = s.to_lowercase();
    if lower.contains("wrong passphrase") || lower.contains("aes-gcm auth failed") {
        return "Wrong password. Please try again.".to_string();
    }
    if lower.contains("not found locally") || lower.contains("no such file") {
        return "No such account on this device. Sign up, or copy the keystore file here."
            .to_string();
    }
    if lower.contains("belongs to") || lower.contains("pick a different profile") {
        return "This account is already bound to another user on this device. \
                Sign in with the original username, or clear this device's ChatX data first."
            .to_string();
    }
    if lower.contains("password must be at least 6 characters") {
        return "Password must be at least 6 characters, using letters, numbers or symbols.".to_string();
    }
    if lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("connect")
        || lower.contains("dial")
        || lower.contains("unreachable")
        || lower.contains("dns")
        || lower.contains("http")
        || lower.contains("server")
        || lower.contains("tls")
        || lower.contains("refused")
        || lower.contains("reset")
    {
        return "Network problem. Check your connection and try again.".to_string();
    }
    if lower.contains("malformed")
        || lower.contains("corrupt")
        || lower.contains("parse")
        || lower.contains("decoding")
    {
        return "Local data is corrupted. Try a new profile.".to_string();
    }
    "Couldn't sign you in. Please try again.".to_string()
}

pub fn run_app() {
    // Install the global tracing subscriber (WARN+ to stderr and
    // ~/.chatx/chatx.log). Idempotent; cheap no-op if already initialised.
    let _ = chatx_core::logging::init_default();

    // Route thread panics into chatx.log. By default a Rust panic prints to
    // stderr and, on a non-main thread, just kills that thread silently — which
    // is why the voice loop would die after one utterance with NOTHING in
    // chatx.log to explain it. The hook captures the panic message + location
    // (and the thread name) and logs it at ERROR, so "only the first sentence
    // works, then everything dies" leaves a trace we can actually read.
    std::panic::set_hook(Box::new(|info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("<unnamed>").to_string();
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "<non-string panic payload>".to_string()
        };
        let loc = match info.location() {
            Some(l) => format!("{}:{}:{}", l.file(), l.line(), l.column()),
            None => "<unknown>".to_string(),
        };
        tracing::error!(
            target: "chatx_panic",
            "PANIC in thread `{name}` at {loc}: {payload}"
        );
    }));

    drag_drop::install();

    #[cfg(any(target_os = "android", target_os = "ios"))]
    install_bridge_sinks();

    let ui = MainWindow::new().expect("window init failed");
    let state = ui.global::<AppState>();
    let weak = ui.as_weak();

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let _tray: Option<AppTray> = {
        if let Ok(tray) = AppTray::new() {
            let w = weak.clone();
            tray.on_restore(move || {
                if let Some(ui) = w.upgrade() {
                    let _ = ui.show();
                }
            });
            tray.on_quit(|| {
                ai::shutdown();
                let _ = slint::quit_event_loop();
            });
            Some(tray)
        } else {
            tracing::warn!("[tray] failed to create system tray icon");
            None
        }
    };

    let _ = slint::select_bundled_translation(&state.get_lang());

    // Restore the persisted appearance preference before the login block
    // runs. `apply_result` (called from the login flow below) is too late —
    // the auth screen is already visible by then. Reading is async so we
    // spawn a task; the UI change hops onto the event-loop thread via
    // `invoke_from_event_loop`. Defaults to "system" (match the OS) when
    // nothing is stored yet.
    {
        let w2 = weak.clone();
        runtime().spawn(async move {
            let mode = load_persisted_theme().await.unwrap_or(ThemeMode::System);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = w2.upgrade() {
                    apply_theme_mode(&ui, mode);
                }
            });
        });
    }

    // Keep the UI tracking the host OS light/dark while the user is in
    // "follow system" mode. Slint does not deliver a change callback for the
    // OS appearance, so poll: sleep off the event loop, then hop on it to run
    // `refresh_theme_on_change` (a no-op unless the effective scheme flipped).
    // Skipped on mobile — no OS-appearance bridge there yet.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let w2 = weak.clone();
        runtime().spawn(async move {
            let mut beat = tokio::time::interval(std::time::Duration::from_secs(1));
            loop {
                beat.tick().await;
                let w3 = w2.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    refresh_theme_on_change(&w3);
                });
            }
        });
    }

    {
        let w2 = weak.clone();
        runtime().spawn(async move {
            let mut beat = tokio::time::interval(std::time::Duration::from_millis(250));
            loop {
                beat.tick().await;
                let paths = drag_drop::take_pending();
                if paths.is_empty() {
                    continue;
                }
                tracing::warn!("[drag-drop] DRAIN {} path(s): {:?}", paths.len(), paths);
                let w3 = w2.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = w3.upgrade() else {
                        tracing::warn!("[drag-drop] window gone, dropping {} file(s)", paths.len());
                        return;
                    };
                    let key = ui.global::<AppState>().get_current_chat_key();
                    if key < 0 {
                        tracing::warn!(
                            "[drag-drop] no chat open, ignoring {} file(s)",
                            paths.len()
                        );
                        return;
                    }
                    for p in paths {
                        let ext = std::path::Path::new(&p)
                            .extension()
                            .and_then(|e| e.to_str())
                            .map(|s| s.to_ascii_lowercase())
                            .unwrap_or_default();
                        const IMAGE_EXTS: &[&str] = &[
                            "png", "jpg", "jpeg", "gif", "webp", "bmp", "heic", "heif", "tiff",
                            "tif", "svg",
                        ];
                        let is_image = IMAGE_EXTS.contains(&ext.as_str());
                        tracing::warn!(
                            "[drag-drop] dispatch {p} as {} (ext={ext:?}) chat-key={key}",
                            if is_image { "image" } else { "file" }
                        );
                        let p2 = p.clone();
                        if is_image {
                            on_chat_image_picked(w3.clone(), key, Some(p2));
                        } else {
                            on_chat_file_picked(w3.clone(), key, Some(p));
                        }
                    }
                });
            }
        });
    }

    state.set_user_id(SharedString::from(""));
    state.set_is_mobile(cfg!(target_os = "android") || cfg!(target_os = "ios"));
    // state.set_is_mobile(true);
    // Drives the platform-correct bottom-tab base height (49pt iOS / 56dp Android).
    state.set_is_ios(cfg!(target_os = "ios"));
    let existing_uid = chatx_core::account::Keystore::load(&keystore_path(&profile()))
        .map(|ks| ks.user_id)
        .ok();
    // No local keystore → nothing to log in with, default to the sign-up mode.
    state.set_auth_register(existing_uid.is_none());
    // A bound account exists → lock the username in sign-in until the user
    // confirms clearing data.
    state.set_auth_uid_locked(existing_uid.is_some());
    if let Some(uid) = existing_uid {
        ui.global::<AppState>()
            .set_auth_message(SharedString::from("please logging in "));
        state.set_user_id(SharedString::from(uid.clone()));

        if let Some(key) = load_passphrase(&uid) {
            ui.set_logged_in(true);
            let profile = profile();
            let dir = default_server();
            let weak = weak.clone();
            let rt = runtime();
            rt.spawn(async move {
                let res = Client::login_key(&profile, &key, uid.clone(), dir).await;
                if res.is_err() {
                    clear_passphrase(&uid);
                }
                let _ = slint::invoke_from_event_loop(move || {
                    apply_result(weak, uid, res);
                });
            });
        }
    }

    {
        let tabs: Vec<TabState> = (0..4)
            .map(|_| TabState {
                sub_history: slint::ModelRc::new(slint::VecModel::from(Vec::<SubPageEntry>::new())),
                sub_top: -1,
            })
            .collect();
        let mut nav = state.get_nav_state();
        nav.tabs = slint::ModelRc::new(slint::VecModel::from(tabs));
        state.set_nav_state(nav);
    }
    {
        let w = weak.clone();
        let w2 = weak.clone();
        state.on_push_sub(move |page, payload| {
            if page == SubPageType::ChatRoom {
                load_chat_messages(w2.clone(), payload);
                // Keep `current-chat-peer-key` in sync so the chat add-menu's
                // Voice / video call and screen share can route through the same
                // ProfileState callbacks the profile page uses.
                let k = chat_key_to_contact_key(payload);
                // Expose the open chat's key + group-ness so the chat header can
                // show the group "settings" icon (groups only).
                let is_group = {
                    let backend = BACKEND.lock().unwrap();
                    backend
                        .as_ref()
                        .and_then(|b| {
                            b.blocking_read()
                                .chats
                                .iter()
                                .find(|r| r.key == payload)
                                .map(|r| r.is_group)
                        })
                        .unwrap_or(false)
                };
                if let Some(ui) = w.upgrade() {
                    let s = ui.global::<AppState>();
                    s.set_current_chat_peer_key(k);
                    s.set_current_chat_key(payload);
                    s.set_current_chat_is_group(is_group);
                    // Seed the input box with this conversation's saved draft (if
                    // any). Must run before Slint creates the ChatInputView, so
                    // its `init` reads the right value.
                    let draft = {
                        let backend = BACKEND.lock().unwrap();
                        backend
                            .as_ref()
                            .and_then(|b| {
                                b.blocking_read()
                                    .chats
                                    .iter()
                                    .find(|r| r.key == payload)
                                    .map(|r| r.draft.clone())
                            })
                            .unwrap_or_default()
                    };
                    s.set_active_draft(SharedString::from(draft));
                    // Seed the header status dot (green/yellow/grey-pulsing/red)
                    // from the live link state of the counterparty.
                    refresh_chat_conn(&ui);
                }
            }
            if page == SubPageType::MyNote {
                refresh_my_notes(w2.clone());
            }
            if let Some(ui) = w.upgrade() {
                let s = ui.global::<AppState>();
                push_sub_history(&s, SubPageEntry { page, payload });
            }
        });
    }
    {
        let w = weak.clone();
        state.on_pop_sub(move || {
            if let Some(ui) = w.upgrade() {
                if let Some(popped) = pop_sub_history(&ui.global::<AppState>()) {
                    release_popped_page(&ui, popped.page);
                }
            }
        });
    }
    {
        let w = weak.clone();
        state.on_clear(move || {
            if let Some(ui) = w.upgrade() {
                clear_sub_history(&ui.global::<AppState>());
            }
        });
    }

    // ── AI assistant (local LLM copilot; actor thread, pumped from a UI Timer) ──
    {
        install_ai_done_hook(weak.clone());
        ui.global::<AiAssistantState>().on_send({
            let w = weak.clone();
            move |text| {
                let t = text.to_string();
                persist_ai_turn(&w, false, t.clone());
                // TTS playback on → read this typed question's reply aloud.
                let tts_on = w
                    .upgrade()
                    .map(|ui| ui.global::<AiAssistantState>().get_tts_on())
                    .unwrap_or(false);
                tracing::warn!(
                    "[ai-send] text={:?} tts_on={tts_on}",
                    t.chars().take(20).collect::<String>()
                );
                if tts_on {
                    // TTS playback on → read this typed question's reply aloud.
                    // The actor streams each completed sentence as the LLM emits
                    // it, so playback starts on sentence 1 (same LLM↔TTS
                    // pipelining as the voice loop) instead of waiting for the
                    // full reply.
                    let rx = ai::send_streaming(&t);
                    crate::voice_loop::speak_reply(rx);
                } else {
                    ai::send(&t);
                }
            }
        });
        ui.global::<AiAssistantState>().on_reset({
            let wr = weak.clone();
            move || ai::reset(wr.clone())
        });
        ui.global::<AiAssistantState>().on_ai_new_chat({
            let wr = weak.clone();
            move || new_ai_conv(&wr)
        });
        ui.global::<AiAssistantState>().on_pump({
            let wp = weak.clone();
            move || ai::pump(wp.clone())
        });
        // ── Voice loop (mic → VAD → STT → LLM → TTS → speaker) ─────────────
        // The mic button toggles continuous listening. The loop runs on its
        // own thread (see `voice_loop`); here we only start/stop it.
        ui.global::<AiAssistantState>().on_voice_start({
            let w = weak.clone();
            move || {
                // ASR model check: no STT model downloaded → notice, don't start.
                if models::selected_stt_dir().is_none() {
                    show_app_notice(w.clone(), "ASR model not downloaded".to_string(), false);
                    if let Some(ui) = w.upgrade() {
                        ui.global::<AiAssistantState>().set_voice_on(false);
                    }
                    return;
                }
                voice_loop::start();
            }
        });
        ui.global::<AiAssistantState>().on_voice_finish({
            move || {
                voice_loop::stop();
                // Immediately silence the AI's spoken reply (the live voice-loop
                // flushes its own stream; the typed-reply player notices this
                // flag on its next check). Without this, the reply keeps
                // playing for as long as it was already queued.
                record::request_stop();
            }
        });
        // ── TTS server process (volume icon: start / stop the separate process) ──
        // `tts_start` blocks up to ~5 s waiting for the server's socket, so it
        // must NOT run on the Slint event-loop thread — do it on a background
        // thread and flip the icon back off if the server fails to come up.
        ui.global::<AiAssistantState>().on_tts_start({
            let w = weak.clone();
            move || {
                let dir = match models::selected_tts_dir() {
                    Some(d) => d,
                    None => {
                        // TTS model check: nothing downloaded → notice + flip
                        // the toggle back off (the view sets it on before this
                        // callback runs).
                        tracing::warn!("[tts] no TTS model selected");
                        show_app_notice(w.clone(), "TTS model not downloaded".to_string(), false);
                        if let Some(ui) = w.upgrade() {
                            ui.global::<AiAssistantState>().set_tts_on(false);
                        }
                        return;
                    }
                };
                let dir_s = dir.to_string_lossy().into_owned();
                let lang = trans::get_lang();
                let w2 = w.clone();
                std::thread::spawn(move || {
                    if let Err(e) = tts_proc::tts_start(&dir_s, &lang) {
                        tracing::warn!("[tts] failed to start server: {e}");
                        // Server didn't come up — flip the icon back off.
                        let _ = slint::invoke_from_event_loop({
                            let w3 = w2.clone();
                            move || {
                                if let Some(ui) = w3.upgrade() {
                                    ui.global::<AiAssistantState>().set_tts_on(false);
                                }
                            }
                        });
                    }
                });
            }
        });
        ui.global::<AiAssistantState>().on_tts_finish({
            move || {
                // Speaker toggle = stop *reading aloud* only. It must NOT stop
                // the mic / live voice loop (that's the mic button's job) — so
                // we do NOT call `voice_loop::stop()` here. Instead:
                //   * `request_stop` silences the typed-reply player;
                //   * `tts_proc::tts_stop` clears `tts_enabled`, which the live
                //     loop's `play_paced` now checks to stop reading (leaving
                //     the mic running);
                //   * `tts_stop` also drops the engines.
                record::request_stop();
                tts_proc::tts_stop();
            }
        });
        // Give the voice loop (a non-UI thread) a weak UI handle to surface the
        // transcribed text + persist the user (transcript) turn.
        voice_loop::set_ui(weak.clone());
        *AI_WEAK_UI.lock().unwrap() = Some(weak.clone());
        ui.global::<AiAssistantState>().on_scroll_save({
            move |dist| {
                let d = dist as f32;
                let name = ai_conv_name();
                if name.is_empty() {
                    return;
                }
                AI_SCROLL_POS.write().unwrap().insert(name, d);
            }
        });
        ui.global::<AppState>()
            .on_selected_text(|text, anchor, cursor| {
                let t = text.as_str();
                let len = t.len();
                let lo = (anchor as usize).min(len);
                let hi = (cursor as usize).min(len);
                let (s, e) = if lo <= hi { (lo, hi) } else { (hi, lo) };
                // `s..e` is always on char boundaries (the offsets come from Slint's
                // byte-offset selection API and are within the string), so indexing is safe.
                t[s..e].to_string().into()
            });
        ui.global::<AiAssistantState>().on_scroll_request({
            let wr = weak.clone();
            move || {
                let name = ai_conv_name();
                let dist = AI_SCROLL_POS
                    .read()
                    .unwrap()
                    .get(&name)
                    .copied()
                    .unwrap_or(0.0);
                if let Some(ui) = wr.upgrade() {
                    let a = ui.global::<AiAssistantState>();
                    a.set_scroll_dist(dist);
                    a.set_scroll_token(a.get_scroll_token() + 1);
                }
            }
        });

        // Voice input (STT/VAD/TTS) — the live voice loop. The Slint mic button
        // drives `on_voice_start` / `on_voice_finish` (bound just below the model
        // handlers); `voice_loop` owns the mic → endpoint → Qwen3-ASR STT →
        // assistant turn → Qwen3-TTS TTS → speaker pipeline on its own thread.
        // Engines are the Candle-backed backends in `crates/voice` (feature
        // `stt`/`tts`/`vad`), with mock fallbacks when no model is downloaded.
    }

    // ── Open an AI-assistant conversation from the chat list ─────────────────
    // `key` is a row's key, or `-1` for the most-recent AI conversation (the
    // pinned top row; falls back to a fresh one when none exists yet). The UI
    // pushes the AiAssistant sub-page itself; this only prepares the actor +
    // current-conversation state.
    {
        let w0 = weak.clone();
        state.on_open_ai_chat(move |key| {
            // LLM model check: no GGUF downloaded → notice (the actor would
            // otherwise fall back to MockBackend silently).
            if models::selected_name_and_path().1.is_none() {
                show_app_notice(w0.clone(), "LLM model not downloaded".to_string(), false);
            }
            let conv: String = {
                let backend = BACKEND.lock().unwrap().clone();
                let Some(backend) = backend else { return };
                let g = backend.blocking_read();
                if key < 0 {
                    // Most recent AI conversation (list is newest-first), or a
                    // fresh one (empty conv) when none has been persisted yet.
                    g.chats
                        .iter()
                        .find(|r| r.conv_type == 2)
                        .and_then(|r| g.chat_id_for(r.key))
                        .map(|s| s.to_string())
                        .unwrap_or_default()
                } else {
                    g.chat_id_for(key)
                        .map(|s| s.to_string())
                        .unwrap_or_default()
                }
            };
            open_ai_conv(&w0, &conv);
        });
    }

    // ── AI-assistant model manager (built-in GGUF catalog + downloads) ──────
    // Register the UI handle so download threads can publish progress back onto
    // the UI thread, then push the initial rows.
    {
        models::set_ui(weak.clone());
        // Restore the persisted model selection so the actor's backend (created
        // lazily on the first turn) loads the real GGUF, not the echo backend.
        models::restore_on_launch();
        // Likewise restore any persisted STT/TTS voice so the voice path uses
        // the real engines instead of the mocks.
        models::voice_restore_on_launch();
        // Restore the "owner voiceprint already enrolled" status line, so the
        // UI reflects the persisted speaker/owner.bin without waiting for the
        // voice loop to start (the loop's build_engines restores the embedding
        // itself). The success TEXT lives in the UI (@tr, translated via the
        // lang/*.po files) — Rust only pushes the "success" status.
        if voice_loop::owner_enrolled() {
            let a = ui.global::<AiAssistantState>();
            a.set_enroll_status(slint::SharedString::new());
            a.set_enroll_status_kind(slint::SharedString::from("success"));
        }
        let a = ui.global::<AiAssistantState>();
        let rows = models::rows();
        let selected = rows.iter().find(|r| r.selected).map(|r| r.name.clone());
        if let Some(name) = selected {
            a.set_selected_model_name(name);
        }
        a.set_models(slint::ModelRc::new(slint::VecModel::from(rows)));
        a.set_stt_models(slint::ModelRc::new(slint::VecModel::from(models::stt_rows())));
        a.set_tts_models(slint::ModelRc::new(slint::VecModel::from(models::tts_rows())));
    }
    {
        ui.global::<AiAssistantState>().on_model_select(|name| {
            let n = name.to_string();
            models::select(&n);
        });
        ui.global::<AiAssistantState>().on_model_download(|name| {
            let n = name.to_string();
            models::download(&n);
        });
        ui.global::<AiAssistantState>().on_model_cancel(|name| {
            let n = name.to_string();
            models::cancel(&n);
        });
        ui.global::<AiAssistantState>().on_model_pause(|name| {
            let n = name.to_string();
            models::pause_toggle(&n);
        });
        // ── STT (speech-to-text) models ──────────────────────────────────────
        ui.global::<AiAssistantState>().on_stt_select(|name| {
            let n = name.to_string();
            models::stt_select(&n);
        });
        ui.global::<AiAssistantState>().on_stt_download(|name| {
            let n = name.to_string();
            models::stt_download(&n);
        });
        ui.global::<AiAssistantState>().on_stt_cancel(|name| {
            let n = name.to_string();
            models::stt_cancel(&n);
        });
        ui.global::<AiAssistantState>().on_stt_pause(|name| {
            let n = name.to_string();
            models::stt_pause(&n);
        });
        // ── TTS (text-to-speech) voices ──────────────────────────────────────
        ui.global::<AiAssistantState>().on_tts_select(|name| {
            let n = name.to_string();
            models::tts_select(&n);
        });
        ui.global::<AiAssistantState>().on_tts_download(|name| {
            let n = name.to_string();
            models::tts_download(&n);
        });
        ui.global::<AiAssistantState>().on_tts_cancel(|name| {
            let n = name.to_string();
            models::tts_cancel(&n);
        });
        ui.global::<AiAssistantState>().on_tts_pause(|name| {
            let n = name.to_string();
            models::tts_pause(&n);
        });
        // ── Speaker enrollment (音色录入) ─────────────────────────────────────
        ui.global::<AiAssistantState>().on_enroll_voice(|| {
            voice_loop::enroll_owner();
        });
    }

    // ── X mini-apps (wasm sandbox; plugins under x/, host in crates/wasmhost) ──
    {
        let w = weak.clone();
        let w2 = weak.clone();
        state.on_open_mini_app(move || {
            let Some(ui) = w.upgrade() else { return };
            if ui.get_logged_in() {
                open_mini_app_page(&ui);
            }
        });
        state.on_pump_mini_app(move || {
            let Some(ui) = w2.upgrade() else { return };
            let Some(inst) = xhost::current() else {
                ui.global::<AppHost>().set_running(false);
                return;
            };
            let ah = ui.global::<AppHost>();
            if inst.settled() {
                // Last chance to pick up a frame committed right before exit.
                if let Some(f) = inst.take_frame() {
                    ah.set_frame(xhost::frame_image(&f));
                }
                if !ah.get_failed() {
                    ah.set_failed(true);
                    ah.set_status(xhost::error_status(&inst));
                }
                return;
            }
            if let Some(f) = inst.take_frame() {
                ah.set_frame(xhost::frame_image(&f));
                if ah.get_status().as_str() == "starting…" {
                    ah.set_status(SharedString::from("x.hello · running"));
                }
            }
        });
        ui.global::<AppHost>().on_touch(move |kind, x, y| {
            xhost::push_touch(kind, x, y);
        });
        let wc = weak.clone();
        ui.global::<AppHost>().on_close(move || {
            // Full teardown: destroy the plugin instance, then hide the overlay.
            let had_instance = xhost::current().is_some();
            xhost::close();
            if had_instance {
                tracing::info!("[x] x.hello: closed from overlay");
            }
            if let Some(ui) = wc.upgrade() {
                clear_global_overlay(&ui);
            }
        });
        let wm = weak.clone();
        ui.global::<AppHost>().on_minimize(move || {
            // Hide the overlay only — the instance keeps running; the
            // "open sandbox app" entry re-shows it without a restart.
            if let Some(ui) = wm.upgrade() {
                clear_global_overlay(&ui);
            }
        });
    }

    // ── Native PDF viewer (crates/pdf, no wasm) — overlay + controls ────────
    {
        let w_open = weak.clone();
        state.on_open_pdf(move || {
            // Install the per-request picker sink, then present it; the sink fires on a background thread, so hop to the UI loop to open the viewer (reads window size/sf).
            let weak_outer = w_open.clone();
            camera::filepick::set_file_sink(move |sel: Option<String>| {
                let Some(path) = sel else {
                    return;
                };
                if !path.to_lowercase().ends_with(".pdf") {
                    // Not a PDF: hand off to the OS so the user can open it
                    // with whatever app they have installed.
                    let _ = camera::reveal::reveal(&path);
                    return;
                }
                let weak = weak_outer.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak.upgrade() else { return };
                    if ui.get_logged_in() {
                        open_pdf_page(&ui, &path);
                    }
                });
            });
            if let Err(e) = camera::filepick::pick_file() {
                tracing::warn!("[pdf] file picker failed to present: {e}");
            }
        });

        {
            let w_pump = weak.clone();
            // Track the last window size forwarded, so a drag-resize pushes one resize per real change (not per 16ms tick).
            let last_size = std::cell::Cell::new((0u32, 0u32));
            state.on_pump_pdf(move || {
                let Some(ui) = w_pump.upgrade() else {
                    return;
                };
                // Forward a real window drag-resize (device px); the viewer re-invalidates its rasters and re-commits next tick.
                let phys = ui.window().size();
                let dw = (phys.width as f32).max(240.0).round() as u32;
                let dh = (phys.height as f32).max(240.0).round() as u32;
                if last_size.get() != (dw, dh) {
                    last_size.set((dw, dh));
                    pdfrs::resize(dw, dh);
                }
                let Some(t) = pdfrs::tick() else {
                    return; // nothing live → keep what is shown
                };
                let ph = ui.global::<PdfHost>();
                match t {
                    pdfrs::Tick::Unchanged => {}
                    pdfrs::Tick::Commit(c) => {
                        // One committed frame replaces the previous one; the old image (and its GPU texture) is released with it.
                        ph.set_frame(c.img);
                        ph.set_page(c.page);
                        ph.set_page_count(c.page_count);
                        ph.set_mode(c.mode);
                    }
                    pdfrs::Tick::Fatal { img, message } => {
                        ph.set_frame(img);
                        ph.set_failed(true);
                        ph.set_running(false);
                        ph.set_status(SharedString::from(message));
                    }
                }
            });
        }

        let touch_weak = weak.clone();
        ui.global::<PdfHost>().on_touch(move |kind, x, y| {
            let dpr_x10 = current_dpr_x10(&touch_weak);
            pdfrs::touch(kind, x, y, dpr_x10);
        });
        let scroll_weak = weak.clone();
        ui.global::<PdfHost>().on_scroll(move |dy| {
            let dpr_x10 = current_dpr_x10(&scroll_weak);
            pdfrs::scroll(dy, dpr_x10);
        });
        ui.global::<PdfHost>().on_set_mode(move |m| {
            pdfrs::set_mode(m);
        });
        let close_weak = weak.clone();
        ui.global::<PdfHost>().on_close(move || {
            // Full teardown: destroy the viewer (parsed doc + render cache), then drop the committed frame the UI holds.
            let had = pdfrs::is_open();
            pdfrs::close();
            if had {
                tracing::info!("[pdf] closed from overlay");
            }
            if let Some(ui) = close_weak.upgrade() {
                let ph = ui.global::<PdfHost>();
                ph.set_minimized(false);
                ph.set_running(false);
                ph.set_failed(false);
                ph.set_status(SharedString::from(""));
                ph.set_page(0);
                ph.set_page_count(0);
                ph.set_mode(1);
                // Release the committed frame texture the global still references.
                ph.set_frame(slint::Image::default());
                clear_global_overlay(&ui);
            }
        });
        let min_weak = weak.clone();
        ui.global::<PdfHost>().on_minimize(move || {
            let Some(ui) = min_weak.upgrade() else { return };
            ui.global::<PdfHost>().set_minimized(true);
        });
        let restore_weak = weak.clone();
        ui.global::<PdfHost>().on_restore(move || {
            // Re-show the overlay; if the instance is somehow gone (only our close tears it down, which also hides the dock), clean up the dock instead of reviving a dead viewer.
            let Some(ui) = restore_weak.upgrade() else {
                return;
            };
            let ph = ui.global::<PdfHost>();
            if !pdfrs::is_open() {
                ph.set_minimized(false);
                clear_global_overlay(&ui);
                tracing::warn!("[pdf] restore: no live viewer — cleaned up dock");
                return;
            }
            ph.set_minimized(false);
            let mut nav = ui.global::<AppState>().get_nav_state();
            nav.global_overlay = GlobalOverlayType::Pdf;
            ui.global::<AppState>().set_nav_state(nav);
            tracing::info!("[pdf] restored from dock");
        });
    }

    // ── Office document viewer (betteroffice: docx/xlsx/pptx) ──────────
    {
        let w_open = weak.clone();
        state.on_open_doc(move || {
            // Mobile: still let the user pick a file with the system picker,
            // then hand the path off to the OS so it can be opened by an
            // external app (the betteroffice renderer is desktop-only).
            // Desktop: open the picked file in the in-app viewer.
            let weak_outer = w_open.clone();
            let mobile = match w_open.upgrade() {
                Some(ui) => ui.global::<AppState>().get_is_mobile(),
                None => return,
            };
            camera::filepick::set_file_sink(move |sel: Option<String>| {
                let Some(path) = sel else { return };
                if !is_office_ext(&path) {
                    tracing::warn!("[doc] ignoring non-Office selection: {path}");
                    return;
                }
                let weak = weak_outer.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak.upgrade() else { return };
                    if !ui.get_logged_in() {
                        return;
                    }
                    if mobile {
                        let _ = camera::reveal::reveal(&path);
                        return;
                    }
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    open_doc_page(&ui, &path);
                });
            });
            if let Err(e) = camera::filepick::pick_file() {
                tracing::warn!("[doc] file picker failed to present: {e}");
            }
        });

        let close_weak = weak.clone();
        ui.global::<DocHost>().on_close_doc(move || {
            tracing::info!("[doc] closed from overlay");
            // Drop the page / sheet caches first (thread-local, event-loop thread).
            doc_pages_clear();
            xl_sheets_clear();
            if let Some(ui) = close_weak.upgrade() {
                let dh = ui.global::<DocHost>();
                dh.set_minimized(false);
                dh.set_running(false);
                dh.set_failed(false);
                dh.set_copied(false);
                dh.set_wheel_busy(false);
                dh.set_status(SharedString::from(""));
                dh.set_title(SharedString::from(""));
                dh.set_format(SharedString::from(""));
                dh.set_frame(slint::Image::default());
                dh.set_page(0);
                dh.set_page_count(0);
                dh.set_mode(0);
                dh.set_sheet_name(SharedString::from(""));
                dh.set_xl_total_w(0);
                dh.set_xl_truncated(false);
                // Release the loaded content the global still references.
                dh.set_blocks(slint::ModelRc::new(slint::VecModel::from(
                    Vec::<DocBlock>::new(),
                )));
                dh.set_xl_rows(slint::ModelRc::new(slint::VecModel::from(
                    Vec::<XlRow>::new(),
                )));
                clear_global_overlay(&ui);
            }
        });
        let min_weak = weak.clone();
        ui.global::<DocHost>().on_minimize_doc(move || {
            let Some(ui) = min_weak.upgrade() else { return };
            ui.global::<DocHost>().set_minimized(true);
        });
        let restore_weak = weak.clone();
        ui.global::<DocHost>().on_restore_doc(move || {
            let Some(ui) = restore_weak.upgrade() else {
                return;
            };
            let dh = ui.global::<DocHost>();
            if !dh.get_running() {
                dh.set_minimized(false);
                clear_global_overlay(&ui);
                tracing::warn!("[doc] restore: nothing loaded — cleaned up dock");
                return;
            }
            dh.set_minimized(false);
            let mut nav = ui.global::<AppState>().get_nav_state();
            nav.global_overlay = GlobalOverlayType::Doc;
            ui.global::<AppState>().set_nav_state(nav);
        });
        let copy_weak = weak.clone();
        ui.global::<DocHost>().on_copy_text(move || {
            // Copy whatever text is currently loaded at click time.
            if let Some(ui) = copy_weak.upgrade() {
                let dh = ui.global::<DocHost>();
                // Sheet mode: tab-separated grid of the current sheet.
                if dh.get_mode() == 2 {
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    {
                        if let Some(sheet) = xl_sheet_get(dh.get_page()) {
                            let lines: Vec<String> = sheet
                                .rows
                                .iter()
                                .map(|r| {
                                    r.cells
                                        .iter()
                                        .map(|c| c.text.clone())
                                        .collect::<Vec<_>>()
                                        .join("\t")
                                })
                                .collect();
                            let text = lines.join("\n");
                            if !text.trim().is_empty() {
                                copy_note_to_clipboard(text);
                            }
                        }
                        return;
                    }
                    // Mobile: the sheet-mode cache is not compiled in; fall
                    // through to the block view below.
                }
                use slint::Model as _;
                let blocks = dh.get_blocks();
                let mut lines: Vec<String> = Vec::new();
                for i in 0..blocks.row_count() {
                    let Some(b) = blocks.row_data(i) else {
                        continue;
                    };
                    if b.kind == 8 {
                        // Table: one line per row, cells tab-separated.
                        for i in 0..b.cells.row_count() {
                            let Some(row) = b.cells.row_data(i) else {
                                continue;
                            };
                            let mut line = String::new();
                            for j in 0..row.row_count() {
                                let Some(cell) = row.row_data(j) else {
                                    continue;
                                };
                                if !line.is_empty() {
                                    line.push('\t');
                                }
                                line.push_str(&cell);
                            }
                            lines.push(line);
                        }
                    } else if b.kind == 4 {
                        // Image: its alt text, or a bare caption when it has none.
                        lines.push(if b.text.is_empty() {
                            "[image]".to_string()
                        } else {
                            b.text.to_string()
                        });
                    } else if !b.text.is_empty() {
                        lines.push(b.text.to_string());
                    }
                }
                let text = lines.join("\n");
                if !text.trim().is_empty() {
                    copy_note_to_clipboard(text);
                }
            }
        });
        // Navigation across units of the deck: slides (PNG) or sheets (grid).
        // Both are keyed by `page` in the Slint side, so one callback serves
        // both view modes.
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let page_weak = weak.clone();
        ui.global::<DocHost>().on_page_at(move |idx: i32| {
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            {
                if let Some(ui) = page_weak.upgrade() {
                    let dh = ui.global::<DocHost>();
                    if dh.get_mode() == 2 {
                        // XLSX: swap in the requested sheet's grid.
                        let Some(sheet) = xl_sheet_get(idx) else {
                            return;
                        };
                        dh.set_sheet_name(SharedString::from(sheet.name.clone()));
                        dh.set_xl_rows(xl_slint_rows(&sheet));
                        dh.set_xl_total_w(sheet.total_width);
                        dh.set_xl_truncated(sheet.truncated);
                        dh.set_page(idx);
                    } else {
                        // PPTX: decode the requested slide from the cache.
                        let Some(page) = doc_page_get(idx) else {
                            return;
                        };
                        dh.set_frame(image::image_from_bytes(&page.png, 16384));
                        dh.set_page(idx);
                        dh.set_page_ratio(page.width as f32 / (page.height as f32).max(1.0));
                    }
                }
            }
            let _ = idx;
        });
    }

    {
        let weak = weak.clone();
        ui.global::<AppState>().on_login(move |user_id, pass| {
            let uid = user_id.to_string();
            let pass = pass.to_string();
            let profile = profile();
            let dir = default_server();
            let weak = weak.clone();
            if let Some(ui) = weak.upgrade() {
                let st = ui.global::<AppState>();
                st.set_auth_busy(true);
                st.set_auth_message(SharedString::from("logging in …"));
            }
            let rt = runtime();
            rt.spawn(async move {
                let res = Client::login(&profile, &pass, uid.clone(), dir).await;
                if res.is_ok() {
                    save_passphrase(&uid, &pass);
                }
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.global::<AppState>().set_auth_busy(false);
                    }
                    apply_result(weak, uid, res);
                });
            });
        });
    }

    {
        let weak = weak.clone();
        ui.global::<AppState>().on_register(move |user_id, pass| {
            let uid = user_id.to_string();
            let pass = pass.to_string();
            let profile = profile();
            let dir = default_server();
            let weak = weak.clone();
            if let Some(ui) = weak.upgrade() {
                let st = ui.global::<AppState>();
                st.set_auth_busy(true);
                st.set_auth_message(SharedString::from("register …"));
            }
            let rt = runtime();
            rt.spawn(async move {
                if pass.chars().count() < 6
                    || !pass.chars().all(|c| c.is_ascii_graphic())
                {
                    let res = Err(anyhow::anyhow!(
                        "password must be at least 6 characters of letters, numbers or symbols"
                    ));
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak.upgrade() {
                            ui.global::<AppState>().set_auth_busy(false);
                        }
                        apply_result(weak, uid, res);
                    });
                    return;
                }
                let res = Client::bootstrap(&profile, uid.clone(), &pass, dir).await;
                if res.is_ok() {
                    save_passphrase(&uid, &pass);
                }
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.global::<AppState>().set_auth_busy(false);
                    }
                    apply_result(weak, uid, res);
                });
            });
        });
    }

    {
        let w = weak.clone();
        ui.global::<AppState>().on_clear_user_data(move || {
            clear_user_data();
            if let Some(ui) = w.upgrade() {
                ui.global::<AppState>().set_auth_uid_locked(false);
            }
        });
    }

    {
        let w = weak.clone();
        ui.global::<AppState>().on_tab_changed(move |tab: i32| {
            // Local search results are tab-specific (each box searches its own
            // data), so a stale query/hit list must not survive a tab switch.
            reset_local_search(&w);
            // "Discover" (tab index 2) — kick off the moment sync round.
            if tab == 2 {
                moment::trigger_round(w.clone());
            }
        });
    }

    let w = weak.clone();
    ui.global::<AppState>().on_logout(move || {
        // Stop the previous account's background loops (presence heartbeat,
        // wake long-poll, DM redelivery) before we clear the global. Each
        // `Client` owns its own stop flag + start latches, so this tears down
        // only this account's loops; a next login on a fresh `Client` starts
        // its own.
        if let Some(old) = CLIENT.lock().unwrap().take() {
            old.stop();
        }
        *POOL.lock().unwrap() = None;
        *BACKEND.lock().unwrap() = None;
        set_current_me("");
        PUMP_STARTED.set(false);
        DEVICE_APPROVED.with(|c| c.set(false));
        if let Some(ui) = w.upgrade() {
            let st = ui.global::<AppState>();
            let uid = st.get_user_id().to_string();
            if !uid.is_empty() {
                clear_passphrase(&uid);
            }
            // Reset the auth-screen state so a previous session's status
            // ("logged in:…"/error text) and busy flag don't leak into the
            // fresh sign-in screen after logout. Re-derive the username lock
            // + mode from the keystore, exactly like app start-up: while a
            // local account exists the user must sign in as that user — the
            // only way to switch accounts is Sign up → Delete all data.
            st.set_auth_message(SharedString::new());
            st.set_auth_busy(false);
            {
                let existing_uid =
                    match chatx_core::account::Keystore::load(&keystore_path(&profile()))
                        .map(|ks| ks.user_id)
                        .ok()
                    {
                        Some(u) => Some(u),
                        None => None,
                    };
                match existing_uid {
                    Some(uid) => {
                        st.set_auth_register(false);
                        st.set_auth_uid_locked(true);
                        st.set_user_id(SharedString::from(uid));
                    }
                    None => {
                        st.set_auth_register(true);
                        st.set_auth_uid_locked(false);
                        st.set_user_id(SharedString::new());
                    }
                }
            }
            clear_sub_history(&st);
            st.set_chats(slint::ModelRc::new(slint::VecModel::from(Vec::<
                ConversationRow,
            >::new(
            ))));
            st.set_contacts(slint::ModelRc::new(slint::VecModel::from(
                Vec::<ContactRow>::new(),
            )));
            st.set_contact_letters(slint::ModelRc::new(slint::VecModel::from(
                Vec::<LetterEntry>::new(),
            )));
            st.set_discover(slint::ModelRc::new(slint::VecModel::from(Vec::<
                DiscoverCard,
            >::new(
            ))));
            st.set_my_devices(slint::ModelRc::new(slint::VecModel::from(
                Vec::<MyDevice>::new(),
            )));
            st.set_device_status(1);
            st.set_notice_text(SharedString::new());
            st.set_data_status(SharedString::new());
            reset_local_search(&w);
            let cs = ui.global::<ChatSession>();
            cs.set_messages(slint::ModelRc::new(slint::VecModel::from(
                Vec::<MessageData>::new(),
            )));
            cs.set_send_busy(false);
            ui.set_logged_in(false);
        }
    });

    {
        let weak = weak.clone();
        ui.global::<AppState>().on_toggle_like(move |key| {
            toggle_discover_like(weak.clone(), key);
        });
    }

    {
        let weak = weak.clone();
        ui.global::<AppState>().on_toggle_recommend(move |key| {
            toggle_discover_recommend(weak.clone(), key);
        });
    }

    {
        let weak = weak.clone();
        ui.global::<AppState>().on_discover_load_more(move || {
            discover_load_more(weak.clone());
        });
    }

    {
        let weak_lang = weak.clone();
        ui.global::<AppState>().on_select_language(move |lang| {
            let lang = lang.to_string();
            // Switch the bundled translation, then force every component to
            // re-render so reactive bindings pick up the newly selected catalog.
            if lang.is_empty() || lang == "en" {
                let _ = slint::select_bundled_translation("");
            } else {
                let _ = slint::select_bundled_translation(&lang);
            }
            // Keep the Rust-side "X ago" labels in lock-step with the Slint
            // catalog (the time labels baked into previously-rendered rows stay
            // put until the user re-enters the view; new ones will pick up the
            // new language).
            set_time_lang(&lang);
            slint::update_all_translations();
            // Publish the new language to the UI state so any view that reads
            // `AppState.lang` (e.g. the inline Language Dropdown in Settings)
            // reflects the change.
            if let Some(ui) = weak_lang.upgrade() {
                ui.global::<AppState>()
                    .set_lang(slint::SharedString::from(lang.clone()));
            }
            // Persist for the next launch (read back from the `settings` table on startup).
            let pool = POOL.lock().unwrap().clone();
            if let Some(pool) = pool {
                let lang = lang.clone();
                runtime().spawn(async move {
                    let _ = sqlite::settings::set(&pool, "lang", &lang).await;
                });
            }
        });
    }

    {
        let weak = weak.clone();
        ui.global::<AppState>().on_select_theme(move |mode| {
            if let Some(ui) = weak.upgrade() {
                apply_theme_mode(&ui, mode);
            }
            // Persist the preference for the next launch (read back from the
            // `settings` table on startup, mirroring how `lang` is handled).
            let pool = POOL.lock().unwrap().clone();
            let db = theme_mode_to_db(&mode);
            if let Some(pool) = pool {
                runtime().spawn(async move {
                    let _ = sqlite::settings::set(&pool, "theme", &db).await;
                });
            }
        });
    }

    {
        let weak = weak.clone();
        ui.global::<NoteState>().on_note_saved(move |text| {
            save_my_note(weak.clone(), text.to_string());
        });
    }
    {
        let weak = weak.clone();
        ui.global::<AppState>().on_delete_note(move |id| {
            delete_my_note(weak.clone(), id);
        });
    }
    {
        ui.global::<AppState>().on_copy_note(move |text| {
            copy_note_to_clipboard(text.to_string());
        });
    }
    {
        ui.global::<AppState>().on_open_link(move |url| {
            let u = url.to_string();
            std::thread::spawn(move || {
                if let Err(e) = webbrowser::open(&u) {
                    tracing::warn!("[link] open failed: {e}");
                }
            });
        });
    }
    {
        let weak = weak.clone();
        ui.global::<AppState>().on_delete_contact(move |id| {
            delete_contact(weak.clone(), id);
        });
    }
    {
        let weak = weak.clone();
        ui.global::<AppState>().on_delete_chat(move |id| {
            delete_chat(weak.clone(), id);
        });
    }
    {
        use slint::Model;
        let w = weak.clone();
        ui.global::<AppState>().on_pick_group_member(move |key| {
            if let Some(ui) = w.upgrade() {
                let st = ui.global::<AppState>();
                let m = st.get_group_picked();
                let mut picked: Vec<i32> =
                    (0..m.row_count()).filter_map(|i| m.row_data(i)).collect();
                if !picked.contains(&key) {
                    picked.push(key);
                    st.set_group_picked(slint::ModelRc::new(slint::VecModel::from(picked)));
                }
            }
        });
    }
    {
        use slint::Model;
        let w = weak.clone();
        ui.global::<AppState>().on_unpick_group_member(move |key| {
            if let Some(ui) = w.upgrade() {
                let st = ui.global::<AppState>();
                let m = st.get_group_picked();
                let mut picked: Vec<i32> =
                    (0..m.row_count()).filter_map(|i| m.row_data(i)).collect();
                picked.retain(|k| *k != key);
                st.set_group_picked(slint::ModelRc::new(slint::VecModel::from(picked)));
            }
        });
    }
    {
        use slint::Model;
        let w = weak.clone();
        ui.global::<AppState>().on_create_group(move || {
            if let Some(ui) = w.upgrade() {
                let st = ui.global::<AppState>();
                let m = st.get_group_picked();
                let picked: Vec<i32> = (0..m.row_count()).filter_map(|i| m.row_data(i)).collect();
                if create_group_flow(w.clone(), picked) {
                    st.set_group_picked(slint::ModelRc::new(slint::VecModel::from(
                        Vec::<i32>::new(),
                    )));
                }
            }
        });
    }

    {
        let w = weak.clone();
        ui.global::<AppState>()
            .on_show_qr_code(move |peer: SharedString| {
                let peer = peer.to_string();
                tracing::debug!("[qr] on_show_qr_code: target={peer}");
                if let Some(ui) = w.upgrade() {
                    let st = ui.global::<AppState>();
                    st.set_qr_target_id(SharedString::from(peer.clone()));
                    st.set_qr_image(qr_image(&peer));
                    let mut nav = st.get_nav_state();
                    nav.global_overlay = GlobalOverlayType::QrCode;
                    st.set_nav_state(nav);
                }
            });
    }

    {
        let w = weak.clone();
        ui.global::<AppState>().on_close_qr_code(move || {
            if let Some(ui) = w.upgrade() {
                let st = ui.global::<AppState>();
                let mut nav = st.get_nav_state();
                nav.global_overlay = GlobalOverlayType::None;
                st.set_nav_state(nav);
            }
        });
    }

    {
        let w = weak.clone();
        ui.global::<AppState>().on_open_image_viewer(move || {
            if let Some(ui) = w.upgrade() {
                let st = ui.global::<AppState>();
                let mut nav = st.get_nav_state();
                nav.global_overlay = GlobalOverlayType::ImageViewer;
                st.set_nav_state(nav);
            }
        });
    }

    {
        let w = weak.clone();
        ui.global::<AppState>().on_close_image_viewer(move || {
            if let Some(ui) = w.upgrade() {
                let st = ui.global::<AppState>();
                let mut nav = st.get_nav_state();
                nav.global_overlay = GlobalOverlayType::None;
                st.set_nav_state(nav);
                let ps = ui.global::<PostDetailState>();
                if ps.get_key() < 0 {
                    let empty: Vec<SlintImage> = Vec::new();
                    ps.set_media(slint::ModelRc::new(slint::VecModel::from(empty)));
                }
            }
        });
    }

    {
        let w = weak.clone();
        ui.global::<AppState>().on_search_users(move |q| {
            search_users(w.clone(), q.to_string());
        });
    }
    {
        let w = weak.clone();
        ui.global::<AppState>().on_local_search(move |q| {
            local_search(w.clone(), q.to_string());
        });
    }
    {
        let w = weak.clone();
        ui.global::<AppState>()
            .on_add_contact(move |username, peer_id| {
                add_contact(w.clone(), username.to_string(), peer_id.to_string());
            });
    }

    {
        let w = weak.clone();
        ui.global::<AppState>()
            .on_accept_friend_request(move |key| {
                accept_friend_request(w.clone(), key);
            });
    }
    {
        let w = weak.clone();
        ui.global::<AppState>()
            .on_reject_friend_request(move |key| {
                reject_friend_request(w.clone(), key);
            });
    }

    {
        let w = weak.clone();
        ui.global::<AppState>().on_refresh_devices(move || {
            refresh_devices(w.clone());
        });
    }
    {
        let w = weak.clone();
        ui.global::<AppState>().on_approve_device(move |peer| {
            approve_device(w.clone(), peer.to_string());
        });
    }
    {
        let w = weak.clone();
        ui.global::<AppState>().on_revoke_device(move |peer| {
            revoke_device(w.clone(), peer.to_string());
        });
    }
    {
        let w = weak.clone();
        ui.global::<AppState>().on_reset_device(move |peer| {
            reset_device(w.clone(), peer.to_string());
        });
    }

    {
        let weak = weak.clone();
        ui.global::<ProfileState>().on_request_load(move |key| {
            load_profile_data(weak.clone(), key);
        });
    }
    {
        let weak = weak.clone();
        ui.global::<ProfileState>()
            .on_open_conversation(move |key| {
                tracing::debug!("[chat] on_open_conversation: got key={key}");
                open_conversation_with_contact(weak.clone(), key);
            });
    }

    // Forward flow: chat bubble long-press → "forward" picks a contact.
    {
        let wk = weak.clone();
        let bk = BACKEND.lock().unwrap().clone();
        ui.global::<AppState>().on_forward_text(move |text, key| {
            let body = text.to_string();
            let target_key = key;
            let bk2 = bk.clone();
            if let Some(chat_key) = send_dm_to_contact(wk.clone(), target_key, body) {
                let wk_in = wk.clone();
                // Navigate back to the Chat tab and open the target conversation
                // so the user lands on the chat page they just forwarded to.
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = wk_in.upgrade() else { return };
                    let st = ui.global::<AppState>();
                    {
                        let mut nav = st.get_nav_state();
                        if nav.active_tab != 0 {
                            nav.active_tab = 0;
                            st.set_nav_state(nav);
                        }
                    }
                    if let Some(backend) = bk2 {
                        publish_chat_rows(&st, backend);
                    }
                    load_chat_messages(ui.as_weak(), chat_key);
                    push_sub_history(
                        &st,
                        SubPageEntry {
                            page: SubPageType::ChatRoom,
                            payload: chat_key,
                        },
                    );
                });
            }
        });
    }
    {
        let wk = weak.clone();
        ui.global::<AppState>().on_cancel_forward(move || {
            if let Some(ui) = wk.upgrade() {
                let st = ui.global::<AppState>();
                st.set_forward_target(SharedString::new());
            }
        });
    }
    {
        let wk = weak.clone();
        ui.global::<AppState>().on_save_note(move |text| {
            save_my_note(wk.clone(), text.to_string());
        });
    }
    call::set_weak_window(weak.clone());
    // Observe the *peer's* camera / screen on-off control signals. The media
    // crate fires this hook when it receives a `SignalKind::Cam`/`Screen` on
    // an active call; we flip the matching `has-remote-*` flag so the A/B
    // surfaces + buttons update.
    {
        let wk_outer = weak.clone();
        media::set_video_signal_cb(Some(std::sync::Arc::new(move |kind, on| {
            let wk = wk_outer.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = wk.upgrade() {
                    let cs = ui.global::<CallState>();
                    match kind {
                        media::VKind::Cam => {
                            cs.set_has_remote_cam(on);
                            if !on {
                                cs.set_remote_cam(slint::Image::default());
                            }
                        }
                        media::VKind::Scr => {
                            cs.set_has_remote_scr(on);
                            if !on {
                                cs.set_remote_scr(slint::Image::default());
                            }
                        }
                    }
                }
            });
        })));
    }
    {
        let weak = weak.clone();
        ui.global::<ProfileState>().on_start_audio_call(move |key| {
            begin_voice_call(weak.clone(), key);
        });
    }
    {
        let weak = weak.clone();
        ui.global::<ProfileState>().on_start_video_call(move |key| {
            begin_video_call(weak.clone(), key);
        });
    }
    {
        let weak = weak.clone();
        ui.global::<ProfileState>()
            .on_start_screen_share(move |key| {
                begin_screen_share(weak.clone(), key);
            });
    }
    {
        let weak = weak.clone();
        ui.global::<EditProfileState>()
            .on_request_load_name(move |username| {
                load_edit_profile_by_username(weak.clone(), username.to_string());
            });
    }
    {
        let weak = weak.clone();
        ui.global::<EditProfileState>().on_pick_avatar(move || {
            open_avatar_picker(weak.clone());
        });
    }
    {
        let weak = weak.clone();
        ui.global::<EditProfileState>().on_save_profile(
            move |avatar_path, nickname, bio, research, _extra| {
                save_profile_data(
                    weak.clone(),
                    avatar_path.to_string(),
                    nickname.to_string(),
                    bio.to_string(),
                    research.to_string(),
                );
            },
        );
    }

    // ── Chat settings (group chat ⚙ page) ───────────────────────────────────
    {
        let weak = weak.clone();
        ui.global::<GroupState>().on_request_load(move |key| {
            load_group_settings(weak.clone(), key);
        });
    }
    {
        let weak = weak.clone();
        ui.global::<GroupState>().on_set_pinned(move |key, pinned| {
            set_group_pinned(weak.clone(), key, pinned);
        });
    }
    {
        let weak = weak.clone();
        ui.global::<GroupState>()
            .on_save_group_name(move |key, name| {
                rename_group(weak.clone(), key, name.to_string());
            });
    }
    {
        let weak = weak.clone();
        ui.global::<GroupState>()
            .on_save_my_nickname(move |key, nick| {
                set_group_nickname(weak.clone(), key, nick.to_string());
            });
    }
    {
        let weak = weak.clone();
        ui.global::<GroupState>().on_add_candidate(move |peer| {
            add_group_candidate(weak.clone(), peer.to_string());
        });
    }
    {
        let weak = weak.clone();
        ui.global::<GroupState>().on_refresh_members(move |key| {
            refresh_group_members(weak.clone(), key);
        });
    }
    {
        let weak = weak.clone();
        ui.global::<AppState>().on_add_group_member(move || {
            let key = if let Some(ui) = weak.upgrade() {
                ui.global::<AppState>().get_current_chat_key()
            } else {
                -1
            };
            add_group_member(weak.clone(), key);
        });
    }
    {
        let weak = weak.clone();
        ui.global::<AppState>().on_stop_screen_share(move || {
            end_screen_share(weak.clone());
        });
    }
    {
        let weak = weak.clone();
        ui.global::<CallState>().on_end_call(move || {
            end_voice_call(weak.clone());
        });
    }
    {
        let weak = weak.clone();
        ui.global::<CallState>()
            .on_toggle_mute(move || match weak.upgrade() {
                Some(ui) => {
                    let st = ui.global::<CallState>();
                    let new = !st.get_muted();
                    st.set_muted(new);
                    call::mute_mic(new);
                    if let Some(c) = call::active_call() {
                        c.send_control(media::SignalKind::MuteMic(new));
                    }
                }
                None => {}
            });
    }
    {
        let weak = weak.clone();
        ui.global::<CallState>()
            .on_toggle_audio(move || match weak.upgrade() {
                Some(ui) => {
                    let st = ui.global::<CallState>();
                    let new = !st.get_audio_muted();
                    st.set_audio_muted(new);
                    call::set_remote_mute(new);
                }
                None => {}
            });
    }
    {
        let weak = weak.clone();
        ui.global::<CallState>().on_toggle_cam(move || {
            toggle_my_video(weak.clone(), media::VKind::Cam);
        });
    }
    {
        let weak = weak.clone();
        ui.global::<CallState>().on_toggle_scr(move || {
            toggle_my_video(weak.clone(), media::VKind::Scr);
        });
    }
    {
        let weak = weak.clone();
        ui.global::<CallState>()
            .on_swap_ab(move || match weak.upgrade() {
                Some(ui) => {
                    let st = ui.global::<CallState>();
                    st.set_swapped(!st.get_swapped());
                }
                None => {}
            });
    }
    {
        let weak = weak.clone();
        ui.global::<CallState>()
            .on_toggle_minimize(move || match weak.upgrade() {
                Some(ui) => {
                    let st = ui.global::<CallState>();
                    st.set_minimized(!st.get_minimized());
                }
                None => {}
            });
    }

    // Inbound accept / decline (ringing panel).
    {
        ui.global::<CallState>().on_accept_call(move || {
            call::accept_inbound();
        });
    }
    {
        ui.global::<CallState>().on_decline_call(move || {
            call::decline_inbound();
        });
    }

    {
        let weak = weak.clone();
        ui.global::<ChatSession>()
            .on_message_sent(move |key, body| {
                let b = body.as_str().trim().to_string();
                if b.is_empty() {
                    return;
                }
                // Clear the draft for this conversation (backend + DB + model)
                // before sending, so the empty input persists on re-open.
                clear_chat_draft(weak.clone(), key);
                send_chat_message(weak.clone(), key, b, false);
            });
    }

    {
        ui.global::<ChatSession>()
            .on_draft_changed(move |key, text| {
                let t = text.as_str().to_string();
                save_chat_draft(key, &t);
            });
    }

    {
        ui.global::<ChatSession>()
            .on_update_scroll(move |key, dist| {
                CHAT_SCROLL_POS.write().unwrap().insert(key, dist);
            });
    }

    {
        let weak = weak.clone();
        ui.global::<ChatSession>().on_scroll_request(move |key| {
            let dist = CHAT_SCROLL_POS
                .read()
                .unwrap()
                .get(&key)
                .copied()
                .unwrap_or(0.0);
            if let Some(ui) = weak.upgrade() {
                let cs = ui.global::<ChatSession>();
                cs.set_scroll_dist(dist);
                cs.set_scroll_token(cs.get_scroll_token() + 1);
            }
        });
    }

    {
        let weak = weak.clone();
        // Translate button toggled: re-render the current chat so the
        // auto-translation pass runs (on) or the existing translations are
        // dropped (off).
        ui.global::<ChatSession>().on_translate_toggled(move || {
            let key = {
                let ui = weak.upgrade();
                ui.map(|ui| ui.global::<AppState>().get_current_chat_key())
            };
            if let Some(k) = key {
                if let Some(ui) = weak.upgrade() {
                    load_chat_messages(ui.as_weak(), k);
                }
            }
        });
    }

    {
        let weak = weak.clone();
        let weak_down = weak.clone();
        ui.global::<RecordState>().on_press_down(move |key| {
            press_down(weak_down.clone(), key);
        });
        let weak_up = weak.clone();
        ui.global::<RecordState>().on_press_up(move |key| {
            press_up(weak_up.clone(), key);
        });
    }

    {
        let weak = weak.clone();
        ui.global::<ChatSession>().on_play_voice(move |idx| {
            if let Some(ui) = weak.upgrade() {
                let cs = ui.global::<ChatSession>();
                use slint::Model as _;
                let Some(msg) = cs.get_messages().row_data(idx as usize) else {
                    tracing::debug!("[play] idx {idx} out of range");
                    return;
                };
                let path = msg.voice_path.clone();
                if path.is_empty() {
                    tracing::debug!("[play] idx {idx} has no voice_path");
                    return;
                }
                // Stop any previously-playing row, then start this one.
                record::stop_playback();
                match record::read_voice_clip(path.as_str()) {
                    Ok((bytes, rate, ch)) => match record::play(bytes, rate, ch) {
                        Ok(dur_ms) => {
                            cs.set_playing_idx(idx);
                            // When the clip ends, stop the spinner: clear the
                            // playing row so chat.slint's reset timer runs and the
                            // icon returns to the resting frame.
                            let weak = weak.clone();
                            slint::Timer::single_shot(
                                std::time::Duration::from_millis(dur_ms.max(200).min(600_000)),
                                move || {
                                    let _ = slint::invoke_from_event_loop(move || {
                                        if let Some(ui) = weak.upgrade() {
                                            if (ui.global::<ChatSession>().get_playing_idx()) == idx
                                            {
                                                ui.global::<ChatSession>().set_playing_idx(-1);
                                            }
                                        }
                                    });
                                },
                            );
                        }
                        Err(e) => tracing::warn!("[play] play failed: {e}"),
                    },
                    Err(e) => tracing::warn!("[play] read failed: {e}"),
                }
            }
        });
    }

    {
        let weak = weak.clone();
        ui.global::<ChatSession>().on_stop_play(move || {
            record::request_stop();
            if let Some(ui) = weak.upgrade() {
                ui.global::<ChatSession>().set_playing_idx(-1);
            }
        });
    }

    {
        let weak = weak.clone();
        ui.global::<ChatSession>().on_sent_image(move |key| {
            pick_chat_image(weak.clone(), key);
        });
    }

    {
        let weak = weak.clone();
        ui.global::<ChatSession>().on_open_image(move |idx| {
            open_chat_image_from_index(weak.clone(), idx);
        });
    }

    {
        let weak = weak.clone();
        ui.global::<ChatSession>().on_sent_file(move |key| {
            pick_chat_file(weak.clone(), key);
        });
    }

    {
        let weak = weak.clone();
        ui.global::<ChatSession>().on_open_file(move |idx| {
            open_chat_file_from_index(weak.clone(), idx);
        });
    }

    {
        let weak = weak.clone();
        ui.global::<PostDetailState>().on_request_load(move |key| {
            // Release the previous post's full-resolution images before we go
            // off to load the new one; holding both at once doubles the bitmap
            // memory in a brief window and pins the old buffer past the point
            // the user has moved on.
            if let Some(ui) = weak.upgrade() {
                let empty: Vec<SlintImage> = Vec::new();
                ui.global::<PostDetailState>()
                    .set_media(slint::ModelRc::new(slint::VecModel::from(empty)));
            }
            load_post_detail(weak.clone(), key);
        });
    }

    {
        let weak = weak.clone();
        ui.global::<PostDetailState>().on_toggle_like(move |key| {
            toggle_detail_like(weak.clone(), key);
        });
    }
    {
        let weak = weak.clone();
        ui.global::<PostDetailState>()
            .on_toggle_recommend(move |key| {
                toggle_detail_recommend(weak.clone(), key);
            });
    }
    {
        let weak = weak.clone();
        ui.global::<PostDetailState>()
            .on_add_comment(move |key, body| {
                let b = body.as_str().trim().to_string();
                if b.is_empty() {
                    return;
                }
                add_post_comment(weak.clone(), key, b);
            });
    }
    // ── install the album-photo sink (shared with all picker callbacks) ────
    {
        camera::album::set_photos_sink(move |paths: Vec<String>| {
            if PICKING_CHAT_IMAGE.load(std::sync::atomic::Ordering::SeqCst) {
                PICKING_CHAT_IMAGE.store(false, std::sync::atomic::Ordering::SeqCst);
                let key = CHAT_IMAGE_PICK_KEY.load(std::sync::atomic::Ordering::SeqCst);
                let picked = paths.into_iter().next();
                if let Some(w) = call::weak_window() {
                    on_chat_image_picked(w, key, picked);
                }
            } else {
                on_moment_photos_selected(paths);
            }
        });
    }

    // ── Share-now camera overlay (start / capture / close) ────────────────
    {
        let weak = weak.clone();
        ui.global::<CameraState>().on_start(move || {
            start_camera_capturer(weak.clone());
        });
    }
    {
        let weak = weak.clone();
        ui.global::<CameraState>().on_capture(move || {
            trigger_photo_capture(weak.clone());
        });
    }
    {
        let weak = weak.clone();
        ui.global::<CameraState>().on_close(move || {
            stop_camera_capturer(weak.clone());
        });
    }
    {
        let weak = weak.clone();
        ui.global::<CameraState>().on_finish(move || {
            finish_camera_and_open_publish(weak.clone());
        });
    }

    // ── Publish page (pick / remove / publish) ─────────────────────────────
    {
        let weak = weak.clone();
        ui.global::<MomentState>().on_pick_photos(move || {
            let n = {
                let Some(ui) = weak.upgrade() else { return };
                let m = ui.global::<MomentState>().get_media();
                use slint::Model;
                m.row_count()
            };
            if n >= 9 {
                tracing::debug!("[moment] photo cap reached (9); ignoring pick");
                return;
            }
            if let Err(e) = camera::album::pick_photos(9) {
                tracing::warn!("[moment] pick photos failed: {e}");
                if let Some(ui) = weak.upgrade() {
                    let st = ui.global::<MomentState>();
                    st.set_status(SharedString::from(format!("Failed to pick image: {e}")));
                }
            }
        });
    }
    {
        ui.global::<MomentState>().on_remove_photo(move |i| {
            moment_remove_photo(i as i32);
        });
    }
    {
        let weak = weak.clone();
        ui.global::<MomentState>().on_publish(move || {
            publish_moment(weak.clone());
        });
    }

    {
        let w = weak.clone();
        ui.global::<AppState>().on_scanner_start(move || {
            tracing::debug!("[scan] on_scanner_start → opening camera");
            let Some(ui) = w.upgrade() else {
                return;
            };
            let state = ui.global::<AppState>();
            SCAN_RESOLVED.store(false, std::sync::atomic::Ordering::SeqCst);
            state.set_scan_found(false);
            state.set_scan_preview(slint::Image::default());
            state.set_scan_status(SharedString::from("Camera on. Point it at the QR code…"));
            start_camera_scanner(w.clone(), state);
        });
    }

    {
        let w = weak.clone();
        ui.global::<AppState>().on_scanner_stop(move || {
            CAMERA.with(|slot| {
                if let Some(cam) = slot.borrow_mut().as_mut() {
                    cam.stop();
                }
            });
            call_dispatcher::clear_qr_hook();
            if let Some(ui) = w.upgrade() {
                ui.global::<AppState>().set_scan_status(SharedString::new());
                let st = ui.global::<AppState>();
                st.set_scan_preview(slint::Image::default());
            }
        });
    }

    // P0 debug hook: CHATX_OPEN_X=hello opens the x.hello mini-app on launch
    // (verifies in-app rendering without clicking Me → Settings → "open
    // sandbox app"). Ignored when not logged in (auth screen blocks the UI).
    if let Ok(app_id) = std::env::var("CHATX_OPEN_X") {
        let w = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = w.upgrade() {
                if !ui.get_logged_in() {
                    tracing::info!("[x] CHATX_OPEN_X: skipping — not logged in");
                    return;
                }
                open_mini_app_page(&ui);
                tracing::info!("[x] auto-opened {app_id} (CHATX_OPEN_X)");
            }
        });
    }

    // Debug hook: CHATX_OPEN_PDF=/path opens the native PDF viewer on launch (ignored when not logged in or the path does not exist).
    if let Ok(pdf_path) = std::env::var("CHATX_OPEN_PDF") {
        if !std::path::Path::new(&pdf_path).exists() {
            tracing::warn!("[pdf] CHATX_OPEN_PDF: path missing: {pdf_path}");
        } else {
            let w = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = w.upgrade() {
                    if !ui.get_logged_in() {
                        tracing::info!("[pdf] CHATX_OPEN_PDF: skipping — not logged in");
                        return;
                    }
                    open_pdf_page(&ui, &pdf_path);
                    tracing::info!("[pdf] auto-opened {pdf_path} (CHATX_OPEN_PDF)");
                }
            });
        }
    }

    // Debug hook: CHATX_OPEN_DOC=/path opens the Office-document viewer on launch (ignored when not logged in or the path does not exist).
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if let Ok(doc_path) = std::env::var("CHATX_OPEN_DOC") {
        if !std::path::Path::new(&doc_path).exists() {
            tracing::warn!("[doc] CHATX_OPEN_DOC: path missing: {doc_path}");
        } else {
            let w = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = w.upgrade() {
                    if !ui.get_logged_in() {
                        tracing::info!("[doc] CHATX_OPEN_DOC: skipping — not logged in");
                        return;
                    }
                    open_doc_page(&ui, &doc_path);
                    tracing::info!("[doc] auto-opened {doc_path} (CHATX_OPEN_DOC)");
                }
            });
        }
    }

    ui.run().expect("window run failed");

    ai::shutdown();
    // Drop the shared TTS engine so no orphan engine lingers after the app exits.
    tts_proc::tts_stop();
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub fn android_main(app: slint::android::AndroidApp) {
    slint::android::init(app).unwrap();
    run_app();
}

#[allow(dead_code)]
fn install_bridge_sinks() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static AUDIO_N: AtomicU64 = AtomicU64::new(0);

    bridge::set_audio_consumer(Box::new(move |bytes, rate, ch| {
        let n = AUDIO_N.fetch_add(1, Ordering::Relaxed);
        if n % 100 == 0 {
            tracing::debug!("[bridge] mic #{n} {}B @{}Hz/{}ch", bytes.len(), rate, ch);
        }
        call_dispatcher::on_audio_frame(bytes, rate);
    }));
    bridge::set_screen_consumer(Box::new(move |bytes, w, h, fmt| {
        call_dispatcher::on_screen_frame(bytes.to_vec(), w, h, fmt);
    }));
    bridge::set_camera_consumer(Box::new(move |bytes, w, h, fmt| {
        call_dispatcher::on_camera_frame(bytes, w, h, fmt);
    }));
}

/// Open the x.hello mini-app as a full-screen global overlay (P0 sandbox
/// entry). Canvas = the chat window's logical size; the overlay renders the
/// committed frame full-screen. Re-opening after a minimize is a no-op for
/// the instance and just re-shows the overlay.
fn open_mini_app_page(ui: &MainWindow) {
    let state = ui.global::<AppState>();
    let sf = ui.window().scale_factor().max(1.0);
    let phys = ui.window().size();
    let cw = ((phys.width as f32) / sf).max(240.0).round() as u32;
    let ch = ((phys.height as f32) / sf).max(240.0).round() as u32;
    let dpr_x10 = (sf * 10.0).round() as u32;
    let ah = ui.global::<AppHost>();
    let err = match xhost::open_hello(cw, ch, dpr_x10) {
        Ok(()) => {
            ah.set_failed(false);
            ah.set_running(true);
            None
        }
        Err(msg) => {
            ah.set_failed(true);
            Some(msg)
        }
    };
    match err {
        None => {
            ah.set_frame(slint::Image::default());
            ah.set_status(SharedString::from("starting…"));
        }
        Some(msg) => ah.set_status(SharedString::from(msg)),
    }
    let mut nav = state.get_nav_state();
    nav.global_overlay = GlobalOverlayType::MiniApp;
    state.set_nav_state(nav);
}

/// Hide the global overlay (set to None). Used by the mini-app close/
/// minimize controls.
/// Open the native PDF viewer (crates/pdf, no wasm) as a full-screen overlay on `path`: canvas = window logical size, frame rendered at device px (1:1); re-opening after a minimize just re-shows the overlay.
fn open_pdf_page(ui: &MainWindow, path: &str) {
    let sf = ui.window().scale_factor().max(1.0);
    let phys = ui.window().size();
    let cw = ((phys.width as f32) / sf).max(240.0).round() as u32;
    let ch = ((phys.height as f32) / sf).max(240.0).round() as u32;
    let ph = ui.global::<PdfHost>();
    // Showing a (re-)opened overlay dismisses any leftover dock pill.
    ph.set_minimized(false);
    match pdfrs::open_pdf(path, cw, ch, sf) {
        Ok(()) => {
            ph.set_failed(false);
            ph.set_running(true);
            ph.set_status(SharedString::from("opening…"));
            ph.set_page(0);
            ph.set_page_count(0);
            ph.set_mode(1);
            // Start with no frame; the first pump commit paints it.
            ph.set_frame(slint::Image::default());
        }
        Err(msg) => {
            ph.set_failed(true);
            ph.set_running(false);
            ph.set_status(SharedString::from(msg));
        }
    }
    let mut nav = ui.global::<AppState>().get_nav_state();
    nav.global_overlay = GlobalOverlayType::Pdf;
    ui.global::<AppState>().set_nav_state(nav);
}

// ─── Office document viewer (moved to doc_viewer.rs) ─────────────────────────
// The office-file cache thread-locals, the page/sheet getters, the
// `xl_*` slint-model helpers and `open_doc_page` now live in
// `crate::doc_viewer`. Public API from this crate:
//
// - `doc_viewer::is_office_ext` (all platforms)
// - `doc_viewer::{doc_pages_clear, xl_sheets_clear}` (all platforms, no-op
//   on mobile)
// - `doc_viewer::{open_doc_page, doc_page_get, xl_sheet_get, xl_slint_rows,
//   doc_pages_replace, xl_sheets_replace}`  (desktop only)
//
// Re-exports below keep the short-name call sites intact.

/// Current window dpr as `dpr × 10` (for scaling logical → device px in the PDF input handlers); falls back to 1.0 when the window is gone.
fn current_dpr_x10(weak: &slint::Weak<MainWindow>) -> u32 {
    weak.upgrade()
        .map(|ui| (ui.window().scale_factor().max(1.0) * 10.0).round() as u32)
        .unwrap_or(10)
}

fn clear_global_overlay(ui: &MainWindow) {
    let st = ui.global::<AppState>();
    let mut nav = st.get_nav_state();
    nav.global_overlay = GlobalOverlayType::None;
    st.set_nav_state(nav);
}

fn push_sub_history(app: &AppState, entry: SubPageEntry) {
    let mut nav = app.get_nav_state();
    let active = nav.active_tab as usize;
    use slint::Model;
    let tabs_model = nav.tabs.clone();
    let mut v: Vec<TabState> = (0..tabs_model.row_count())
        .filter_map(|i| tabs_model.row_data(i))
        .collect();
    if active >= v.len() {
        return;
    }
    let tab = v.get_mut(active).unwrap();
    let h = tab.sub_history.clone();
    let keep = if tab.sub_top < 0 {
        0
    } else {
        tab.sub_top as usize + 1
    };
    let mut v2: Vec<SubPageEntry> = (0..h.row_count()).filter_map(|i| h.row_data(i)).collect();
    v2.truncate(keep);
    v2.push(entry);
    tab.sub_history = slint::ModelRc::new(slint::VecModel::from(v2));
    tab.sub_top = tab.sub_history.row_count() as i32 - 1;
    nav.tabs = slint::ModelRc::new(slint::VecModel::from(v));
    app.set_nav_state(nav);
}

/// Pop the top of the current tab's subpage stack. Returns the popped entry
/// (if any) so the caller can release page-scoped resources (loaded images,
/// in-flight drafts, etc.) while still on the UI thread.
fn pop_sub_history(app: &AppState) -> Option<SubPageEntry> {
    let mut nav = app.get_nav_state();
    let active = nav.active_tab as usize;
    use slint::Model;
    let mut v: Vec<TabState> = (0..nav.tabs.row_count())
        .filter_map(|i| nav.tabs.row_data(i))
        .collect();
    if active >= v.len() {
        return None;
    }
    let tab = v.get_mut(active).unwrap();
    let popped = if tab.sub_top >= 0 {
        let h = tab.sub_history.clone();
        (0..h.row_count())
            .filter_map(|i| h.row_data(i))
            .collect::<Vec<_>>()
            .get(tab.sub_top as usize)
            .cloned()
    } else {
        None
    };
    let next_top = tab.sub_top - 1;
    if next_top < 0 {
        tab.sub_history = slint::ModelRc::new(slint::VecModel::from(Vec::<SubPageEntry>::new()));
        tab.sub_top = -1;
    } else {
        tab.sub_top = next_top;
    }
    nav.tabs = slint::ModelRc::new(slint::VecModel::from(v));
    app.set_nav_state(nav);
    popped
}

/// Release page-scoped image buffers + draft state when the given page is
/// popped. Held otherwise, each post's full-resolution bitmaps / moment draft
/// thumbnails would stay alive until the *next* page of the same type is
/// loaded — leaving the memory pinned across tab switches, back navigations,
/// and idle time.
fn release_popped_page(ui: &MainWindow, page: SubPageType) {
    match page {
        SubPageType::DiscoverDetail => {
            let ps = ui.global::<PostDetailState>();
            let empty: Vec<SlintImage> = Vec::new();
            ps.set_media(slint::ModelRc::new(slint::VecModel::from(empty)));
            let empty: Vec<CommentRow> = Vec::new();
            ps.set_comment_list(slint::ModelRc::new(slint::VecModel::from(empty)));
            ps.set_key(-1);
            ps.set_title(SharedString::new());
            ps.set_author(SharedString::new());
            ps.set_liked_by(SharedString::new());
            ps.set_time(SharedString::new());
            ps.set_status(SharedString::new());
        }
        SubPageType::AddMoment => {
            let ms = ui.global::<MomentState>();
            let empty: Vec<SlintImage> = Vec::new();
            ms.set_media(slint::ModelRc::new(slint::VecModel::from(empty)));
            ms.set_title(SharedString::new());
            ms.set_content(SharedString::new());
            ms.set_status(SharedString::new());
            reset_moment_draft();
        }
        SubPageType::EditProfile => {
            let eps = ui.global::<EditProfileState>();
            eps.set_edit_username(SharedString::new());
            eps.set_avatar_picking(false);
            eps.set_avatar_draft_path(SharedString::new());
            eps.set_avatar_draft_image(slint::Image::default());
            eps.set_saving(false);
            eps.set_save_status(SharedString::new());
            eps.set_name_loaded(false);
            eps.set_nickname(SharedString::new());
            eps.set_bio(SharedString::new());
            eps.set_research(SharedString::new());
        }
        _ => {}
    }
}

fn clear_sub_history(app: &AppState) {
    let tabs: Vec<TabState> = (0..4)
        .map(|_| TabState {
            sub_history: slint::ModelRc::new(slint::VecModel::from(Vec::<SubPageEntry>::new())),
            sub_top: -1,
        })
        .collect();
    let mut nav = app.get_nav_state();
    nav.active_tab = 0;
    nav.global_overlay = GlobalOverlayType::None;
    nav.tabs = slint::ModelRc::new(slint::VecModel::from(tabs));
    app.set_nav_state(nav);
}

/// Resolve a scanned QR: stop the camera, close the scan overlay, open the
/// AddContact subpage on the current tab, then run `search_users` so the
/// peer shows up in `add_contact.slint`.
fn on_scan_success(weak: slint::Weak<MainWindow>, text: String) {
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        let st = ui.global::<AppState>();

        st.invoke_scanner_stop();
        st.set_scan_found(false);
        st.set_search_results(slint::ModelRc::new(slint::VecModel::from(vec![])));

        let mut nav = st.get_nav_state();
        nav.global_overlay = GlobalOverlayType::None;
        st.set_nav_state(nav);
        push_sub_history(
            &st,
            SubPageEntry {
                page: SubPageType::AddContact,
                payload: 0,
            },
        );

        search_users_by_peer_id(weak.clone(), text);
    });
}

fn start_camera_scanner(weak: slint::Weak<MainWindow>, state: AppState) {
    CAMERA.with(|slot| {
        if slot.borrow().is_none() {
            *slot.borrow_mut() = Some(Camera::new());
        }
        let mut guard = slot.borrow_mut();
        let cam = guard.as_mut().expect("camera inited");
        if cam.is_running() {
            tracing::warn!("[scan] camera already running, skipping start");
            return;
        }
        tracing::debug!("[scan] calling cam.start() …");
        match cam.start() {
            Ok(_) => {
                tracing::debug!("[scan] cam.start() OK — installing QR sink + preview sink");
                let wsink = weak.clone();
                let wsink2 = weak.clone();
                cam.set_sink(move |text: String| {
                    if SCAN_RESOLVED
                        .compare_exchange(
                            false,
                            true,
                            std::sync::atomic::Ordering::SeqCst,
                            std::sync::atomic::Ordering::SeqCst,
                        )
                        .is_err()
                    {
                        return;
                    }
                    tracing::debug!(
                        "[scan] resolved: \"{}\" — stopping camera + opening add contact",
                        text
                    );
                    on_scan_success(wsink.clone(), text);
                });

                let latest_seen = std::sync::atomic::AtomicU64::new(0);
                call_dispatcher::install_qr_hook(move |bytes, w, h, fmt| {
                    const GATE_MS: u64 = 30;
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    loop {
                        let last = latest_seen.load(std::sync::atomic::Ordering::Relaxed);
                        if now.saturating_sub(last) < GATE_MS {
                            return;
                        }
                        match latest_seen.compare_exchange_weak(
                            last,
                            now,
                            std::sync::atomic::Ordering::Relaxed,
                            std::sync::atomic::Ordering::Relaxed,
                        ) {
                            Ok(_) => break,
                            Err(_) => continue,
                        }
                    }
                    if SCAN_RESOLVED.load(std::sync::atomic::Ordering::SeqCst) {
                        return;
                    }
                    let data = bytes.to_vec();
                    let wk = wsink2.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if SCAN_RESOLVED.load(std::sync::atomic::Ordering::SeqCst) {
                            return;
                        }
                        let Some(ui) = wk.upgrade() else {
                            return;
                        };
                        let st = ui.global::<AppState>();
                        st.set_scan_preview(make_preview_image(&data, w, h, fmt));
                    });
                });
                cam.set_frame_sink(call_dispatcher::on_camera_frame);
            }
            Err(err) => {
                state.set_scan_status(SharedString::from(format!("Failed to start camera: {err}")));
            }
        }
    });
}

fn apply_result(
    weak: slint::Weak<MainWindow>,
    user_id: String,
    res: anyhow::Result<(Client<Directory>, chatx_core::account::Account)>,
) {
    match res {
        Ok((client, _acct)) => {
            let pool = client.store().pool();
            let peer = client.peer_base58().to_string();
            let client = Arc::new(client);
            client.heartbeat();
            // Each Client has per-instance one-shot latches, so re-calling on
            // the same instance is a no-op; a fresh instance (new login)
            // starts its own loops.
            client.start_presence_loop();
            client.start_notify_pump();
            client.start_dm_redeliver();
            client.start_group_key_redeliver();
            client.start_upgrade_loop();
            // Background sweeper: re-derive the chat status dot every 1.5 s so
            // a peer that goes stale without a `Disconnected` event (remote
            // session expiry, failed escalation, etc.) still repaints the dot
            // from red to green / relay / dialing as state settles. Safe to
            // call on every login — OnceLock no-ops after the first call.
            start_conn_dot_sweeper(weak.clone());
            let approved = client
                .status()
                .ok()
                .map(|s| s == chatx_core::account::DeviceStatus::Approved)
                .unwrap_or(false);
            tracing::debug!("[login] device status approved={approved}");
            DEVICE_APPROVED.with(|c| c.set(approved));
            // If another client is already active (e.g. the startup
            // auto-login), stop its background loops first so we don't run two
            // sets of presence/notify/redeliver loops (double heartbeats).
            if let Some(old) = CLIENT.lock().unwrap().take() {
                old.stop();
            }
            *CLIENT.lock().unwrap() = Some(client);
            set_current_me(&user_id);

            start_inbound_pump(weak.clone());

            // Start the moment (post) sync 60s background timer. The timer
            // is OnceLock-guarded so a re-login never double-spawns. It only
            // fires a sync round; if nothing has changed it returns quickly.
            moment::start_timer(weak.clone());

            // Register the React handler (B path): when a friend reacts to a
            // post WE own, the core `serve()` calls this so we (1) re-broadcast
            // to our own friends and (2) refresh the feed views. OnceLock-guarded
            // — first login wins; a re-login reuses the existing handler.
            if !chatx_core::moment::set_react_handler(react_handler(weak.clone())) {
                tracing::debug!("[moment] react handler already registered; reusing");
            }

            // One-time media repair (idempotent): rewrite any post image we
            // pulled from a friend *before* container sniffing — WebP
            // content stored under a `.jpg` name — into a decodable JPEG.
            // Same path, so DB `media_urls` rows stay valid.
            std::thread::spawn(|| {
                let n = camera::posts::repair_stored_formats();
                if n > 0 {
                    tracing::info!("[media] repaired {n} mis-stored WebP post image(s)");
                }
            });

            if let Some(pool) = pool {
                let pool = Arc::new(pool);
                *POOL.lock().unwrap() = Some(pool.clone());
                // Publish our self-reported profile (nickname / bio / research /
                // E2E pk / 40×40 avatar) to the signaling server now that we are
                // logged in. Other users can fetch it via /v1/users/{me}/profile
                // when they receive our add request.
                publish_profile_now();
                // Restore the persisted UI language (stored in the `settings`
                // table) so it takes effect for the whole session, including the
                // auth screen. Reading the DB is async; Slint calls must run on
                // the event-loop thread, so hop onto it via invoke_from_event_loop.
                {
                    let lang_pool = pool.clone();
                    let lang_weak = weak.clone();
                    runtime().spawn(async move {
                        let Some(lang) = sqlite::settings::get(&lang_pool, "lang")
                            .await
                            .ok()
                            .flatten()
                        else {
                            return;
                        };
                        if lang.is_empty() {
                            return;
                        }
                        let lang2 = lang.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            let _ = slint::select_bundled_translation(&lang2);
                            set_time_lang(&lang2);
                            if let Some(ui) = lang_weak.upgrade() {
                                ui.global::<AppState>()
                                    .set_lang(SharedString::from(lang2.clone()));
                            }
                            slint::update_all_translations();
                        });
                    });
                }
                // Restore the persisted appearance preference. Applied on the
                // event-loop thread alongside the Slint global + Rust renderer.
                {
                    let theme_pool = pool.clone();
                    let theme_weak = weak.clone();
                    runtime().spawn(async move {
                        let mode = sqlite::settings::get(&theme_pool, "theme")
                            .await
                            .ok()
                            .flatten()
                            .and_then(|v| theme_mode_from_db(&v))
                            .unwrap_or(ThemeMode::System);
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = theme_weak.upgrade() {
                                apply_theme_mode(&ui, mode);
                            }
                        });
                    });
                }
                let rt = runtime();
                let weak = weak.clone();
                let me = user_id.clone();
                rt.spawn(async move {
                    match data::load(&pool, &me).await {
                        Ok((mut backend, nickname)) => {
                            // Load the friend-request inbox + sent for this device.
                            let me_b58 = peer.clone();
                            let _ = data::load_fr_requests(&pool, &me_b58, &mut backend).await;
                            let backend = Arc::new(tokio::sync::RwLock::new(backend));
                            // Publish the own-user bio + research into AppState so
                            // the Me tab ProfileItem can show them.
                            let own = match sqlite::users::get_by_username(&pool, &me).await {
                                Ok(Some(u)) => (
                                    u.bio.clone().unwrap_or_default(),
                                    u.research.clone().unwrap_or_default(),
                                    u.avatar_path.clone().unwrap_or_default(),
                                ),
                                _ => (String::new(), String::new(), String::new()),
                            };
                            let _ = slint::invoke_from_event_loop(move || {
                                *BACKEND.lock().unwrap() = Some(backend.clone());
                                if let Some(ui) = weak.upgrade() {
                                    let state = ui.global::<AppState>();
                                    state.set_peer_id(SharedString::from(peer.clone()));
                                    state.set_qr_image(qr_image(&peer.clone()));
                                    state.set_nickname(SharedString::from(nickname));
                                    state.set_own_bio(SharedString::from(own.0));
                                    state.set_own_research(SharedString::from(own.1));
                                    state.set_own_avatar(load_avatar_path_capped(&own.2, 56));
                                    state.set_discover_shown(DISCOVER_INITIAL);
                                    publish_to_views(&state, backend);
                                }
                            });
                        }
                        Err(err) => {
                            tracing::warn!("[data] load failed for {me}: {err}");
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak.upgrade() {
                                    ui.global::<AppState>().set_data_status(SharedString::from(
                                        format!("load failed: {err}"),
                                    ));
                                }
                            });
                        }
                    }
                });
            }
        }
        Err(err) => {
            if let Some(ui) = weak.upgrade() {
                ui.global::<AppState>()
                    .set_auth_message(SharedString::from(friendly_auth_error(&err)));
                ui.set_logged_in(false);
            }
            return;
        }
    }

    if let Some(ui) = weak.upgrade() {
        ui.global::<AppState>()
            .set_auth_message(SharedString::from(format!("logged in:{user_id}")));
        ui.global::<AppState>()
            .set_user_id(SharedString::from(user_id));
        ui.set_logged_in(true);
        refresh_devices(ui.as_weak());
    }
}

/// Raise an OS system notification for an inbound DM message.
/// `title` is the sender's username; `body` is a per-type summary:
/// text → the message text, image → "Image", file → "File", voice → "Voice"
/// (translated into the app's current language before being shown).
///
/// Desktop: `notify-rust` (D-Bus / winrt / mac-notification-sys backends).
/// Android: JNI static call into `com.chatx.NativeBridge.notifyMessage`
/// (see `apps/platform/android/java/com/chatx/Notify.java`).
/// iOS: extern "C" call into `chatx_notify_show` (see
/// `apps/platform/ios/Sources/ChatxNotify.m`); degrades to a no-op with a
/// stderr note when the `has-ios-shim` feature is off (host without a real
/// iOS SDK).
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn notify_inbound_message(title: &str, body: &str) {
    let _ = notify_rust::Notification::new()
        .summary(title)
        .body(body)
        .icon("messaging")
        .show();
}

#[cfg(target_os = "android")]
fn notify_inbound_message(title: &str, body: &str) {
    bridge::notify_message(title, body);
}

#[cfg(target_os = "ios")]
fn notify_inbound_message(title: &str, body: &str) {
    bridge::notify_message(title, body);
}

fn start_inbound_pump(weak: slint::Weak<MainWindow>) {
    if PUMP_STARTED.get() {
        return;
    }
    PUMP_STARTED.set(true);
    let weak = weak.clone();
    let rt = runtime();
    rt.spawn(async move {
        // Group messages now arrive LIVE via gossipsub; the server inbox is
        // only the offline catch-up path. So we do NOT poll on a 2s tick.
        // Instead: (1) a one-shot catch-up pull right after we come online
        // (below, before the first `next_event`), and (2) a slow 30s backstop
        // in case an event-triggered pull was missed (e.g. a member's online
        // event raced with our startup). Event-triggered pulls also fire on
        // `Connected` / `GroupPeerSubscribed` (see the event path below).
        let mut server_backstop = tokio::time::interval(std::time::Duration::from_secs(30));
        server_backstop.tick().await;
        // Initial catch-up: pull anything that piled up in the server inbox
        // while this device was offline. Idempotent — the receiver dedups by
        // the sender's stable `client_id`, so any message that ALSO arrives
        // live over gossipsub is dropped as a duplicate.
        {
            let client_opt = CLIENT.lock().unwrap().clone();
            if let Some(client) = client_opt {
                let touched = client.poll_group_server_inbox().await;
                for gid in touched {
                    refresh_inbound_chat(weak.clone(), gid).await;
                }
            }
        }
        loop {
            let client: std::sync::Arc<chatx_core::Client<chatx_core::signal::HttpDirectory>> =
                match CLIENT.lock().unwrap().clone() {
                    Some(c) => c,
                    None => break,
                };
            tokio::select! {
                _ = server_backstop.tick() => {
                    let touched = client.poll_group_server_inbox().await;
                    for gid in touched {
                        refresh_inbound_chat(weak.clone(), gid).await;
                    }
                    continue;
                }
                maybe_evt = client.next_event() => {
                    let Some(evt) = maybe_evt else {
                        break;
                    };
                    // Event-triggered offline catch-up: a group member just
                    // came online (we (re)connected to them, or they joined
                    // our gossipsub topic) — pull any server-inbox messages
                    // they may have sent while we were the offline one.
                    // Idempotent: the receiver dedups by the sender's stable
                    // `client_id`, and the cursor means an empty poll is cheap.
                    if matches!(
                        evt,
                        chatx_core::swarm::ChatEvent::Connected(_)
                            | chatx_core::swarm::ChatEvent::GroupPeerSubscribed { .. }
                    ) {
                        let touched = client.poll_group_server_inbox().await;
                        for gid in touched {
                            refresh_inbound_chat(weak.clone(), gid).await;
                        }
                    }
                    if let chatx_core::swarm::ChatEvent::Webrtc { peer, json, .. } = &evt {
                        let client_arc = client.clone();
                        let peer = *peer;
                        let json = json.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            call::handle_signal_offer(client_arc, peer, &json);
                        });
                        continue;
                    }
                     if let chatx_core::swarm::ChatEvent::Text { peer, req } = &evt {
                         if let Some(text) = req.text.as_deref() {
                             if let Some(q) = FriendQ::decode(text) {
                                 let peer_b58 = peer.to_base58();
                                 handle_inbound_friendq(weak.clone(), &peer_b58, q).await;
                                 continue;
                             }
                         }
                         // Normal text message (not a friend-request): raise a
                         // system notification with the sender name + text.
                         // Only fire when the frame actually carries a text
                         // payload (control frames like group-key exchange
                         // have `text: None` and should not ping the user).
                          if let Some(text) = req.text.as_deref() {
                              let title = client.resolve_peer_username_local(&peer.to_base58()).await;
                             let body = text.trim().to_string();
                             let body = if body.is_empty() {
                                 translate_notify_body("text")
                             } else {
                                 body
                             };
                             notify_inbound_message(&title, &body);
                         }
                     }
                    if let chatx_core::swarm::ChatEvent::Voice {
                        peer,
                        rate,
                        ch,
                        data,
                        duration_ms,
                        client_id,
                    } = &evt
                    {
                        handle_inbound_voice(
                            weak.clone(),
                            &peer.to_base58(),
                            *rate,
                            *ch,
                            data.clone(),
                            *duration_ms,
                            *client_id,
                        )
                        .await;
                        continue;
                    }
                    if let chatx_core::swarm::ChatEvent::Image {
                        peer,
                        data,
                        id,
                        client_id,
                    } = &evt
                    {
                        handle_inbound_image(
                            weak.clone(),
                            &peer.to_base58(),
                            data.clone(),
                            *id,
                            *client_id,
                        )
                        .await;
                        continue;
                    }
                    if let chatx_core::swarm::ChatEvent::File {
                        peer,
                        name,
                        data,
                        client_id,
                    } = &evt
                    {
                        handle_inbound_file(
                            weak.clone(),
                            &peer.to_base58(),
                            name.clone(),
                            data.clone(),
                            *client_id,
                        )
                        .await;
                        continue;
                    }
                    if let chatx_core::swarm::ChatEvent::FriendAction {
                        kind,
                        payload,
                        ..
                    } = &evt
                    {
                        handle_friend_action(weak.clone(), kind, payload.clone()).await;
                        continue;
                    }
                    if let chatx_core::swarm::ChatEvent::ProfileUpdate { user } = &evt {
                        handle_profile_update(weak.clone(), user.clone()).await;
                        continue;
                    }
                    if let chatx_core::swarm::ChatEvent::GroupMetaChanged { group_id } = &evt {
                        handle_group_meta(weak.clone(), group_id.clone()).await;
                        continue;
                    }
                    // A new NAT-traversable address (UPnP-mapped public IP or a
                    // relay-circuit reservation) is now dialable. Re-announce our
                    // endpoint list to the directory immediately so remote peers
                    // can reach us without waiting up to 31s for the periodic
                    // heartbeat. `heartbeat()` does blocking directory HTTP and
                    // `self`/client is the owning `Arc` here; debounce so the
                    // UPnP + relay confirmations that fire together result in one
                    // announce.
                    // Connection-state changes for a DM peer drive the chat
                    // header dot (green/yellow/grey-pulsing/red). Refresh
                    // whenever any peer (re)connects, disconnects, a dial is
                    // in flight ("dialing" → grey + pulsing), or definitively
                    // fails (dot drops back to red or an established bucket).
                    // The `refresh_chat_conn` below is a no-op when the
                    // changed peer is not the current chat.
                    if matches!(
                        evt,
                        chatx_core::swarm::ChatEvent::Connected(_)
                            | chatx_core::swarm::ChatEvent::Disconnected(_)
                            | chatx_core::swarm::ChatEvent::Dialing(_)
                            | chatx_core::swarm::ChatEvent::DialFailed(_)
                    ) {
                        // A DM peer's last live connection just dropped — proactively
                        // re-dial in the background so the pair recovers WITHOUT
                        // one of them having to send a fresh message or await a
                        // server wake. Offloaded to a worker thread, bounded by the
                        // DM dial-backoff, and a no-op when a link is still up or a
                        // dial is already in flight (so it never double-dials the
                        // §A / wake / group tick paths).
                        if let chatx_core::swarm::ChatEvent::Disconnected(peer) = &evt {
                            let b58 = peer.to_base58();
                            client.reconnect_dm_peer(&b58).await;
                        }
                        if let Some(ui) = weak.clone().upgrade() {
                            refresh_chat_conn(&ui);
                        }
                        continue;
                    }
                    if let chatx_core::swarm::ChatEvent::ExternalAddrConfirmed { address } = &evt {
                        tracing::info!(%address, "pump: external addr confirmed — heartbeat now");
                        let rc = client.clone();
                        static HB_BUSY: std::sync::atomic::AtomicBool =
                            std::sync::atomic::AtomicBool::new(false);
                        let _ = tokio::task::spawn_blocking(move || {
                            let _ = HB_BUSY
                                .compare_exchange(
                                    false,
                                    true,
                                    std::sync::atomic::Ordering::Relaxed,
                                    std::sync::atomic::Ordering::Relaxed,
                                );
                            rc.heartbeat();
                            HB_BUSY.store(false, std::sync::atomic::Ordering::Relaxed);
                        });
                        continue;
                    }
                    let touched = client.process_event(evt).await;
                    if let Some(touched) = touched {
                        refresh_inbound_chat(weak.clone(), touched).await;
                    }
                }
            }
        }
    });
}

/// Handle an inbound voice message: write the clip to disk, persist a voice
/// row for the DM with the sender, and refresh the current chat if visible.
async fn handle_inbound_voice(
    weak: slint::Weak<MainWindow>,
    peer_base58: &str,
    rate: u32,
    ch: u32,
    data: Vec<u8>,
    duration_ms: u64,
    client_id: Option<u64>,
) {
    tracing::debug!(
        "[voice] INBOUND from={peer_base58} client_id={client_id:?} bytes={} rate={rate} ch={ch} dur={duration_ms}ms",
        data.len()
    );
    let Some(client) = CLIENT.lock().unwrap().clone() else {
        tracing::warn!("[voice] inbound: no client yet, dropping");
        return;
    };
    let username = client.resolve_peer_username_local(peer_base58).await;
    let chat_id = dm_chat_id(&username);
    // Receiver-side idempotency — same as image / file. Core acks the voice
    // clip on receipt (immediate in-core ack), so a dropped redelivery leaves
    // no sender waiter to resolve.
    if !client.media_inbound_fresh(client_id, peer_base58).await {
        tracing::debug!(
            client_id = ?client_id,
            peer = %peer_base58,
            "[voice] duplicate redelivery dropped"
        );
        return;
    }
    match record::write_voice_clip(rate, ch, &data) {
        Ok(path) => {
            let path_str = path.to_string_lossy().into_owned();
            tracing::debug!(
                "[voice] inbound persisted {} ({} bytes)",
                path.display(),
                data.len()
            );
            client
                .persist_voice(&chat_id, peer_base58, &path_str, duration_ms)
                .await;
            notify_inbound_message(&username, &translate_notify_body("voice"));
            refresh_inbound_chat(weak.clone(), chat_id).await;
        }
        Err(e) => {
            tracing::warn!("[voice] inbound write failed: {e}");
        }
    }
}

/// Handle an inbound photo message: write the bytes to disk, persist an image
/// row for the DM with the sender, and refresh the current chat if visible.
async fn handle_inbound_image(
    weak: slint::Weak<MainWindow>,
    peer_base58: &str,
    data: Vec<u8>,
    id: u64,
    client_id: Option<u64>,
) {
    tracing::debug!(
        "[chat-image] INBOUND from={peer_base58} id={id} client_id={client_id:?} bytes={}",
        data.len()
    );
    let Some(client) = CLIENT.lock().unwrap().clone() else {
        tracing::warn!("[chat-image] inbound: no client yet, dropping");
        return;
    };
    let username = client.resolve_peer_username_local(peer_base58).await;
    let chat_id = dm_chat_id(&username);
    // Receiver-side idempotency. A redelivery of a photo we already stored
    // (the sender re-sent because its ACK was lost/timed out) is a duplicate —
    // dropping it is what stops the "image received twice" bug from surfacing
    // past the in-flight window. We still ack so the resending sender's waiter
    // resolves (badge → sent) rather than timing out.
    if !client.media_inbound_fresh(client_id, peer_base58).await {
        tracing::debug!(
            client_id = ?client_id,
            peer = %peer_base58,
            "[chat-image] duplicate redelivery dropped"
        );
        let _ = client.ack_image(peer_base58, id).await;
        return;
    }
    // `data` is the original image bytes, sent raw over the wire (no
    // lossless-compression envelope — both peers treat a photo as an opaque
    // HD byte blob; see the `chat` module header for the design decision).
    match image::store_image_bytes(&data, None).await {
        Ok(path) => {
            let path_str = path.to_string_lossy().into_owned();
            tracing::debug!(
                "[chat-image] inbound persisted {} ({} bytes)",
                path.display(),
                data.len()
            );
            let _row = client.persist_image(&chat_id, peer_base58, &path_str).await;
            // Durable now: original + preview on disk, row committed. Only now
            // do we tell the sender it is "sent" (its badge flips from
            // sending to sent). A failed write above skips this, so the
            // sender's wait resolves as a timeout, not a false "sent".
            if let Err(e) = client.ack_image(peer_base58, id).await {
                tracing::warn!("[chat-image] ack after persist failed: {e}");
            }
            notify_inbound_message(&username, &translate_notify_body("image"));
            refresh_inbound_chat(weak.clone(), chat_id).await;
        }
        Err(e) => {
            tracing::warn!("[chat-image] inbound write failed: {e}");
        }
    }
}

/// Handle an inbound document file (pdf/docx/xlsx/pptx): write the bytes to `files/` under the sender's basename, persist a `Kind::File` DM row, refresh the chat if visible.
async fn handle_inbound_file(
    weak: slint::Weak<MainWindow>,
    peer_base58: &str,
    name: String,
    data: Vec<u8>,
    client_id: Option<u64>,
) {
    tracing::debug!(
        "[chat-file] INBOUND from={peer_base58} name={name} client_id={client_id:?} bytes={}",
        data.len()
    );
    let Some(client) = CLIENT.lock().unwrap().clone() else {
        tracing::warn!("[chat-file] inbound: no client yet, dropping");
        return;
    };
    let username = client.resolve_peer_username_local(peer_base58).await;
    let chat_id = dm_chat_id(&username);
    // Receiver-side idempotency — same as the image path. Core already acks
    // the file on receipt (immediate in-core ack, unlike image's deferred
    // ack), so a dropped redelivery leaves no sender waiter to resolve.
    if !client.media_inbound_fresh(client_id, peer_base58).await {
        tracing::debug!(
            client_id = ?client_id,
            peer = %peer_base58,
            "[chat-file] duplicate redelivery dropped"
        );
        return;
    }
    match image::store_file_bytes(&name, &data).await {
        Ok(path) => {
            let path_str = path.to_string_lossy().into_owned();
            tracing::debug!(
                "[chat-file] inbound persisted {} ({} bytes)",
                path.display(),
                data.len()
            );
            client
                .persist_file(&chat_id, peer_base58, &name, &path_str)
                .await;
            notify_inbound_message(&username, &translate_notify_body("file"));
            refresh_inbound_chat(weak.clone(), chat_id).await;
        }
        Err(e) => {
            tracing::warn!("[chat-file] inbound write failed: {e}");
        }
    }
}

/// Send a voice message (the already-captured clip) to the peer of `key`.
/// Mirrors `send_chat_message`'s peer resolution / status handling.
fn send_chat_voice(
    weak: slint::Weak<MainWindow>,
    key: i32,
    data: Vec<u8>,
    rate: u32,
    ch: u32,
    duration_ms: u64,
) {
    if !require_approved(weak.clone()) {
        return;
    }
    let client = CLIENT.lock().unwrap().clone();
    let backend = BACKEND.lock().unwrap().clone();
    let (Some(client), Some(backend)) = (client, backend) else {
        return;
    };
    let chat_id = {
        let g = backend.blocking_read();
        g.chat_id_for(key).map(|s| s.to_string())
    };
    let Some(chat_id) = chat_id else {
        tracing::debug!("[voice] no chat_id for key={key}, aborting");
        return;
    };
    let is_group = chat_id.starts_with("grp-");
    if let Some(ui) = weak.upgrade() {
        ui.global::<ChatSession>().set_send_busy(true);
    }
    let row_peer: String = {
        backend
            .blocking_read()
            .chats
            .iter()
            .find(|r| r.key == key)
            .map(|r| r.peer_id.clone())
            .unwrap_or_default()
    };
    let me = client.peer_base58();
    // Fan out to every approved device of the DM peer (see dm_target_devices
    // for the doc). Voice clip is a few hundred KB so blasting it to all of
    // the user's devices is acceptable bandwidth-wise; the first device that
    // acks is enough to flip the bubble to "sent".
    let my_peers: Vec<String> = dm_target_devices(&row_peer);
    let rt = runtime();
    let weak2 = weak.clone();
    let c = client.clone();
    let weak3 = weak.clone();
    rt.spawn(async move {
        // Group path: core seals, broadcasts over gossipsub, and stores the
        // row (including writing the media file) via `send_group_media` +
        // `store_group_outbound`. No DM peer resolution / per-clip file needed.
        if is_group {
            let kind = chatx_core::group::GroupMsgKind::Voice {
                rate,
                ch,
                duration_ms,
            };
            match c.send_group_media(&chat_id, &kind, data).await {
                Ok(()) => {
                    tracing::debug!("[voice] group sent -> {chat_id}");
                    touch_chat_activity(&chat_id);
                    cs_set_send_status(weak3, String::new());
                    load_chat_messages(weak2, key);
                }
                Err(e) => {
                    tracing::warn!("[voice] group send FAILED: {e}");
                    cs_set_send_status(weak3, format!("Send failed: {e}"));
                }
            }
            return;
        }
        let local_path = match record::write_voice_clip(rate, ch, &data) {
            Ok(p) => Some(p.to_string_lossy().into_owned()),
            Err(e) => {
                tracing::warn!("[voice] local write failed: {e}");
                None
            }
        };
        // 2. Optimistic: persist the row NOW (before the wire send) so the
        //    bubble is visible immediately with a "sending" badge, not behind a
        //    spinner. Sender MUST be our own peer id: the UI derives `is_self`
        //    from `sender == me`, and the registry keys badge state by row `t`.
        let Some(local_path) = local_path else {
            cs_set_send_status(weak3, "Could not save that voice clip.".to_string());
            return;
        };
        let row_t = c
            .persist_voice(&chat_id, &me, &local_path, duration_ms)
            .await;
        tracing::debug!(
            "[voice] optimistic persist chat={chat_id} t={row_t} ({} bytes)",
            data.len()
        );
        // Enqueue every target device for passive redelivery (3-day deadline).
        // This makes the offline queue the badge's source of truth ("sending")
        // instantly, and gives the background loop the rows to flush the moment
        // a peer connects in.
        for cand in &my_peers {
            if cand == &me {
                continue;
            }
            if let Err(e) = c.enqueue_media_deadline(row_t, cand, &chat_id).await {
                tracing::warn!("[voice] enqueue failed for {cand}: {e}");
            }
        }
        load_chat_messages(weak2.clone(), key);
        // Attempt live delivery to EVERY approved device (concurrently). A
        // device that is already connected (or dials over) acks and is flushed
        // out of the queue via `media_delivered`; one that can't be reached now
        // stays queued for passive redelivery. No FAILED here either way — the
        // 3-day deadline sweep is the only thing that marks failure.
        let mut any_ok = false;
        let mut handles = Vec::new();
        for cand in &my_peers {
            if cand == &me {
                continue;
            }
            let c = c.clone();
            let cand = cand.clone();
            let data = data.clone();
            handles.push(tokio::spawn(async move {
                // Mark (msg, device) in-flight so the background redelivery
                // loop defers for the full send+ack window — voice has immediate
                // ack so the window is short, but the same guard prevents the
                // loop from re-sending while we have it on the wire.
                c.media_claim(row_t, &cand);
                let r = c
                    .send_voice_cmd(&cand, data, rate, ch, duration_ms, Some(row_t as u64))
                    .await;
                if r.is_ok() {
                    let _ = c.media_delivered(row_t, &cand).await;
                }
                c.media_release(row_t, &cand);
                r
            }));
        }
        for h in handles {
            match h.await {
                Ok(Ok(())) => {
                    any_ok = true;
                }
                Ok(Err(e)) => {
                    tracing::warn!("[voice] device failed: {e}");
                }
                Err(e) => {
                    tracing::warn!("[voice] device task join failed: {e}");
                }
            }
        }
        if any_ok {
            touch_chat_activity(&chat_id);
            load_chat_messages(weak2.clone(), key);
        }
        // First-attempt failures are NOT final: this send is backed by the
        // passive-redelivery queue (3-day deadline), so we stay silent here and
        // let the loop retry; the deadline sweep is the source of truth for a
        // real failure. (See `cs_clear_media_send`.)
        cs_clear_media_send(weak3);
        load_chat_messages(weak2, key);
    });
}

/// Show/hide the transient "sending" spinner over the chat input (drives
/// `ChatSession.send-busy`); hops onto the event loop so it's safe from tasks.
#[inline]
fn chat_set_send_busy(weak: slint::Weak<MainWindow>, busy: bool) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            ui.global::<ChatSession>().set_send_busy(busy);
            refresh_chat_conn(&ui);
        }
    });
}

/// Compute the current DM chat's status-dot token from `Client::peer_link`
/// (combined with `ChatSession.send-busy` for the in-flight state) and push
/// it to `ChatSession.conn`. Groups have no single peer; they get no dot.
/// Safe to call from the event loop (already on it when called from
/// `chat_set_send_busy` / the Connected/Disconnected pump arm / push_sub).
fn refresh_chat_conn(ui: &MainWindow) {
    let state = ui.global::<AppState>();
    if state.get_current_chat_is_group() {
        ui.global::<ChatSession>().set_conn(String::new().into());
        return;
    }
    let key = state.get_current_chat_key();
    if key < 0 {
        ui.global::<ChatSession>().set_conn(String::new().into());
        return;
    }
    let backend = match BACKEND.lock().unwrap().clone() {
        Some(b) => b,
        None => return,
    };
    let client = match CLIENT.lock().unwrap().clone() {
        Some(c) => c,
        None => return,
    };
    let row = backend
        .blocking_read()
        .chats
        .iter()
        .find(|r| r.key == key)
        .cloned();
    let Some(row) = row else {
        ui.global::<ChatSession>().set_conn(String::new().into());
        return;
    };
    let peer_id = row.peer_id.clone();
    // Fall back to the DM username (encoded in the chat id as
    // `dm:<username>`) when the row's peer_id is empty — the inbound path
    // materializes the chat row without a dial target, so the status-dot
    // check must use the username to fan out to the directory device list.
    let username_opt = if peer_id.is_empty() {
        row.chat_id
            .strip_prefix("dm:")
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty())
    } else {
        None
    };
    if peer_id.is_empty() && username_opt.is_none() {
        tracing::debug!(
            "[conn] dot: no peer_id and no dm:username in chat_id={}",
            row.chat_id
        );
        ui.global::<ChatSession>().set_conn(String::new().into());
        return;
    }
    // STATUS DOT — authoritative source of truth: the **local connection
    // table** (`running.connected`), not the contact's SQL-picked dial
    // target nor the directory list.
    //
    // Why: the SQL join (joins.rs chat_list) picks one most-recently-seen
    // device under `last_seen DESC, device_id ASC`, but the *actual* live
    // link to a multi-device user may be a different one of their devices
    // (e.g. we dialed B but the relay circuit is actually on C). The local
    // `connected` table (swarm.rs) is the only thing that knows "I have a
    // live link to this base58 right now" — and that's the dot's job.
    //
    // Strategy: intersect the candidate set (row.peer_id ∪ username's
    // directory devices) with the linked_peers / dialing lists. The best
    // class (direct green > relay yellow > dialing grey > offline red)
    // wins.
    let linked: std::collections::HashMap<String, &'static str> =
        client.linked_peers().into_iter().collect();
    let dialing: std::collections::HashSet<String> = client.dialing_peers().into_iter().collect();

    let candidates: Vec<String> = if let Some(uname) = &username_opt {
        let mut v = client.dm_devices_of_username(uname);
        v.retain(|d| !d.is_empty());
        // Seed with the row's peer_id so a row carrying a specific dial
        // target is always checked first.
        if !peer_id.is_empty() && !v.iter().any(|d| d == &peer_id) {
            v.insert(0, peer_id.clone());
        }
        v
    } else {
        // No username (legacy / fallback) — only the row's peer_id.
        vec![peer_id]
    };

    fn rank(t: &str) -> u8 {
        match t {
            "direct" => 3,
            "relay" => 2,
            "dialing" => 1,
            _ => 0,
        }
    }
    let mut best: &'static str = "offline";
    for dev in &candidates {
        // Prefer an established link (direct/relay); fall back to dialing.
        let cls = linked
            .get(dev)
            .copied()
            .or_else(|| dialing.contains(dev).then_some("dialing"));
        if let Some(c) = cls {
            if c != "dialing" && rank(c) > rank(best) {
                best = c;
            } else if c == "dialing" && rank(best) == 0 {
                best = "dialing";
            }
        }
        if best == "direct" {
            break;
        }
    }
    ui.global::<ChatSession>()
        .set_conn(SharedString::from(best));
}

/// Poll `refresh_chat_conn` on a fixed interval while the app is running.
///
/// Why this is needed: the dot is only refreshed on (a) chat switch, (b)
/// `Connected`/`Disconnected`/`Dialing`/`DialFailed` events, and (c) send
/// busy toggles. That covers most state changes, but misses two cases:
///   - The swarm emits no `Disconnected` event when a *remote* peer's
///     libp2p session silently expires (NAT re-mapping, etc.) — the dot
///     would stay green forever.
///   - A re-dial that the app hasn't explicitly requested (e.g. a
///     `NewExternalAddrOfPeer` escalation) may complete without an
///     `ev.send(…)` the app is matching on.
///
/// A single 1.5 s poll of the *current* chat is cheap: it locks 3 small
/// `HashMap`s on the same thread and either updates one Slint property (or
/// not — same value, no repaint), so it is negligible even across dozens of
/// open chats.
pub(crate) fn start_conn_dot_sweeper(weak: slint::Weak<MainWindow>) {
    static STARTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    if STARTED.set(()).is_err() {
        return;
    }
    let rt = runtime().clone();
    rt.spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(1500));
        loop {
            tick.tick().await;
            let w2 = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = w2.upgrade() {
                    refresh_chat_conn(&ui);
                }
            });
        }
    });
}

/// Finish a chat send: hide the in-flight spinner, and when the send failed
/// (`msg` non-empty) raise a transient notice toast (success = empty `msg`).
/// Already-`Send failed:`-prefixed input is passed through so the prefix isn't doubled.
#[inline]
fn cs_set_send_status(weak: slint::Weak<MainWindow>, msg: String) {
    if !msg.is_empty() {
        let e = if msg.starts_with("Send failed:") {
            msg
        } else {
            format!("Send failed: {msg}")
        };
        show_app_notice(weak.clone(), e, false);
    }
    chat_set_send_busy(weak, false);
}

/// End a DM media send (voice / image / file) that failed on a *first* attempt.
/// These sends are backed by the 3-day passive-redelivery queue, so a single
/// transport error is NOT a real failure — the background loop keeps retrying
/// until the peer's device acks. A false "Send failed" toast (raised here for
/// a momentary yamux `OutboundFailure` even though the receiver already got
/// the message) is worse than silence, so we only clear the in-flight spinner
/// and stay quiet; the deadline sweep is the single source of truth for a
/// genuine failure.
#[inline]
fn cs_clear_media_send(weak: slint::Weak<MainWindow>) {
    chat_set_send_busy(weak, false);
}

const MIN_VOICE_MS: u64 = 300;

/// Drives recording from the mic button (chat `key`).
///
/// `press` semantics (hold-to-record):
/// - Press **down**  → [`record_start`]  : idle → recording, start the mic.
/// - Press **up**    → [`record_stop_send`] : stop capture and SEND the clip
///   (if at least `MIN_VOICE_MS`), back to idle.
///
/// Both are idempotent w.r.t. the current `record::is_recording` state so a
/// stuck / spurious second event can't double-start or double-send.
fn press_down(weak: slint::Weak<MainWindow>, key: i32) {
    if record::is_recording() {
        return; // already capturing
    }
    record_start(weak, key);
}

fn press_up(weak: slint::Weak<MainWindow>, key: i32) {
    if !record::is_recording() {
        return; // nothing to stop
    }
    record_stop_send(weak, key);
}

/// idle → recording : start the mic; set `RecordState.state = "recording"`.
fn record_start(weak: slint::Weak<MainWindow>, key: i32) {
    match record::start() {
        Ok(()) => {
            tracing::debug!("[voice] recording started for key={key}");
            let _ = slint::invoke_from_event_loop({
                let weak = weak.clone();
                move || {
                    if let Some(ui) = weak.upgrade() {
                        let rs = ui.global::<RecordState>();
                        rs.set_state(SharedString::from("recording"));
                        rs.set_started_at(record::monotonic_ms() as i32);
                        rs.set_label(SharedString::from("0:00"));
                    }
                }
            });
            arm_elapsed_tick(weak);
        }
        Err(e) => {
            tracing::warn!("[voice] start failed: {e}");
        }
    }
}

/// recording → idle : stop the mic; if the clip is at least `MIN_VOICE_MS`,
/// send it to the peer of `key`; else discard.
fn record_stop_send(weak: slint::Weak<MainWindow>, key: i32) {
    let rec = match record::stop_capture() {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("[voice] stop failed: {e}");
            let _ = slint::invoke_from_event_loop({
                let weak = weak.clone();
                move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.global::<RecordState>()
                            .set_state(SharedString::from("idle"));
                    }
                }
            });
            return;
        }
    };
    let _ = slint::invoke_from_event_loop({
        let weak = weak.clone();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.global::<RecordState>()
                    .set_state(SharedString::from("idle"));
            }
        }
    });
    if rec.duration_ms < MIN_VOICE_MS {
        tracing::warn!(
            "[voice] clip too short ({}ms < {}ms), discarding",
            rec.duration_ms,
            MIN_VOICE_MS
        );
        return;
    }
    if key < 0 {
        tracing::warn!("[voice] no key bound, discarding clip");
        return;
    }
    send_chat_voice(weak, key, rec.data, rec.rate, rec.ch, rec.duration_ms);
}

static ELAPSED_TICK_ARMED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Kick off (once) a Slint timer that updates `RecordState.label` every 100 ms
/// while recording. Computes elapsed from `RecordState.started_at` (monotonic
/// ms) and re-arms itself until state != "recording".
fn arm_elapsed_tick(weak: slint::Weak<MainWindow>) {
    use std::sync::atomic::Ordering as Ord;
    if ELAPSED_TICK_ARMED
        .compare_exchange(false, true, Ord::SeqCst, Ord::SeqCst)
        .is_ok()
    {
        slint::Timer::single_shot(std::time::Duration::from_millis(100), move || {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    let rs = ui.global::<RecordState>();
                    if rs.get_state().as_str() == "recording" {
                        let elapsed_ms = record::monotonic_ms() as i32 - rs.get_started_at();
                        let label = image::format_duration_ms(elapsed_ms.max(0) as u64);
                        rs.set_label(SharedString::from(label));
                        slint::Timer::single_shot(
                            std::time::Duration::from_millis(100),
                            move || {
                                if let Some(ui) = weak.upgrade() {
                                    let rs = ui.global::<RecordState>();
                                    if rs.get_state().as_str() == "recording" {
                                        let elapsed_ms =
                                            record::monotonic_ms() as i32 - rs.get_started_at();
                                        let label =
                                            image::format_duration_ms(elapsed_ms.max(0) as u64);
                                        rs.set_label(SharedString::from(label));
                                    }
                                }
                                arm_elapsed_tick(weak.clone());
                            },
                        );
                    } else {
                        ELAPSED_TICK_ARMED.store(false, Ord::SeqCst);
                    }
                }
            });
        });
    }
}

/// Open the system photo picker armed to send one photo to chat `key`.
fn pick_chat_image(weak: slint::Weak<MainWindow>, key: i32) {
    if !require_approved(weak.clone()) {
        return;
    }
    PICKING_CHAT_IMAGE.store(true, std::sync::atomic::Ordering::SeqCst);
    CHAT_IMAGE_PICK_KEY.store(key, std::sync::atomic::Ordering::SeqCst);
    if let Err(e) = camera::album::pick_photos(1) {
        tracing::warn!("[chat-image] pick failed: {e}");
        PICKING_CHAT_IMAGE.store(false, std::sync::atomic::Ordering::SeqCst);
        show_app_notice(weak, format!("Photo picker: {e}"), false);
    }
}

/// A photo was chosen for chat `key`: compress and store it, send the bytes over
/// P2P, record it, and refresh the chat.
fn on_chat_image_picked(weak: slint::Weak<MainWindow>, key: i32, path: Option<String>) {
    let Some(src) = path else {
        tracing::debug!("[chat-image] no photo picked (cancelled)");
        return;
    };
    if key < 0 {
        tracing::warn!("[chat-image] no chat bound, discarding");
        return;
    }
    let client = CLIENT.lock().unwrap().clone();
    let backend = BACKEND.lock().unwrap().clone();
    let (Some(client), Some(backend)) = (client, backend) else {
        return;
    };
    let chat_id = {
        let g = backend.blocking_read();
        g.chat_id_for(key).map(|s| s.to_string())
    };
    let Some(chat_id) = chat_id else {
        tracing::debug!("[chat-image] no chat_id for key={key}, aborting");
        return;
    };
    let is_group = chat_id.starts_with("grp-");
    let me = client.peer_base58();
    let row_peer: String = backend
        .blocking_read()
        .chats
        .iter()
        .find(|r| r.key == key)
        .map(|r| r.peer_id.clone())
        .unwrap_or_default();
    let my_peers: Vec<String> = dm_target_devices(&row_peer);
    let src_ext = std::path::Path::new(&src)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_string());
    let bytes = match image::derive_chat_image_bytes(&src) {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!("[chat-image] read failed: {e}");
            set_chat_send_error(weak.clone(), "Could not read that photo.");
            return;
        }
    };
    if bytes.len() as u64 > crate::chat::CHAT_IMAGE_MAX_BYTES {
        let mb = bytes.len() as f64 / 1_048_576.0;
        set_chat_status(
            weak,
            format!(
                "Image is {mb:.0} MB — chat images are limited to {} MB.",
                crate::chat::CHAT_IMAGE_MAX_BYTES as f64 / 1_048_576.0
            ),
        );
        return;
    }
    let rt = runtime();
    let weak2 = weak.clone();
    let c = client.clone();
    let weak3 = weak.clone();
    rt.spawn(async move {
        if is_group {
            match c
                .send_group_media(&chat_id, &chatx_core::group::GroupMsgKind::Image, bytes)
                .await
            {
                Ok(()) => {
                    tracing::debug!("[chat-image] group sent -> {chat_id}");
                    touch_chat_activity(&chat_id);
                    cs_set_send_status(weak3, String::new());
                    load_chat_messages(weak2, key);
                }
                Err(e) => {
                    tracing::warn!("[chat-image] group send FAILED: {e}");
                    cs_set_send_status(weak3, format!("Send failed: {e}"));
                }
            }
            return;
        }
        // 1. Store the original + produce the preview (blocking, awaited so the
        //    on-disk photo + its thumb are present the moment the row appears).
        let local_path = match image::store_image_bytes(&bytes, src_ext.as_deref()).await {
            Ok(p) => p.to_string_lossy().into_owned(),
            Err(e) => {
                tracing::warn!("[chat-image] store failed: {e}");
                set_chat_send_error(weak3.clone(), "Could not save that photo.");
                return;
            }
        };
        // 2. Optimistic: persist the row NOW (before the wire send) so the bubble
        //    is visible immediately with a "sending" badge, not behind a spinner.
        let row_t = c.persist_image(&chat_id, &me, &local_path).await;
        tracing::debug!(
            "[chat-image] optimistic persist chat={chat_id} t={row_t} ({} bytes)",
            bytes.len()
        );
        // Enqueue every target device for passive redelivery (3-day deadline)
        // — the queue is the badge's source of truth ("sending") and the
        // background loop's flush list.
        for cand in &my_peers {
            if cand == &me {
                continue;
            }
            if let Err(e) = c.enqueue_media_deadline(row_t, cand, &chat_id).await {
                tracing::warn!("[chat-image] enqueue failed for {cand}: {e}");
            }
        }
        load_chat_messages(weak2.clone(), key);
        // Wire payload = the ORIGINAL (HD) bytes, sent raw. Fan out to
        // EVERY approved device (B+C clients). A device that is connected (or
        // dials over) acks and is flushed via `media_delivered`; one that
        // can't be reached now stays queued for passive redelivery. No FAILED
        // here — the 3-day deadline sweep is the only thing that marks failure.
        let wire = bytes;
        let mut any_ok = false;
        let mut handles = Vec::new();
        for cand in &my_peers {
            if cand == &me {
                continue;
            }
            let c = c.clone();
            let cand = cand.clone();
            let wire = wire.clone();
            handles.push(tokio::spawn(async move {
                // Image ack is deferred (receiver persists then `ack_image`), so
                // this live send is in flight for seconds — exactly the window
                // in which the background redelivery loop would have fired a
                // duplicate copy to the same device. Hold the (msg, device)
                // claim for the whole send+ack span so the loop defers, and
                // release it once the queue row is reconciled (or the send
                // failed and we want the loop to retry).
                c.media_claim(row_t, &cand);
                let r = c.send_image_cmd(&cand, wire, Some(row_t as u64)).await;
                if r.is_ok() {
                    let _ = c.media_delivered(row_t, &cand).await;
                }
                c.media_release(row_t, &cand);
                r
            }));
        }
        for h in handles {
            match h.await {
                Ok(Ok(_)) => {
                    any_ok = true;
                }
                Ok(Err(e)) => {
                    tracing::warn!("[chat-image] device failed: {e}");
                }
                Err(e) => {
                    tracing::warn!("[chat-image] device task join failed: {e}");
                }
            }
        }
        if any_ok {
            touch_chat_activity(&chat_id);
            load_chat_messages(weak2.clone(), key);
        }
        // First-attempt failures are NOT final: this send is backed by the
        // passive-redelivery queue (3-day deadline), so we stay silent here and
        // let the loop retry; the deadline sweep is the source of truth for a
        // real failure. (See `cs_clear_media_send`.)
        cs_clear_media_send(weak3);
        load_chat_messages(weak2, key);
    });
}

/// Inbound ceiling for one document on the wire (`FILE_REQ_MAX` = 64 MiB); keep the send just under it so the CBOR framing fits.
const CHAT_FILE_MAX_BYTES: u64 = 50 * 1024 * 1024;

/// Open the file picker armed to send one document to chat `key` (like `pick_chat_image`: sink installed right before presenting).
fn pick_chat_file(weak: slint::Weak<MainWindow>, key: i32) {
    if !require_approved(weak.clone()) {
        return;
    }
    let weak_outer = weak.clone();
    camera::filepick::set_file_sink(move |sel: Option<String>| {
        let Some(path) = sel else {
            tracing::debug!("[chat-file] no file picked (cancelled)");
            return;
        };
        // The sink fires on a background thread → hop to the UI loop; a fresh local clone avoids re-moving `weak_outer` (already captured by the outer closure).
        let weak = weak_outer.clone();
        let _ = slint::invoke_from_event_loop(move || {
            on_chat_file_picked(weak, key, Some(path));
        });
    });
    if let Err(e) = camera::filepick::pick_file() {
        tracing::warn!("[chat-file] pick failed: {e}");
        show_app_notice(weak, format!("File picker: {e}"), false);
    }
}

/// A document was chosen for chat `key`: send the bytes over P2P, record a file row with the sender's basename, refresh the chat.
fn on_chat_file_picked(weak: slint::Weak<MainWindow>, key: i32, path: Option<String>) {
    let Some(src) = path else {
        tracing::debug!("[chat-file] no file picked (cancelled)");
        return;
    };
    if key < 0 {
        tracing::warn!("[chat-file] no chat bound, discarding");
        return;
    }
    let name = std::path::Path::new(&src)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let client = CLIENT.lock().unwrap().clone();
    let backend = BACKEND.lock().unwrap().clone();
    let (Some(client), Some(backend)) = (client, backend) else {
        return;
    };
    let chat_id = {
        let g = backend.blocking_read();
        g.chat_id_for(key).map(|s| s.to_string())
    };
    let Some(chat_id) = chat_id else {
        tracing::debug!("[chat-file] no chat_id for key={key}, aborting");
        return;
    };
    let is_group = chat_id.starts_with("grp-");
    if let Some(ui) = weak.upgrade() {
        ui.global::<ChatSession>().set_send_busy(true);
    }
    let me = client.peer_base58();
    let row_peer: String = backend
        .blocking_read()
        .chats
        .iter()
        .find(|r| r.key == key)
        .map(|r| r.peer_id.clone())
        .unwrap_or_default();
    let my_peers: Vec<String> = dm_target_devices(&row_peer);
    let meta = match std::fs::metadata(&src) {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!("[chat-file] stat failed: {e}");
            set_chat_send_error(weak.clone(), "Could not read that file.");
            return;
        }
    };
    if meta.len() > CHAT_FILE_MAX_BYTES {
        set_chat_status(
            weak,
            format!(
                "That file is {:.1} MB — chat files are limited to {} MB.",
                meta.len() as f64 / 1048576.0,
                CHAT_FILE_MAX_BYTES / (1024 * 1024)
            ),
        );
        return;
    }
    let bytes = match std::fs::read(&src) {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!("[chat-file] read failed: {e}");
            set_chat_send_error(weak.clone(), "Could not read that file.");
            return;
        }
    };
    let rt = runtime();
    let weak2 = weak.clone();
    let c = client.clone();
    let weak3 = weak.clone();
    rt.spawn(async move {
        if is_group {
            match c
                .send_group_media(
                    &chat_id,
                    &chatx_core::group::GroupMsgKind::File { name: name.clone() },
                    bytes,
                )
                .await
            {
                Ok(()) => {
                    tracing::debug!("[chat-file] group sent -> {chat_id}");
                    touch_chat_activity(&chat_id);
                    cs_set_send_status(weak3, String::new());
                    load_chat_messages(weak2, key);
                }
                Err(e) => {
                    tracing::warn!("[chat-file] group send FAILED: {e}");
                    cs_set_send_status(weak3, format!("Send failed: {e}"));
                }
            }
            return;
        }
        // Store the file locally first (same name-based path), so reloaded chat rows already find it on disk.
        let local_path = match image::store_file_bytes(&name, &bytes).await {
            Ok(p) => p.to_string_lossy().into_owned(),
            Err(e) => {
                tracing::warn!("[chat-file] store failed: {e}");
                set_chat_send_error(weak3.clone(), "Could not save that file.");
                return;
            }
        };
        // 2. Optimistic: persist the row NOW (before the wire send) so the
        //    bubble is visible immediately with a "sending" badge, not behind a
        //    spinner (mirrors the image path).
        let row_t = c.persist_file(&chat_id, &me, &name, &local_path).await;
        tracing::debug!(
            "[chat-file] optimistic persist chat={chat_id} t={row_t} ({} bytes)",
            bytes.len()
        );
        // Enqueue every target device for passive redelivery (3-day deadline)
        // — the queue is the badge's source of truth ("sending") and the
        // background loop's flush list.
        for cand in &my_peers {
            if cand == &me {
                continue;
            }
            if let Err(e) = c.enqueue_media_deadline(row_t, cand, &chat_id).await {
                tracing::warn!("[chat-file] enqueue failed for {cand}: {e}");
            }
        }
        load_chat_messages(weak2.clone(), key);
        // Fan out the file to EVERY approved device. A connected (or dialed)
        // device acks and is flushed via `media_delivered`; an unreachable one
        // stays queued for passive redelivery. No FAILED here — the 3-day
        // deadline sweep is the only thing that marks failure.
        let mut any_ok = false;
        let mut handles = Vec::new();
        for cand in &my_peers {
            if cand == &me {
                continue;
            }
            let c = c.clone();
            let cand = cand.clone();
            let name = name.clone();
            let bytes = bytes.clone();
            handles.push(tokio::spawn(async move {
                // File ack is immediate, so the in-flight window is short, but
                // the claim still prevents the redelivery loop from racing a
                // concurrent copy to the same device.
                c.media_claim(row_t, &cand);
                let r = c
                    .send_file_cmd(&cand, name, bytes, Some(row_t as u64))
                    .await;
                if r.is_ok() {
                    let _ = c.media_delivered(row_t, &cand).await;
                }
                c.media_release(row_t, &cand);
                r
            }));
        }
        for h in handles {
            match h.await {
                Ok(Ok(_)) => {
                    any_ok = true;
                }
                Ok(Err(e)) => {
                    tracing::warn!("[chat-file] device failed: {e}");
                }
                Err(e) => {
                    tracing::warn!("[chat-file] device task join failed: {e}");
                }
            }
        }
        if any_ok {
            touch_chat_activity(&chat_id);
            load_chat_messages(weak2.clone(), key);
        }
        // First-attempt failures are NOT final: this send is backed by the
        // passive-redelivery queue (3-day deadline), so we stay silent here and
        // let the loop retry; the deadline sweep is the source of truth for a
        // real failure. (See `cs_clear_media_send`.)
        cs_clear_media_send(weak3);
        load_chat_messages(weak2, key);
    });
}

/// Tap a chat file message: PDFs open in the native in-app viewer (crates/pdf,
/// no wasm); Office docs (docx/xlsx/pptx) open in the betteroffice viewer when
/// it can render them (desktop); everything else — Office docs on mobile,
/// legacy Office (.doc/.xls/.ppt), or any other extension — is handed to the
/// OS file manager / external-app chooser via [`camera::reveal::reveal`].
fn open_chat_file_from_index(weak: slint::Weak<MainWindow>, idx: i32) {
    let idx = idx as usize;
    let Some(ui) = weak.upgrade() else { return };
    let cs = ui.global::<ChatSession>();
    use slint::Model as _;
    let msgs = cs.get_messages();
    let Some(row) = msgs.row_data(idx) else {
        tracing::debug!("[chat-file] index {idx} out of range");
        return;
    };
    if row.file_path.is_empty() {
        tracing::debug!("[chat-file] row {idx} has no file path");
        return;
    }
    // `row.file_path` is stored relative to `home_dir()` (or, for older rows,
    // an absolute path into a possibly-wiped sandbox container). Resolve it to
    // a live on-disk path — this also relocates files that moved when the iOS
    // container was reassigned on reinstall.
    let file_path = chatx_core::resolve_media_path(&row.file_path)
        .to_string_lossy()
        .into_owned();
    let ext = std::path::Path::new(&file_path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();

    if !ui.get_logged_in() {
        return;
    }
    if ext == "pdf" {
        open_pdf_page(&ui, &file_path);
        return;
    }
    if is_office_ext(&file_path) {
        // Office documents (Word/Excel/PowerPoint): mobile hands off to the
        // OS file manager / external app chooser since the in-app renderer is
        // desktop-only. Desktop opens in the in-app viewer.
        #[cfg(any(target_os = "android", target_os = "ios"))]
        {
            if camera::reveal::reveal(&file_path) {
                return;
            }
            // Reveal failed (no platform backend available) — keep the
            // friendly notice rather than a dead end.
            show_app_notice(weak.clone(), time::desktop_only_message(), false);
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            let mobile = ui.global::<AppState>().get_is_mobile();
            if mobile {
                if camera::reveal::reveal(&file_path) {
                    return;
                }
                show_app_notice(weak.clone(), time::desktop_only_message(), false);
            } else {
                open_doc_page(&ui, &file_path);
            }
        }
        return;
    }
    // Not a PDF and not OOXML Office — hand off to the OS file manager.
    if camera::reveal::reveal(&file_path) {
        tracing::debug!("[chat-file] revealed .{ext} via OS");
        return;
    }
    show_app_notice(
        weak.clone(),
        format!(
            "No in-app viewer for .{ext} and the system file manager could \
             not be launched — please open it with a supporting app."
        ),
        false,
    );
}

/// Open the shared full-screen image viewer on the chat photo at `idx`.
fn open_chat_image_from_index(weak: slint::Weak<MainWindow>, idx: i32) {
    let idx = idx as usize;
    let Some(ui) = weak.upgrade() else { return };
    let cs = ui.global::<ChatSession>();
    use slint::Model as _;
    let msgs = cs.get_messages();
    let Some(row) = msgs.row_data(idx) else {
        tracing::debug!("[chat-image] index {idx} out of range");
        return;
    };
    let path = row.image_path.as_str().to_string();
    open_image_viewer(std::vec![path], 0);
}

/// Present the photos at `paths` in the shared full-screen image viewer at
/// `start`. `SlintImage` is `!Send`, so the files are decoded *inside* the
/// event-loop hop (paths are cheap + `Send`).
fn open_image_viewer(paths: Vec<String>, start: i32) {
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = call::weak_window().and_then(|w| w.upgrade()) else {
            return;
        };
        let imgs: Vec<SlintImage> = paths.iter().map(|p| image::decode_image(p)).collect();
        let state = ui.global::<PostDetailState>();
        state.set_media(slint::ModelRc::new(slint::VecModel::from(imgs)));
        state.set_image_index(start);
        let app = ui.global::<AppState>();
        let mut nav = app.get_nav_state();
        nav.global_overlay = GlobalOverlayType::ImageViewer;
        app.set_nav_state(nav);
    });
}

/// Derive the bytes to send for a picked photo: if it is already a decodable
/// image, use the original; otherwise downscale+re-encode as JPEG. Returns the
/// bytes (the same file the bubble + viewer will show).
fn set_chat_status(weak: slint::Weak<MainWindow>, msg: String) {
    cs_set_send_status(weak, msg);
}

fn set_chat_send_error(weak: slint::Weak<MainWindow>, msg: &str) {
    set_chat_status(weak, msg.to_string());
}

/// Handle an inbound friendq frame (someone sent us Inquire / Accept / Reject
/// over P2P). Persists the local copy, reflects it in the inbox, and applies
/// any required local contact update on acceptance. Deprecated: prefer the
/// server-mediated path (`Client::decide_friend_request` + `ChatEvent::
/// FriendAction`) — this frame handler remains for legacy P2P peers that
/// still encode FriendQ over `ChatRequest::text`.
async fn handle_inbound_friendq(weak: slint::Weak<MainWindow>, from_peer: &str, q: FriendQ) {
    tracing::debug!(
        "[friendq] INBOUND action={:?} from={from_peer} req={} rec={}",
        q.action,
        q.requester,
        q.recipient
    );
    let pool = POOL.lock().unwrap().clone();
    let backend = BACKEND.lock().unwrap().clone();
    let (Some(pool), Some(backend)) = (pool.clone(), backend.clone()) else {
        return;
    };

    // Only frames where *I* am the recipient of the decision act on me. Inbound
    // Accept / Reject from the peer means they processed *my* request.
    match q.action {
        FriendQAction::Inquire => {
            // Someone is asking to add me. Persist the pair and reflect it in
            // the inbox. The sender's self-reported name (username) is used
            // as the display hint; fall back to peer-id resolution if absent.
            let me_b58 = match CLIENT.lock().unwrap().clone() {
                Some(c) => c.peer_base58(),
                None => return,
            };
            if from_peer == me_b58 {
                return;
            }
            let note = if q.sender_name.trim().is_empty() {
                data::name_for_peer(&pool, from_peer).await
            } else {
                q.sender_name.clone()
            };
            // Persist the asker's self-reported profile (avatar / bio / research /
            // public key) so the inbox shows their real identity immediately.
            if let Some(p) = &q.profile {
                if !p.is_empty() {
                    if let Err(e) = persist_inbound_profile(&pool, &note, p).await {
                        tracing::warn!("[friendq] inbound inquire: persist profile failed: {e}");
                    }
                }
            }
            let _ = sqlite::social::frq_upsert(&pool, from_peer, &me_b58, Some(&note)).await;
            {
                let mut g = backend.write().await;
                g.add_friend_request(from_peer, note, sqlite::now_ms(), data::FrqDir::Inbox);
            }
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    let state = ui.global::<AppState>();
                    publish_to_views(&state, backend.clone());
                }
            });
        }
        FriendQAction::Accept => {
            // The peer accepted *my* request. Add them as a contact locally.
            let me = current_me();
            let me_b58 = match CLIENT.lock().unwrap().clone() {
                Some(c) => c.peer_base58(),
                None => return,
            };
            if from_peer == me_b58 {
                return;
            }
            let other = if q.recipient == me_b58 {
                q.requester
            } else {
                q.recipient
            };
            // In my local DB the row is (requester=me, recipient=other).
            let _ = sqlite::social::frq_set_status(
                &pool,
                &me_b58,
                &other,
                sqlite::social::FRQ_ACCEPTED,
            )
            .await;
            let name = if q.sender_name.trim().is_empty() {
                data::name_for_peer(&pool, &other).await
            } else {
                q.sender_name.clone()
            };
            if let Err(e) = do_add(&pool, &me, &other, &name, &backend, q.profile.as_ref()).await {
                tracing::warn!("[friendq] inbound accept failed to add contact: {e}");
            }
            {
                let mut g = backend.write().await;
                g.remove_friend_request_if(&other, data::FrqDir::Sent);
            }
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    let state = ui.global::<AppState>();
                    publish_to_views(&state, backend.clone());
                    state.set_notice_text(SharedString::from("Your add request was accepted"));
                }
            });
        }
        FriendQAction::Reject => {
            if let Some(me_b58) = { CLIENT.lock().unwrap().clone().map(|c| c.peer_base58()) } {
                if from_peer == me_b58 {
                    return;
                }
                let other = if q.recipient == me_b58 {
                    q.requester
                } else {
                    q.recipient
                };
                // Same role as in the sender's local row.
                let _ = sqlite::social::frq_set_status(
                    &pool,
                    &me_b58,
                    &other,
                    sqlite::social::FRQ_REJECTED,
                )
                .await;
                {
                    let mut g = backend.write().await;
                    g.remove_friend_request_if(&other, data::FrqDir::Sent);
                }
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        let state = ui.global::<AppState>();
                        publish_to_views(&state, backend.clone());
                        state.set_notice_text(SharedString::from(
                            "The other party declined your add request",
                        ));
                    }
                });
            }
        }
    }
}

async fn refresh_inbound_chat(weak: slint::Weak<MainWindow>, chat_id: String) {
    let pool = POOL.lock().unwrap().clone();
    let backend = BACKEND.lock().unwrap().clone();
    let (Some(pool), Some(backend)) = (pool, backend) else {
        return;
    };
    let me = current_me();
    if me.is_empty() {
        tracing::debug!("[inbound] abort: no client/me yet");
        return;
    }
    tracing::debug!("[inbound] refresh chat_id={chat_id} me={me}");
    {
        let mut b: data::DataBackend = backend.read().await.clone();
        let _ = data::refresh_chat_row(&pool, &me, &mut b, &chat_id).await;
        *backend.write().await = b;
    }
    touch_chat_activity(&chat_id);
    // Group chats (unlike DM inbound, which warms in `handle_inbound_image`) only
    // write the original when stored — the `@300` preview + in-memory cache hit
    // would otherwise be deferred to the first time the chat is opened. Warm
    // it here, exactly like the DM path, so the next open renders instantly.
    if chat_id.starts_with("grp-") {
        let client = CLIENT.lock().unwrap().clone();
        if let Some(client) = client {
            let key = chat_id.clone();
            tokio::spawn(async move {
                if let Ok(rows) = client.store().load(&key, 50, 0).await {
                    for m in rows {
                        if let chatx_core::store::Kind::Image { path } = m.kind {
                            let p = path;
                            let value = p.clone();
                            match tokio::task::spawn_blocking(move || {
                                image::ensure_preview(&value, 300)
                            })
                            .await
                            {
                                Ok(_preview) => {
                                    image::load_image_cached(&p);
                                }
                                Err(e) => tracing::debug!("[inbound] group preview warm {p}: {e}"),
                            }
                        }
                    }
                }
            });
        }
    }
    let is_current = CURRENT_CHAT.read().unwrap().as_deref() == Some(chat_id.as_str());
    let key = {
        backend
            .read()
            .await
            .chats
            .iter()
            .find(|r| r.chat_id == chat_id)
            .map(|r| r.key)
    };
    tracing::debug!("[inbound] chat_id={chat_id} key={key:?} is_current={is_current}");
    let weak2 = weak.clone();
    let backend2 = backend.clone();
    let k = key;
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak2.upgrade() {
            let state = ui.global::<AppState>();
            if is_current {
                if let Some(k) = k {
                    CHAT_SCROLL_POS.write().unwrap().insert(k, 0.0);
                    load_chat_messages(ui.as_weak(), k);
                }
            }
            publish_to_views(&state, backend2.clone());
        }
    });
}

fn publish_to_views(state: &AppState, backend: ArcBackend) {
    let mut snapshot = backend.blocking_read().clone();

    let rank = |c: char| if c == '#' { '[' } else { c };
    snapshot.contacts.sort_by(|a, b| {
        rank(data::contact_letter(&a.name))
            .cmp(&rank(data::contact_letter(&b.name)))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });

    let mut chats_sorted = snapshot.chats.clone();
    chats_sorted.sort_by(|a, b| {
        // Pinned chats float above unpinned; inside each bucket, latest-activity
        // first. `pinned_at` breaks ties between pinned rows (newest pin first).
        b.is_pinned
            .cmp(&a.is_pinned)
            .then_with(|| {
                if b.is_pinned && a.is_pinned {
                    b.pinned_at
                        .cmp(&a.pinned_at)
                        .then(a.time_ms.cmp(&b.time_ms))
                } else {
                    b.time_ms.cmp(&a.time_ms)
                }
            })
            .then(b.key.cmp(&a.key))
    });
    let chats: Vec<ConversationRow> = chats_sorted
        .iter()
        .map(|r| ConversationRow {
            chat_id: r.key,
            title: SharedString::from(r.title.clone()),
            preview: SharedString::from(r.preview.clone()),
            is_group: r.is_group,
            time_label: SharedString::from(fmt_time(r.time_ms)),
            image: load_avatar_path_capped(&r.avatar_path, 40),
            is_pinned: r.is_pinned,
            conv_type: r.conv_type,
            draft: SharedString::from(r.draft.clone()),
            unread: r.unread as i32,
        })
        .collect();
    state.set_chats(slint::ModelRc::new(slint::VecModel::from(chats)));

    let contact_letters: Vec<char> = snapshot
        .contacts
        .iter()
        .map(|r| data::contact_letter(&r.name))
        .collect();

    let contacts: Vec<ContactRow> = snapshot
        .contacts
        .iter()
        .map(|r| ContactRow {
            id: r.key,
            image: load_avatar_path_capped(&r.image, 40),
            peer_id: SharedString::from(r.peer_id.clone()),
            name: SharedString::from(r.name.clone()),
        })
        .collect();

    let mut letter_entries: Vec<(char, i32)> = Vec::new();
    for (i, &ltr) in contact_letters.iter().enumerate() {
        if letter_entries
            .last()
            .map(|(c, _)| *c)
            .map_or(true, |c| c != ltr)
        {
            letter_entries.push((ltr, i as i32));
        }
    }
    let letters_model: Vec<LetterEntry> = letter_entries
        .into_iter()
        .map(|(ltr, target)| LetterEntry {
            letter: SharedString::from(ltr.to_string()),
            target,
        })
        .collect();

    state.set_contacts(slint::ModelRc::new(slint::VecModel::from(contacts)));
    state.set_contact_letters(slint::ModelRc::new(slint::VecModel::from(letters_model)));

    // Friend requests: only the inbox (requests to add *me*) is shown in the
    // Contacts list; my sent requests are surfaced separately in the
    // add-contact flow.
    let friend_requests: Vec<FriendRequestRow> = snapshot
        .friend_requests
        .iter()
        .filter(|r| r.dir == data::FrqDir::Inbox)
        .map(|r| FriendRequestRow {
            key: r.id,
            peer_id: SharedString::from(r.peer_id.clone()),
            name: SharedString::from(r.name.clone()),
            time_label: SharedString::from(fmt_time(r.time_ms)),
        })
        .collect();
    state.set_friend_requests(slint::ModelRc::new(slint::VecModel::from(friend_requests)));

    publish_discover(state, &backend);

    state.set_data_status(SharedString::new());

    // A local search active on the visible tab must survive the full-data
    // restore above — re-derive its filtered rows from the new snapshot.
    refresh_active_search(state);
}

/// Bottom-lazy loading: decode and surface only the first `DISCOVER_INITIAL`
/// covers on demand, then pull in the next `DISCOVER_STEP` rows when the user
/// scrolls near the bottom until every row is shown. Off-screen posts never get
/// their cover bitmap decoded, keeping memory bounded.
const DISCOVER_INITIAL: i32 = 8;
const DISCOVER_STEP: i32 = 2;

/// Publish the slice we have reached so far (rows 0..discover-shown). All
/// rows stay in the backend; the not-yet-shown ones just lack a decoded cover.
fn publish_discover(state: &AppState, backend: &ArcBackend) {
    let snapshot = backend.blocking_read();
    let total = snapshot.discover.len() as i32;
    // `discover-shown` is a monotonically-growing reveal cursor (how many rows
    // the user has scrolled to see). We must NOT clamp it down to `total` —
    // doing so shrank it (e.g. 8 -> 1 for a one-row feed), and then publishing
    // a *new* post left the cursor at 1 so only the freshly-pushed front row
    // rendered and the previously-seen posts disappeared until an app restart
    // re-initialised the cursor. The display slice is bounded by `total`; the
    // stored cursor only ever advances.
    let cursor = state.get_discover_shown().max(0);
    let visible = cursor.min(total);
    let discover: Vec<DiscoverCard> = snapshot
        .discover
        .iter()
        .take(visible as usize)
        .map(|r| DiscoverCard {
            id: r.key,
            title: SharedString::from(r.title.clone()),
            user: SharedString::from(r.author.clone()),
            likes: r.likes as i32,
            liked: r.liked,
            recommends: r.recommends as i32,
            recommended: r.recommended,
            comments: r.comments as i32,
            image: load_image_cached(&r.cover),
        })
        .collect();
    state.set_discover(slint::ModelRc::new(slint::VecModel::from(discover)));
    state.set_discover_shown(cursor);
    state.set_discover_has_more(total > cursor);
}

/// Fetch the next discover batch when the user scrolls to the trigger area.
fn discover_load_more(weak: slint::Weak<MainWindow>) {
    let backend = BACKEND.lock().unwrap().clone();
    let Some(backend) = backend else {
        return;
    };
    let Some(ui) = weak.upgrade() else {
        return;
    };
    let st = ui.global::<AppState>();
    if !st.get_discover_has_more() {
        return;
    }
    st.set_discover_shown(st.get_discover_shown() + DISCOVER_STEP);
    publish_discover(&st, &backend);
}

fn publish_chat_rows(state: &AppState, backend: ArcBackend) {
    let t0 = std::time::Instant::now();
    tracing::debug!("[chat] publish_chat_rows: enter");
    let snapshot = backend.blocking_read().clone();
    tracing::debug!(
        "[chat] publish_chat_rows: +{}ms snapshot chats={}",
        t0.elapsed().as_millis(),
        snapshot.chats.len()
    );

    {
        let pool = POOL.lock().unwrap().clone();
        let me_peer = CLIENT.lock().unwrap().as_ref().map(|c| c.peer_base58());
        let mut friend_by_peer: std::collections::HashMap<String, i64> =
            std::collections::HashMap::new();
        for c in &snapshot.contacts {
            if !c.peer_id.is_empty() {
                friend_by_peer.insert(c.peer_id.clone(), c.user_id);
            }
        }
        let dms: Vec<(String, String, i64)> = snapshot
            .chats
            .iter()
            .filter(|c| !c.is_group)
            .map(|c| (c.chat_id.clone(), c.peer_id.clone(), c.time_ms))
            .collect();
        if let (Some(pool), Some(me_peer)) = (pool, me_peer) {
            if !dms.is_empty() {
                let rt = runtime();
                rt.spawn(async move {
                    for (chat_id, row_peer, time_ms) in dms {
                        let pb = if !row_peer.is_empty() && row_peer != me_peer {
                            Some(row_peer)
                        } else {
                            None
                        };
                        let Some(pb) = pb else {
                            continue;
                        };
                        let conv_id = match sqlite::conversations::ensure_dm(&pool, &chat_id).await
                        {
                            Ok(id) => id,
                            Err(e) => {
                                tracing::warn!("[chat] ensure_dm({chat_id}) failed: {e}");
                                continue;
                            }
                        };
                        match friend_by_peer.get(&pb).copied() {
                            Some(fuid) => {
                                let _ = sqlite::devices::bind_device(&pool, fuid, &pb).await;
                            }
                            None => {}
                        }
                        if time_ms > 0 {
                            let _ =
                                sqlite::conversations::ensure_time(&pool, conv_id, time_ms).await;
                        }
                    }
                });
            }
        }
    }

    let mut chats_sorted = snapshot.chats.clone();
    chats_sorted.sort_by(|a, b| {
        b.is_pinned
            .cmp(&a.is_pinned)
            .then_with(|| {
                if b.is_pinned && a.is_pinned {
                    b.pinned_at
                        .cmp(&a.pinned_at)
                        .then(a.time_ms.cmp(&b.time_ms))
                } else {
                    b.time_ms.cmp(&a.time_ms)
                }
            })
            .then(b.key.cmp(&a.key))
    });
    let chats: Vec<ConversationRow> = chats_sorted
        .iter()
        .map(|r| ConversationRow {
            chat_id: r.key,
            title: SharedString::from(r.title.clone()),
            preview: SharedString::from(r.preview.clone()),
            is_group: r.is_group,
            time_label: SharedString::from(fmt_time(r.time_ms)),
            image: load_avatar_path_capped(&r.avatar_path, 40),
            is_pinned: r.is_pinned,
            conv_type: r.conv_type,
            draft: SharedString::from(r.draft.clone()),
            unread: r.unread as i32,
        })
        .collect();
    state.set_chats(slint::ModelRc::new(slint::VecModel::from(chats)));
    tracing::debug!(
        "[chat] publish_chat_rows: +{}ms done (chats={})",
        t0.elapsed().as_millis(),
        snapshot.chats.len()
    );

    // An active chat-tab search must survive this refresh (e.g. opening a
    // conversation from its own results re-publishes the full list).
    refresh_active_search(state);
}

fn load_chat_messages(ui_weak: slint::Weak<MainWindow>, chat_key: i32) {
    if tokio::runtime::Handle::try_current().is_ok() {
        let weak = ui_weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            load_chat_messages(weak, chat_key);
        });
        return;
    }
    let client: Option<Arc<Client<HttpDirectory>>> = CLIENT.lock().unwrap().clone();
    let pool = POOL.lock().unwrap().clone();
    let backend = BACKEND.lock().unwrap().clone();
    let (Some(client), Some(pool), Some(backend)) = (client, pool, backend) else {
        return;
    };
    let chat_id: Option<String> = {
        let g = backend.blocking_read();
        g.chat_id_for(chat_key).map(|s| s.to_string())
    };
    let Some(chat_id) = chat_id else {
        tracing::debug!("[chat] load_chat_messages{chat_key}: chat_id_for returned None");
        return;
    };
    set_current_chat_id(&chat_id);
    group_conn_enter(&chat_id);
    if !chat_id.starts_with("grp-") {
        let me_peer = client.peer_base58();
        let peer: Option<String> = {
            let g = backend.blocking_read();
            let from_row = g
                .chats
                .iter()
                .find(|r| r.key == chat_key)
                .map(|r| r.peer_id.clone())
                .filter(|p| !p.is_empty() && p != &me_peer);
            from_row.or_else(|| {
                if chat_id.contains('|') {
                    chat_id
                        .split('|')
                        .find(|p| !p.is_empty() && *p != me_peer)
                        .map(|s| s.to_string())
                } else {
                    None
                }
            })
        };
        match peer {
            Some(p) => {
                let client = client.clone();
                std::thread::spawn(move || {
                    let _ = client.warm_dial_peer(&p);
                });
            }
            None => tracing::debug!(
                "[chat] load_chat_messages{chat_key}: no peer id resolved (chat_id={chat_id})"
            ),
        }
    }
    let me_peer = client.peer_base58().to_string();
    let me = client.user_id().to_string();
    let is_group_chat = chat_id.starts_with("grp-");
    let title = {
        let g = backend.blocking_read();
        g.chats
            .iter()
            .find(|r| r.key == chat_key)
            .map(|r| r.title.clone())
            .unwrap_or_else(|| {
                if is_group_chat {
                    "Group".into()
                } else {
                    chat_id.clone()
                }
            })
    };
    let rt = runtime();
    let ui_weak2 = ui_weak.clone();

    // Snapshot the known contact avatars (peer_id -> pixel data) and the own
    // avatar here on the UI thread so they can be handed to the worker thread.
    // `slint::Image` itself is not `Send` (its cache is thread-local), but the
    // underlying `SharedPixelBuffer` is — we materialise each into a plain
    // (w, h, Vec<u8>) tuple.
    let (available_w, scale, own_avatar, contacts) = if let Some(ui) = ui_weak2.upgrade() {
        let state = ui.global::<AppState>();
        let window_w = state.get_xp().max(320.0);
        let pane_w = if state.get_is_mobile() {
            window_w
        } else {
            (window_w - 338.0).max(320.0)
        };
        let dpr = ui.window().scale_factor().max(1.0);
        let pick = |img: &SlintImage| -> Option<(u32, u32, Vec<u8>)> {
            let buf = img.to_rgba8()?;
            let w = buf.width();
            let h = buf.height();
            if w == 0 || h == 0 {
                None
            } else {
                Some((w, h, buf.as_bytes().to_vec()))
            }
        };
        let own = pick(&state.get_own_avatar());
        let cs = state
            .get_contacts()
            .iter()
            .filter_map(|row| {
                if row.peer_id.is_empty() {
                    return None;
                }
                pick(&row.image).map(|rgb| (row.peer_id.to_string(), rgb))
            })
            .collect::<std::collections::HashMap<String, (u32, u32, Vec<u8>)>>();
        (pane_w as u32, dpr, own, cs)
    } else {
        (390, 2.0, None, std::collections::HashMap::new())
    };
    // Translation state (UI thread): capture the app's language and whether
    // the translate button is on so the async block can decide per-row.
    let (app_lang, translate_on) = if let Some(ui) = ui_weak2.upgrade() {
        let lang = ui.global::<AppState>().get_lang().to_string();
        let on = ui.global::<ChatSession>().get_translate_enabled();
        (lang, on)
    } else {
        ("en".to_string(), false)
    };
    rt.spawn(async move {
        // Opening a conversation (or re-rendering it while it stays open and a
        // new inbound message lands) marks every pending message read: clear
        // the counter in SQLite AND in the in-memory row so the chat list's
        // red dot drops immediately without a republish.
        let cleared_unread = if let Ok(Some(conv_id)) =
            sqlite::conversations::resolve_id(&pool, &chat_id).await
        {
            let _ = sqlite::messages::clear_unread_for(&pool, conv_id).await;
            let b = BACKEND.lock().unwrap().clone();
            let mut had = false;
            if let Some(b) = b {
                let mut g = b.write().await;
                had = g
                    .chats
                    .iter_mut()
                    .find(|r| r.chat_id == chat_id)
                    .map(|r| {
                        let was = r.unread > 0;
                        r.unread = 0;
                        was
                    })
                    .unwrap_or(false);
            }
            had
        } else {
            false
        };
        // The inbound path publishes the list row *before* this async clear
        // runs, so without a follow-up publish the freshly-cleared dot would
        // stay painted until the next unrelated refresh.
        if cleared_unread {
            let ui_weak_c = ui_weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_weak_c.upgrade() {
                    if let Some(backend) = BACKEND.lock().unwrap().clone() {
                        publish_to_views(&ui.global::<AppState>(), backend);
                    }
                }
            });
        }
        let rows = match client.store().load(&chat_id, 200, 0).await {
            Ok(rows) => rows,
            Err(e) => {
                show_app_notice(ui_weak, format!("Failed to load messages: {e}"), false);
                return;
            }
        };
        // Snapshot of outbound text rows the peer hasn't acked yet (the DM
        // offline queue). Keyed by local `messages.id` — the same key that
        // `StoredMsg.id` carries — so we can stamp the matching row in the
        // model build below without any further DB access from the Slint
        // (sync) closure.
        let pending_msg_ids: std::collections::HashSet<i64> =
            match sqlite::queue::all_pending_ids(&pool).await {
                Ok(ids) => ids.into_iter().collect(),
                Err(e) => {
                    tracing::warn!("[chat] all_pending_ids failed: {e}");
                    std::collections::HashSet::new()
                }
            };
        // Outbound rows the peer never acked AND which have already outlived
        // their delivery window (3-day deadline, text and media alike). Keyed
        // by `messages.id`; drives the "failed" badge in the render loop below.
        let me_peer_self = client.peer_base58();
        let failed_msg_ids: std::collections::HashSet<i64> =
            match sqlite::messages::failed_outbound_ids(&pool, &chat_id, &me_peer_self).await {
                Ok(ids) => ids.into_iter().collect(),
                Err(e) => {
                    tracing::warn!("[chat] failed_outbound_ids failed: {e}");
                    std::collections::HashSet::new()
                }
            };

        let mut rows = rows;
        rows.sort_by(|a, b| b.t.cmp(&a.t).then(b.id.cmp(&a.id)));
        let rows: Vec<chatx_core::store::StoredMsg> = rows
            .into_iter()
            .map(|m| {
                if !is_group_chat {
                    return Some(m);
                }
                // Media (voice/image) rows: the body is already on disk in
                // `m.kind.path`; the bubble draws the small preview from there.
                // We do NOT decrypt the sealed envelope — its `data_b64`
                // re-decodes the FULL original into memory on every switch,
                // which is exactly the "bigger original = slower" cost. DMs
                // never decrypt, so this is the parity gap. Only TEXT rows need
                // opening (to reveal their plaintext preview for the bubble).
                if !matches!(m.kind, chatx_core::store::Kind::Text) {
                    return Some(m);
                }
                match client.open_stored_group_message(&chat_id, &m.text) {
                    Ok(plain) => Some(chatx_core::store::StoredMsg {
                        text: plain.text,
                        ..m
                    }),
                    Err(e) => {
                        tracing::warn!(
                            "[chat] failed to open group msg in {chat_id}: {e}; hiding it"
                        );
                        None
                    }
                }
            })
            .flatten()
            .collect();
        let mut sender_names: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        if is_group_chat {
            for sender in rows
                .iter()
                .map(|m| m.sender.clone())
                .collect::<std::collections::HashSet<_>>()
            {
                sender_names.insert(
                    sender.clone(),
                    crate::data::group_sender_name(&pool, &chat_id, &sender).await,
                );
            }
        }
        // Photo rows: ensure the small on-disk preview exists, and pull its
        // (tiny) aspect from the PREVIEW file — never the big original — so the
        // preview box keeps the photo's proportions without a full decode. The
        // preview is reused across switches (idempotent `ensure_preview`), so a
        // re-entry into the chat is a cache hit and only decodes the ≤300px
        // thumb. The full original is only read in the viewer on tap.
        let mut image_preview: std::collections::HashMap<usize, String> =
            std::collections::HashMap::new();
        let mut image_dims: std::collections::HashMap<usize, (u32, u32)> =
            std::collections::HashMap::new();
        for (i, m) in rows.iter().enumerate() {
            if let chatx_core::store::Kind::Image { path } = &m.kind {
                let p = path.clone();
                let pv_for_task = p.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let pv = image::ensure_preview(&pv_for_task, 300).ok()?;
                    let (w, h) = image::image_dims(&pv);
                    Some((pv, (w, h)))
                })
                .await;
                match result {
                    Ok(Some((pv, (w, h)))) => {
                        image_preview.insert(i, pv.to_string_lossy().into_owned());
                        image_dims.insert(i, (w, h));
                    }
                    _ => tracing::warn!("[chat-image] ensure_preview failed: {p}"),
                }
            }
        }
        let rendered: Vec<RenderedMsg> = {
            rows.iter()
                .enumerate()
                .map(|(i, m)| {
                    let is_self = m.sender == me_peer || m.sender == me;
                    let time = time_label(m.t as i64);
                    let sender = if is_self {
                        String::new()
                    } else if is_group_chat {
                        sender_names
                            .get(&m.sender)
                            .cloned()
                            .unwrap_or_else(|| m.sender.clone())
                    } else {
                        title.clone()
                    };
                    let mut h = std::collections::hash_map::DefaultHasher::new();
                    std::hash::Hash::hash(&m.text, &mut h);
                    std::hash::Hash::hash(&sender, &mut h);
                    std::hash::Hash::hash(&is_self, &mut h);
                    std::hash::Hash::hash(&time, &mut h);

                    // Avatar resolution:
                    //  - own messages -> `AppState.own_avatar` (set in Me tab / EditProfile)
                    //  - other messages -> the in-memory contact avatar from
                    //    `AppState.contacts` (keyed by the sender's peer/user id)
                    //  - last resort -> generated placeholder
                    let avatar = if is_self {
                        match own_avatar.as_ref() {
                            Some((w, h, rgba)) => Image {
                                w: *w,
                                h: *h,
                                rgba: rgba.clone(),
                            },
                            None => make_avatar_cached(&m.sender, 80),
                        }
                    } else {
                        match contacts.get(&m.sender) {
                            Some((w, h, rgba)) => Image {
                                w: *w,
                                h: *h,
                                rgba: rgba.clone(),
                            },
                            None => make_avatar_cached(&m.sender, 80),
                        }
                    };
                    let voice = match &m.kind {
                        chatx_core::store::Kind::Voice { path, duration_ms } => {
                            Some((path.clone(), *duration_ms))
                        }
                        _ => None,
                    };
                    let image = match &m.kind {
                        chatx_core::store::Kind::Image { path } => Some(path.clone()),
                        _ => None,
                    };
                    let file = match &m.kind {
                        chatx_core::store::Kind::File { path, name } => {
                            Some((path.clone(), name.clone()))
                        }
                        _ => None,
                    };
                    let preview = image_preview.get(&i).cloned();
                    let preview_dims = image_dims.get(&i).copied();
                    let msg = ChatMsg {
                        sender,
                        side: if is_self { Side::SelfSide } else { Side::Other },
                        time,
                        text: m.text.clone(),
                        avatar: Some(avatar),
                        voice,
                        image,
                        file,
                        preview_dims,
                        image_preview: preview,
                    };
                    render_msg(std::hash::Hasher::finish(&h), &msg, available_w, scale)
                })
                .collect()
        };
        // ── Auto-translation pass ──────────────────────────────────────────
        // When the header translate button is on, every incoming (non-self)
        // text row whose language differs from the app's is translated by the
        // local AI. Own rows and same-language rows are left untouched.
        // Results are cached so reopening a chat is instant.
        let mut translations: Vec<Option<String>> = Vec::with_capacity(rendered.len());
        if translate_on {
            for (i, r) in rendered.iter().enumerate() {
                let src = rows.get(i);
                let is_self = src
                    .map(|s| s.sender == me_peer || s.sender == me)
                    .unwrap_or(false);
                let is_text = !r.voice.is_some() && !r.image.is_some() && !r.file.is_some();
                if !is_self && is_text && !r.text.trim().is_empty() {
                    let msg_id = src.map(|s| s.id).unwrap_or(0);
                    // Same language as the app → do nothing ("如果语言相同不用动").
                    if same_language_as_app(&app_lang, &r.text) {
                        translations.push(None);
                        continue;
                    }
                    match cached_translation(&chat_id, msg_id, &app_lang) {
                        // Already in cache (a value or a "no usable result"
                        // marker) — use it as-is, never re-ask the model.
                        Some(cached) => translations.push(cached),
                        // Not in cache yet: ask the model, then cache the result.
                        None => {
                            let text_for_call = r.text.clone();
                            let lang_for_call = app_lang.clone();
                            let chat_id_owned = chat_id.clone();
                            let lang_owned = app_lang.clone();
                            let result = tokio::task::spawn_blocking(move || {
                                crate::ai::translate(&text_for_call, &lang_for_call)
                            })
                            .await
                            .map_err(|e| e.to_string())
                            .and_then(|r| r);
                            let cleaned = match result {
                                Ok(t) => t.trim().trim_matches('"').to_string(),
                                Err(e) => {
                                    tracing::warn!("[translate] failed: {e}");
                                    String::new()
                                }
                            };
                            let value = if cleaned.is_empty() || cleaned == r.text {
                                None
                            } else {
                                Some(cleaned.clone())
                            };
                            store_translation(&chat_id_owned, msg_id, &lang_owned, value.clone());
                            translations.push(value);
                        }
                    }
                } else {
                    translations.push(None);
                }
            }
        }
        let dist: f32 = {
            CHAT_SCROLL_POS
                .read()
                .unwrap()
                .get(&chat_key)
                .copied()
                .unwrap_or(0.0)
        };
        let _ = slint::invoke_from_event_loop(move || {
            let ui = match ui_weak2.upgrade() {
                Some(ui) => ui,
                None => return,
            };
            let cs = ui.global::<ChatSession>();

            // Row geometry is fully Slint-side: the rows stack in a
            // `VerticalLayout`, so Rust no longer computes per-row `top` or the
            // list's `content-h`. `top` is passed as 0 (unused by the UI now).
            //
            // `rendered` / `rows` are ordered index 0 = newest → index n-1 =
            // oldest. The old absolute layout put index 0 at the bottom; the
            // `VerticalLayout` renders index 0 at the top. We reverse the final
            // list so oldest is on top and newest sits at the bottom, matching
            // the previous order. The stamping loop still indexes into `rows`
            // (unchanged), so it must run before the reverse.
            let mut messages: Vec<crate::MessageData> = rendered
                .into_iter()
                .enumerate()
                .map(|(i, m)| {
                    let mut md = to_message_data(m, scale, 0.0);
                    // Stamp the auto-translation (if any) onto the row.
                    if let Some(t) = translations.get(i).cloned().flatten() {
                        md.translation = SharedString::from(t);
                    }
                    // Stamp the per-row send badge onto self media rows (image /
                    // voice / file) from the in-flight registry. A self media row
                    // NOT in the registry is a settled/delivered row -> "sent";
                    // anything in the registry (sending / failed) overrides that.
                    // Incoming (non-self) media rows leave `send_state` at 0 =
                    // no badge.
                    if let Some(src) = rows.get(i) {
                        let is_media = matches!(
                            &src.kind,
                            chatx_core::store::Kind::Image { .. }
                                | chatx_core::store::Kind::Voice { .. }
                                | chatx_core::store::Kind::File { .. }
                        );
                        if is_media {
                            let is_self = src.sender == me_peer || src.sender == me;
                            if is_self {
                                // Queue/status-driven (unified with text). Priority:
                                // failed (outlived its delivery deadline) > sending
                                // (still in the offline queue) > sent. Keyed by the
                                // row's `id`, which for media == its `t` (aligned
                                // in `Store::push`).
                                md.send_state = if failed_msg_ids.contains(&src.id) {
                                    crate::chat::SEND_STATE_FAILED
                                } else if pending_msg_ids.contains(&src.id) {
                                    crate::chat::SEND_STATE_SENDING
                                } else {
                                    crate::chat::SEND_STATE_SENT
                                };
                            }
                        }
                    }
                    // Offline DM queue stamp: an OUTBOUND text row still in
                    // `dm_send_queue` (peer never acked yet) shows a small
                    // purple send-check in the bubble's outer corner plus its
                    // time below — "stored locally, waiting for the peer".
                    if md.send_state == crate::chat::SEND_STATE_NONE {
                        if let Some(r) = rows.get(i) {
                            if (r.sender == me_peer || r.sender == me)
                                && pending_msg_ids.contains(&r.id)
                            {
                                md.send_state = crate::chat::SEND_STATE_SENDING;
                            }
                        }
                    }
                    md
                })
                .collect();
            // Newest (index 0 in `rows`) to the bottom: flip to oldest→newest for
            // the top→bottom `VerticalLayout`.
            messages.reverse();
            cs.set_scroll_dist(dist);
            cs.set_scroll_token(cs.get_scroll_token() + 1);
            cs.set_messages(slint::ModelRc::new(slint::VecModel::from(messages)));
            cs.set_send_busy(false);
        });
    });
}

/// Parse a leading `@bot` prefix off an outbound chat line.
/// Returns `Some(question)` when the line is a bot trigger, `None` otherwise.
/// Accepts ASCII / full-width `@` and any-casing `bot`. The trigger must be the
/// leading whole word (end-of-line, whitespace, or `:`/`,` boundary).
fn parse_bot_trigger(body: &str) -> Option<String> {
    let t = body.trim_start();
    let rest = t.strip_prefix('@').or_else(|| t.strip_prefix('\u{ff20}'))?;
    let rest = rest.trim_start();
    // "bot" must be the leading word (ASCII, 3 bytes).
    if rest.len() < 3 || !rest[..3].eq_ignore_ascii_case("bot") {
        return None;
    }
    let after = &rest[3..];
    let boundary_ok = match after.chars().next() {
        None => true,
        Some(c) => {
            c.is_whitespace()
                || c == ':'
                || c == ','
                || c == '\u{ff1a}' // full-width colon
                || c == '\u{ff0c}' // full-width comma
        }
    };
    if !boundary_ok {
        return None;
    }
    Some(after.trim().to_string())
}

/// Kick off the `@bot` background reply: build the chat context, ask the local
/// LLM (via the shared actor), then deliver the answer as a normal outgoing
/// message through the regular send path.
fn spawn_bot_reply(
    weak: slint::Weak<MainWindow>,
    key: i32,
    chat_id: String,
    is_group: bool,
    question: String,
) {
    let client = CLIENT.lock().unwrap().clone();
    let Some(client) = client else {
        let _ = slint::invoke_from_event_loop(move || {
            show_app_notice(weak, "AI not available".to_string(), false);
        });
        return;
    };
    let rt = runtime();
    rt.spawn(async move {
        let context = build_bot_context(&client, &chat_id, is_group).await;
        let weak2 = weak.clone();
        let ctx = context;
        let q = question;
        let answer = tokio::task::spawn_blocking(move || crate::ai::ask_on(ctx, q))
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
        match answer {
            Ok(answer) => {
                let _ = slint::invoke_from_event_loop(move || {
                    send_chat_message(weak, key, answer, true);
                });
            }
            Err(e) => {
                let _ = slint::invoke_from_event_loop(move || {
                    show_app_notice(weak2, format!("AI error: {e}"), false);
                });
            }
        }
    });
}

/// Assemble the chat context (most recent ~`n` TEXT messages, chronological)
/// into `(is_assistant, text)` turns for the `@bot` one-shot question. Own
/// messages are the "user" side, everyone else is "assistant". Group text rows
/// are opened (decrypted) the same way the chat window does; DM rows are
/// plaintext already.
async fn build_bot_context(
    client: &chatx_core::Client<HttpDirectory>,
    chat_id: &str,
    is_group: bool,
) -> Vec<(bool, String)> {
    use chatx_core::store::Kind;
    let rows = match client.store().load(chat_id, 200, 0).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!("[bot] load context failed: {e}");
            return Vec::new();
        }
    };
    // `load` returns newest-first; reverse to chronological, keep TEXT only.
    let mut text_rows: Vec<&chatx_core::store::StoredMsg> = rows
        .iter()
        .rev()
        .filter(|m| matches!(m.kind, Kind::Text))
        .collect();
    // Keep the most recent ~20.
    if text_rows.len() > 20 {
        let start = text_rows.len() - 20;
        let kept: Vec<&chatx_core::store::StoredMsg> = text_rows[start..].to_vec();
        text_rows = kept;
    }
    let me_peer = client.peer_base58();
    let mut turns = Vec::with_capacity(text_rows.len());
    for m in text_rows {
        let text = if is_group {
            match client.open_stored_group_message(chat_id, &m.text) {
                Ok(plain) => plain.text,
                Err(_) => continue,
            }
        } else {
            m.text.clone()
        };
        if text.trim().is_empty() {
            continue;
        }
        let is_self = m.sender == me_peer || m.sender == client.user_id().to_string();
        turns.push((!is_self, text));
    }
    turns
}

/// Persist a conversation's in-progress draft to the in-memory backend AND the
/// DB (`conversations.draft`). `draft` empty/whitespace clears it.
fn save_chat_draft(key: i32, draft: &str) {
    let trimmed = draft.trim().to_string();
    let (backend, pool) = {
        let b = BACKEND.lock().unwrap().clone();
        let p = POOL.lock().unwrap().clone();
        (b, p)
    };
    let Some(backend) = backend else { return };
    let chat_id = {
        let mut g = backend.blocking_write();
        g.set_chat_draft(key, &trimmed)
    };
    let Some(chat_id) = chat_id else { return };
    if let Some(pool) = pool {
        let rt = runtime();
        rt.spawn(async move {
            let Some(conv_id) = sqlite::conversations::resolve_id(&pool, &chat_id)
                .await
                .ok()
                .flatten()
            else {
                return;
            };
            // Empty draft → NULL so the row has no stored draft.
            let d = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.as_str())
            };
            if let Err(e) = sqlite::conversations::set_draft(&pool, conv_id, d).await {
                tracing::warn!("[chat] set_draft({chat_id}) failed: {e}");
            }
        });
    }
}

/// Clear a conversation's draft (after a successful send): backend + DB +
/// the active working buffer.
fn clear_chat_draft(weak: slint::Weak<MainWindow>, key: i32) {
    save_chat_draft(key, "");
    if let Some(ui) = weak.upgrade() {
        ui.global::<AppState>()
            .set_active_draft(SharedString::new());
    }
}

fn send_chat_message(weak: slint::Weak<MainWindow>, key: i32, body: String, from_bot: bool) {
    if !require_approved(weak.clone()) {
        return;
    }
    let client = CLIENT.lock().unwrap().clone();
    let backend = BACKEND.lock().unwrap().clone();
    let (Some(client), Some(backend)) = (client, backend) else {
        return;
    };
    let chat_id = {
        let g = backend.blocking_read();
        g.chat_id_for(key).map(|s| s.to_string())
    };
    let Some(chat_id) = chat_id else {
        tracing::debug!("[send] no chat_id for key={key}, aborting");
        return;
    };
    let is_group = chat_id.starts_with("grp-");
    tracing::debug!(
        "[send] key={key} chat_id={chat_id} is_group={is_group} body_len={}",
        body.len()
    );

    // `@bot <question>` trigger: send the original line as-is, then in a
    // background task answer the question with the local LLM using the chat's
    // most-recent context and deliver the answer as a fresh outgoing message.
    // Bot-generated answers never re-trigger this (no infinite loop).
    if !from_bot {
        if let Some(question) = parse_bot_trigger(&body) {
            if !question.is_empty() {
                spawn_bot_reply(weak.clone(), key, chat_id.clone(), is_group, question);
            }
        }
    }

    if is_group {
        if let Some(ui) = weak.upgrade() {
            ui.global::<ChatSession>().set_send_busy(true);
        }
        let rt = runtime();
        let weak2 = weak.clone();
        rt.spawn(async move {
            tracing::debug!("[send] group message -> chat_id={chat_id}");
            match client.send_group_message(&chat_id, &body).await {
                Ok(_) => {
                    tracing::debug!("[send] group message ok");
                    touch_chat_activity(&chat_id);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak.upgrade() {
                            ui.global::<ChatSession>().set_send_busy(false);
                        }
                    });
                    CHAT_SCROLL_POS.write().unwrap().insert(key, 0.0);
                    load_chat_messages(weak2, key);
                }
                Err(e) => {
                    tracing::warn!("[send] group message FAILED: {e}");
                    let msg = e.to_string();
                    cs_set_send_status(weak, msg);
                }
            }
        });
        return;
    }

    if let Some(ui) = weak.upgrade() {
        ui.global::<ChatSession>().set_send_busy(true);
    }
    let row_peer: String = {
        backend
            .blocking_read()
            .chats
            .iter()
            .find(|r| r.key == key)
            .map(|r| r.peer_id.clone())
            .unwrap_or_default()
    };
    let me = client.peer_base58();
    let me_peers: Vec<String> = {
        let mut v: Vec<String> = Vec::new();
        if !row_peer.is_empty() && row_peer != me {
            v.push(row_peer.clone());
        }
        if chat_id.contains('|') {
            for part in chat_id.split('|') {
                if !part.is_empty() && part != me && !v.iter().any(|x| x == part) {
                    v.push(part.to_string());
                }
            }
        }
        if v.is_empty() {
            tracing::warn!("[send] no known peer for chat {chat_id}; cannot send");
        }
        v
    };
    let rt = runtime();
    let weak2 = weak.clone();
    let my_peer = client.peer_base58();
    tracing::debug!("[send] dm candidates: {me_peers:?}, me={my_peer}");
    rt.spawn(async move {
        if me_peers.is_empty() || me_peers.iter().all(|p| *p == my_peer) {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    ui.global::<ChatSession>().set_send_busy(false);
                }
                cs_set_send_status(weak, "Cannot determine peer".to_string());
            });
            return;
        }

        // Phase 1 — stage the message: one local SENDING row + a redelivery
        // queue entry per **device** of the target user, so a friend with
        // B+C clients receives it on both. Refresh the chat so the "发送中"
        // bubble appears IMMEDIATELY, before any network I/O.
        //
        // The username is free (embedded in the `dm:<username>` conversation
        // key). The **full** device fan-out list must come from the directory
        // (`dm_devices_of_username`) — the local `chats` row only carries one
        // (`row_peer`), so we cannot enumerate sibling devices locally. But we
        // fetch it exactly ONCE here and reuse it in Phase 2, saving the
        // duplicate directory round-trip the original code made.
        let primary: String = me_peers
            .iter()
            .find(|p| **p != my_peer)
            .cloned()
            .unwrap_or_default();
        let username = chat_id
            .strip_prefix("dm:")
            .map(|s| s.to_string())
            .unwrap_or_else(|| primary.clone());
        // Fan-out list from the LOCAL `devices` table (zero network). Every
        // row there is a device we've already bound/handshook for this
        // username — i.e. the full approved set from our side — so send to
        // ALL of them (no in-memory `approved` filter, which can under-count
        // and leave a friend's other devices undelivered). The locally-known
        // `primary` is always merged in. Only when local has nothing (e.g.
        // first-ever message to a fresh contact) do we fall back to the
        // directory.
        let pool = POOL.lock().unwrap().clone();
        let mut targets: Vec<String> = match pool {
            Some(pool) => sqlite::devices::peers_by_username(&pool, &username)
                .await
                .unwrap_or_default()
                .into_iter()
                .filter(|p| !p.trim().is_empty() && *p != my_peer)
                .collect(),
            None => Vec::new(),
        };
        if !primary.is_empty() && primary != my_peer && !targets.iter().any(|d| *d == primary) {
            targets.push(primary.clone());
        }
        if targets.is_empty() {
            // Last resort: directory (1 HTTP). Covers contacts not yet in our
            // local devices table.
            targets = client.dm_devices_of_username(&username);
            if targets.is_empty() && !primary.is_empty() {
                targets.push(primary.clone());
            }
        }
        let (_chat, msg_id) = match client.queue_dm_text_ex(&username, &targets, &body).await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("[send] queue_dm_text_ex failed: {e}");
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.global::<ChatSession>().set_send_busy(false);
                    }
                    cs_set_send_status(weak, format!("Send failed: {e}"));
                });
                return;
            }
        };
        touch_chat_activity(&chat_id);
        {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    ui.global::<ChatSession>().set_send_busy(false);
                }
            });
            CHAT_SCROLL_POS.write().unwrap().insert(key, 0.0);
            load_chat_messages(weak2.clone(), key);
        }

        // Phase 2 — attempt live delivery to **every** device in `targets`
        // (the same set `queue_dm_text_ex` enqueued). No further directory
        // lookup. The message row flips SENDING→SENT only once the last
        // device acks (or is given up on), driven in `deliver_dm` /
        // `redeliver_due`.
        let mut any_ok = false;
        for dev in &targets {
            tracing::debug!("[send] dm trying peer={dev}");
            match client.deliver_dm(msg_id, dev, &body).await {
                Ok(true) => {
                    any_ok = true;
                    tracing::debug!("[send] dm ok -> {dev}");
                }
                Ok(false) => {
                    tracing::info!(
                        "[send] dm to {dev} not deliverable now — queued for redelivery"
                    );
                }
                Err(e) => {
                    tracing::warn!("[send] dm to {dev} failed: {e} — will retry");
                }
            }
        }
        if any_ok {
            load_chat_messages(weak2, key);
        }
    });
}

fn toggle_discover_like(weak: slint::Weak<MainWindow>, key: i32) {
    let backend = BACKEND.lock().unwrap().clone();
    let pool = POOL.lock().unwrap().clone();
    let (Some(backend), Some(pool)) = (backend, pool) else {
        return;
    };
    let (post_id, want_liked) = {
        let mut g = backend.blocking_write();
        let (liked, _likes) = g.toggle_like(key);
        (g.post_id_for(key), liked)
    };
    let me = current_me();
    if let Some(ui) = weak.upgrade() {
        publish_to_views(&ui.global::<AppState>(), backend.clone());
    }
    if let Some(post_id) = post_id {
        let rt = runtime();
        let me_username = me.clone();
        rt.spawn(async move {
            let _ = data::persist_like_toggle(&pool, &me, post_id, want_liked).await;
            if want_liked {
                // Re-share so my friends see the updated post.
                bump_ts_and_notify(post_id).await;
                // B path: push my like back to the post's canonical owner.
                push_reaction_to_owner(
                    key,
                    chatx_core::moment::ReactionWire::Like { username: me_username },
                )
                .await;
            }
        });
    }
}

fn toggle_discover_recommend(weak: slint::Weak<MainWindow>, key: i32) {
    let backend = BACKEND.lock().unwrap().clone();
    let pool = POOL.lock().unwrap().clone();
    let (Some(backend), Some(pool)) = (backend, pool) else {
        return;
    };
    let (post_id, want_recommended) = {
        let mut g = backend.blocking_write();
        let (recommended, _recs) = g.toggle_recommend(key);
        (g.post_id_for(key), recommended)
    };
    let me = current_me();
    if let Some(ui) = weak.upgrade() {
        publish_to_views(&ui.global::<AppState>(), backend.clone());
    }
    if let Some(post_id) = post_id {
        let rt = runtime();
        let me_username = me.clone();
        rt.spawn(async move {
            let _ = data::persist_recommend_toggle(&pool, &me, post_id, want_recommended).await;
            // Propagate to my friends: bump the local copy's `timestamp` so it
            // lands past any peer's high-water cursor, then re-notify the
            // signal server under *my* peer/user. My friends' next sync round
            // will see the pointer, dial me, and pull the post over the binary
            // moment channel (existing friend-only path — no wire change).
            propagate_recommend(post_id, want_recommended).await;
            // B path: push my recommend back to the post's canonical owner.
            if want_recommended {
                push_reaction_to_owner(
                    key,
                    chatx_core::moment::ReactionWire::Recommend {
                        username: me_username,
                    },
                )
                .await;
            }
        });
    }
}

/// Bump `social_posts.timestamp` for `post_id` to now (so any syncing friend
/// whose cursor is behind us will pick the row up on its next round), then
/// notify the signal server under the current device's (user_id, peer_id).
/// Shared by every "re-share this post" event: recommend (way-up), new comment,
/// like (way-up). Fire-and-forget — a server-side failure must not roll back
/// the local action.
async fn bump_ts_and_notify(post_id: i64) {
    let pool = crate::POOL.lock().unwrap().clone();
    let Some(pool) = pool else { return };
    let new_ts = sqlite::now_ms();
    if let Err(e) = sqlite::social_feed::set_timestamp(&pool, post_id, new_ts).await {
        tracing::warn!("[moment] set_timestamp failed for {post_id}: {e}");
        return;
    }
    let client = crate::CLIENT.lock().unwrap().clone();
    if let Some(client) = client {
        let my_peer = client.peer_base58().to_string();
        let my_user = client.user_id().to_string();
        if let Err(e) = client.dir().notify_post(&my_user, &my_peer, new_ts) {
            tracing::warn!("[moment] notify_post failed: {e} (user={my_user}, peer={my_peer}, ts={new_ts})");
            return;
        }
        tracing::debug!("[moment] notify -> server: user={my_user} peer={my_peer} ts={new_ts}");
    }
}

/// No-op when `want_recommended` is false — we only (re-)share on the way up.
async fn propagate_recommend(post_id: i64, want_recommended: bool) {
    if !want_recommended {
        return;
    }
    bump_ts_and_notify(post_id).await;
}

/// B path: push a viewer reaction (like / recommend / comment) back to the
/// post's canonical owner so it's aggregated into their canonical copy.
/// `key` is the local UI key of the post; the owner peer + immutable `post_uid`
/// are read from the in-memory row. Early-returns (no-op) when the post is
/// locally created (I'm the owner), the owner is unknown, or the owner is me.
async fn push_reaction_to_owner(key: i32, reaction: chatx_core::moment::ReactionWire) {
    let backend = BACKEND.lock().unwrap().clone();
    let Some(backend) = backend else { return };
    let (owner_peer, post_uid) = {
        let g = backend.blocking_read();
        match g.discover.iter().find(|r| r.key == key) {
            Some(r) => (r.source_peer_id.clone(), r.post_uid),
            None => return,
        }
    };
    let Some(owner_peer) = owner_peer.filter(|p| !p.is_empty()) else { return };
    if post_uid == 0 {
        return;
    }
    let Some(client) = crate::CLIENT.lock().unwrap().clone() else { return };
    if client.peer_base58() == owner_peer {
        return; // I'm the canonical owner — nothing to push back.
    }
    let _ = client.request_post_react(&owner_peer, post_uid, reaction).await;
}

/// Build the core-layer React handler. Invoked from `chatx_core::moment` when
/// a friend's reaction (like / recommend / comment) is applied to a post we
/// own: re-broadcast to our friends (bump ts + notify the signal server) and
/// refresh the feed views so the counts/badges update in place.
fn react_handler(weak: slint::Weak<MainWindow>) -> chatx_core::moment::ReactHandler {
    use std::future::Future;
    use std::pin::Pin;
    Arc::new(move |post_id: i64, _username: &str| -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let weak2 = weak.clone();
        Box::pin(async move {
            bump_ts_and_notify(post_id).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = weak2.upgrade() else { return };
                let Some(backend) = BACKEND.lock().unwrap().clone() else { return };
                let state = ui.global::<AppState>();
                publish_to_views(&state, backend);
            });
        })
    })
}

fn layout_my_notes(notes: &[data::NoteRowData]) -> Vec<NoteRow> {
    // Column geometry / per-card heights are handled entirely in Slint: a
    // single-column `ScrollView` + `VerticalLayout` sizes each card to its
    // content's own preferred height, so the body never gets clipped and the
    // scroll range always reaches the last card's action bar. We only project
    // the stored notes into UI rows (preserving newest-first order).
    notes
        .iter()
        .map(|n| NoteRow {
            id: n.key,
            content: SharedString::from(n.content.clone()),
            created_label: SharedString::from(fmt_time(n.created_at)),
        })
        .collect()
}

fn publish_my_notes(state: &AppState, backend: &ArcBackend) {
    let notes = backend.blocking_read().notes.clone();
    let rows = layout_my_notes(&notes);
    state.set_my_notes(slint::ModelRc::new(slint::VecModel::from(rows)));
}

fn refresh_my_notes(weak: slint::Weak<MainWindow>) {
    let pool = POOL.lock().unwrap().clone();
    let backend = BACKEND.lock().unwrap().clone();
    let Some(backend) = backend else {
        return;
    };
    let me = current_me();
    if me.is_empty() {
        return;
    }
    let Some(pool) = pool else {
        return;
    };
    let rt = runtime();
    rt.spawn(async move {
        let me_id = sqlite::users::get_by_username(&pool, &me)
            .await
            .ok()
            .flatten()
            .map(|u| u.id)
            .unwrap_or(0);
        let stored = sqlite::notes::list_notes(&pool, me_id)
            .await
            .unwrap_or_default();
        let _ = slint::invoke_from_event_loop(move || {
            {
                let mut g = backend.blocking_write();
                for n in stored {
                    let key = g.key_for_note(n.id);
                    if !g.notes.iter().any(|x| x.note_id == n.id) {
                        g.notes.push(data::NoteRowData {
                            key,
                            note_id: n.id,
                            content: n.content,
                            created_at: n.created_at,
                        });
                    }
                }
            }
            if let Some(ui) = weak.upgrade() {
                publish_my_notes(&ui.global::<AppState>(), &backend);
            }
        });
    });
}

fn save_my_note(weak: slint::Weak<MainWindow>, content: String) {
    let pool = POOL.lock().unwrap().clone();
    let backend = BACKEND.lock().unwrap().clone();
    let (Some(pool), Some(backend)) = (pool, backend) else {
        return;
    };
    let me = current_me();
    if me.is_empty() || content.trim().is_empty() {
        return;
    }
    let rt = runtime();
    rt.spawn(async move {
        let me_id = match sqlite::users::get_by_username(&pool, &me).await {
            Ok(Some(u)) => u.id,
            Ok(None) | Err(_) => {
                show_app_error(weak.clone(), String::from("Failed to save note"));
                return;
            }
        };
        let created = match sqlite::notes::create_note(&pool, me_id, &content).await {
            Ok(n) => n,
            Err(_) => {
                show_app_error(weak.clone(), String::from("Failed to save note"));
                return;
            }
        };
        let _ = slint::invoke_from_event_loop(move || {
            {
                let mut g = backend.blocking_write();
                let now = created.updated_at.unwrap_or(created.created_at);
                let key = g.key_for_note(created.id);
                g.notes.insert(
                    0,
                    data::NoteRowData {
                        key,
                        note_id: created.id,
                        content: created.content,
                        created_at: now,
                    },
                );
            }
            if let Some(ui) = weak.upgrade() {
                publish_my_notes(&ui.global::<AppState>(), &backend);
            }
            show_app_notice(weak, String::from("Note saved"), true);
        });
    });
}

fn delete_my_note(weak: slint::Weak<MainWindow>, key: i32) {
    let pool = POOL.lock().unwrap().clone();
    let backend = BACKEND.lock().unwrap().clone();
    let (Some(pool), Some(backend)) = (pool, backend) else {
        return;
    };
    let note_id = { backend.blocking_read().note_id_for(key) };
    let Some(note_id) = note_id else {
        return;
    };
    {
        let mut g = backend.blocking_write();
        g.notes.retain(|n| n.note_id != note_id);
    }
    let rt = runtime();
    rt.spawn(async move {
        let _ = sqlite::notes::delete_note(&pool, note_id).await;
    });
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            publish_my_notes(&ui.global::<AppState>(), &backend);
        }
    });
}

fn copy_note_to_clipboard(text: String) {
    #[cfg(target_os = "android")]
    {
        let _ = text;
    }
    #[cfg(not(target_os = "android"))]
    if let Ok(mut cb) = arboard::Clipboard::new() {
        let _ = cb.set_text(text);
    }
}
// ─────────────── Share / publish moment helpers ──────────────────────────
/// Open + start the camera and pump preview frames into `CameraState.preview`.
/// Idempotent: if the camera is already running, the sinks are simply
/// re-installed. Runs on the UI thread (same as the QR scanner); Apple's
/// TCC prompt is a system modal, so a brief UI pause matches platform
/// convention.
fn start_camera_capturer(weak: slint::Weak<MainWindow>) {
    if let Some(ui) = weak.upgrade() {
        let st = ui.global::<CameraState>();
        st.set_capturing(false);
        st.set_last_captured(SharedString::new());
        st.set_preview(slint::Image::default());
        st.set_status(SharedString::from("Starting camera…"));
    }

    CAMERA.with(|slot| {
        if slot.borrow().is_none() {
            *slot.borrow_mut() = Some(Camera::new());
        }
        let mut guard = slot.borrow_mut();
        let cam = guard.as_mut().expect("cap camera inited");

        // Install the photo-capture sink (result delivered async via the
        // platform shim after `capture()`).
        {
            let weak = weak.clone();
            cam.set_capture_sink(move |res: camera::CaptureResult| {
                let wk = weak.clone();
                let wk2 = weak.clone();
                match res {
                    Ok(path) => {
                        tracing::debug!("[cap] capture saved → {path}");
                        append_moment_media(wk.clone(), path);
                        on_cap_done(wk2);
                    }
                    Err(err) => {
                        tracing::warn!("[cap] capture failed: {err}");
                        set_cap_status(wk.clone(), format!("Failed to take photo: {err}"));
                        on_cap_done(wk2);
                    }
                }
            });
        }

        // Install the preview-frame sink (fires on every frame; build the
        // Slint image inside the event-loop hop since `SlintImage` is not
        // Send).
        {
            let weak3 = weak.clone();
            cam.set_frame_sink(move |bytes: &[u8], w: u32, h: u32, fmt: u32| {
                if w == 0 || h == 0 {
                    return;
                }
                let data = bytes.to_vec();
                let wk = weak3.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = wk.upgrade() else {
                        return;
                    };
                    let st = ui.global::<CameraState>();
                    st.set_preview(make_preview_image(&data, w, h, fmt));
                    // First real frame means "camera is up" — clear the
                    // startup status only if it's still the initial value.
                    if st.get_status() == "Starting camera…" {
                        st.set_status(SharedString::new());
                    }
                });
            });
        }

        match cam.start() {
            Ok(()) => {
                tracing::debug!("[cap] camera running");
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.global::<CameraState>().set_status(SharedString::new());
                    }
                });
            }
            Err(err) => {
                tracing::warn!("[cap] start failed: {err}");
                set_cap_status(weak, format!("Failed to start camera: {err}"));
            }
        }
        let _ = guard;
    });
}

fn set_cap_status(weak: slint::Weak<MainWindow>, msg: String) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            ui.global::<CameraState>()
                .set_status(SharedString::from(msg));
        }
    });
}

fn on_cap_done(weak: slint::Weak<MainWindow>) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            ui.global::<CameraState>().set_capturing(false);
        }
    });
}

/// Trigger a still capture (the camera session is expected to already be
/// running). Re-entry is gated in the UI by `CameraState.capturing`
/// (the shutter TouchArea checks `!capturing`), which is set true here and
/// cleared again by [`on_cap_done`] when the async result lands.
fn trigger_photo_capture(weak: slint::Weak<MainWindow>) {
    if let Some(ui) = weak.upgrade() {
        ui.global::<CameraState>().set_capturing(true);
    }
    let res: Option<Result<(), String>> = CAMERA.with(|slot| match slot.borrow_mut().as_mut() {
        Some(c) => Some(c.capture()),
        None => None,
    });
    match res {
        Some(Ok(())) => {
            // Result arrives asynchronously: Apple via the Swift shim, desktop
            // on the next preview frame. Both land in the capture sink, which
            // calls `on_cap_done` to clear `capturing`.
        }
        Some(Err(e)) => {
            on_cap_done(weak.clone());
            set_cap_status(weak, format!("Failed to take photo: {e}"));
        }
        None => {
            on_cap_done(weak.clone());
            set_cap_status(weak, "Camera not started".to_string());
        }
    }
}

fn stop_camera_capturer(weak: slint::Weak<MainWindow>) {
    // Stop the camera session + close overlay + clear the draft.
    CAMERA.with(|slot| {
        if let Some(cam) = slot.borrow_mut().as_mut() {
            cam.stop();
        }
    });
    reset_moment_draft();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            let st = ui.global::<AppState>();
            let mut nav = st.get_nav_state();
            nav.global_overlay = GlobalOverlayType::None;
            st.set_nav_state(nav);
            let ms = ui.global::<MomentState>();
            ms.set_title(SharedString::new());
            ms.set_content(SharedString::new());
            ms.set_status(SharedString::new());
            ms.set_publishing(false);
            ms.set_media(slint::ModelRc::new(slint::VecModel::from(
                Vec::<SlintImage>::new(),
            )));
        }
    });
}

/// Top-right "Finish": close the camera overlay + push the publish page.
fn finish_camera_and_open_publish(weak: slint::Weak<MainWindow>) {
    // We stop the camera session (preview stops), but keep MOMENT_MEDIA
    // populated so the publish page sees the draft.
    CAMERA.with(|slot| {
        if let Some(cam) = slot.borrow_mut().as_mut() {
            cam.stop();
        }
    });
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            let st = ui.global::<AppState>();
            let mut nav = st.get_nav_state();
            nav.global_overlay = GlobalOverlayType::None;
            st.set_nav_state(nav);
            push_sub_history(
                &st,
                SubPageEntry {
                    page: SubPageType::AddMoment,
                    payload: 0,
                },
            );
        }
    });
}

/// Append a saved photo path to the draft + refresh the UI thumbnails.
fn append_moment_media(weak: slint::Weak<MainWindow>, path: String) {
    {
        let mut m = MOMENT_MEDIA.lock().unwrap();
        if m.len() >= 9 {
            // Cap; drop the newest (we keep the first 9).
            tracing::debug!("[moment] draft already has 9 photos; ignoring {path}");
        } else {
            m.push(path.clone());
        }
    }
    refresh_moment_media_ui(weak);
}

fn remove_moment_media(weak: slint::Weak<MainWindow>, i: i32) {
    {
        let mut m = MOMENT_MEDIA.lock().unwrap();
        if i < 0 || (i as usize) >= m.len() {
            return;
        }
        let removed = m.remove(i as usize);
        delete_draft_scrap(&removed);
    }
    refresh_moment_media_ui(weak);
}

fn delete_draft_scrap(path: &str) {
    let p = std::path::Path::new(path);
    if p.starts_with(std::env::temp_dir()) {
        let _ = std::fs::remove_file(p);
    }
    // anything else: user's file — leave it untouched.
}

fn reset_moment_draft() {
    let paths: Vec<String> = {
        let mut m = MOMENT_MEDIA.lock().unwrap();
        std::mem::take(&mut *m)
    };
    for p in &paths {
        delete_draft_scrap(p);
    }
}

/// Republish `MOMENT_MEDIA` as a `[image]` model on `MomentState.media`.
/// The Slint `Image` objects are not `Send`, so each is loaded inside the
/// event-loop hop.
fn refresh_moment_media_ui(weak: slint::Weak<MainWindow>) {
    let paths = MOMENT_MEDIA.lock().unwrap().clone();
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        let imgs: Vec<SlintImage> = paths
            .iter()
            .filter_map(|p| SlintImage::load_from_path(std::path::Path::new(p)).ok())
            .collect();
        ui.global::<MomentState>()
            .set_media(slint::ModelRc::new(slint::VecModel::from(imgs)));
    });
}

/// Called by the `album` backend (from whatever thread the picker
/// finished on) with the list of photo paths the user selected. Empty ⇒
/// cancel / nothing picked.
fn on_moment_photos_selected(paths: Vec<String>) {
    if paths.is_empty() {
        tracing::debug!("[moment] empty selection (cancelled)");
        if PICKING_AVATAR.load(std::sync::atomic::Ordering::SeqCst) {
            PICKING_AVATAR.store(false, std::sync::atomic::Ordering::SeqCst);
            let weak = match call::weak_window() {
                Some(w) => w,
                None => return,
            };
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    ui.global::<EditProfileState>().set_avatar_picking(false);
                }
            });
        }
        return;
    }
    // Avatar pick (EditProfile) takes priority: the picker was armed for the
    // avatar, so route the first chosen photo to the avatar draft and clear
    // the flag so any later picks fall back to the moment flow.
    if PICKING_AVATAR.load(std::sync::atomic::Ordering::SeqCst) {
        PICKING_AVATAR.store(false, std::sync::atomic::Ordering::SeqCst);
        let weak = match call::weak_window() {
            Some(w) => w,
            None => return,
        };
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            let es = ui.global::<EditProfileState>();
            es.set_avatar_draft_path(SharedString::from(paths[0].clone()));
            let img =
                slint::Image::load_from_path(std::path::Path::new(&paths[0])).unwrap_or_default();
            es.set_avatar_draft_image(img);
            es.set_avatar_picking(false);
        });
        return;
    }
    {
        let mut m = MOMENT_MEDIA.lock().unwrap();
        for p in paths {
            if m.len() >= 9 {
                break;
            }
            m.push(p);
        }
    }
    let weak = match call::weak_window() {
        Some(w) => w,
        None => return,
    };
    refresh_moment_media_ui(weak);
}

/// Called by MomentState on_publish. Validates the draft, persists the post
/// to sqlite (creating a `social_posts` row), then pops the subpage.
fn publish_moment(weak: slint::Weak<MainWindow>) {
    let pool = POOL.lock().unwrap().clone();
    let backend = BACKEND.lock().unwrap().clone();
    let (Some(pool), Some(backend)) = (pool, backend) else {
        set_moment_status(
            weak.clone(),
            "Not signed in or backend not ready".to_string(),
        );
        return;
    };
    let me = current_me();
    if me.is_empty() {
        set_moment_status(weak.clone(), "Not signed in".to_string());
        return;
    }
    // Read the draft (copy out before async work).
    let title = {
        if let Some(ui) = weak.upgrade() {
            ui.global::<MomentState>().get_title().to_string()
        } else {
            String::new()
        }
    };
    let content = {
        if let Some(ui) = weak.upgrade() {
            ui.global::<MomentState>().get_content().to_string()
        } else {
            String::new()
        }
    };
    let media_paths: Vec<String> = MOMENT_MEDIA.lock().unwrap().clone();
    if title.trim().is_empty() && content.trim().is_empty() && media_paths.is_empty() {
        set_moment_status(
            weak.clone(),
            "Add at least a title, body, or a photo".to_string(),
        );
        return;
    }
    set_moment_status(weak.clone(), "Publishing…".to_string());
    if let Some(ui) = weak.upgrade() {
        ui.global::<MomentState>().set_publishing(true);
    }

    let rt = runtime();
    let weak2 = weak.clone();
    rt.spawn(async move {
        // Resolve me_id + my display name (denormalized into the post).
        let (me_id, my_name) = match sqlite::users::get_by_username(&pool, &me).await {
            Ok(Some(u)) => (
                u.id,
                u.nickname
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| u.username.clone().filter(|s| !s.trim().is_empty()))
                    .unwrap_or_else(|| me.clone()),
            ),
            _ => {
                set_moment_status(weak2.clone(), "Failed to look up user".to_string());
                if let Some(ui) = weak2.upgrade() {
                    ui.global::<MomentState>().set_publishing(false);
                }
                return;
            }
        };
        // Compose the body: title + content.
        let mut body = String::new();
        if !title.trim().is_empty() {
            body.push_str(title.trim());
            if !content.trim().is_empty() {
                body.push('\n');
            }
        }
        if !content.trim().is_empty() {
            body.push_str(content.trim());
        }
        // Move the chosen media into the persistent post store under
        // CHATX_HOME before persisting the post so the rows never point at
        // temp files that the OS may clean.
        let store_group = format!("p_{}", (sqlite::new_id() & 0x7fff_ffff_ffff) as u64);
        let mut stored_media: Vec<String> = Vec::with_capacity(media_paths.len());
        let mut stored_previews: Vec<String> = Vec::with_capacity(media_paths.len());
        let mut any_failed = false;
        for (i, src) in media_paths.iter().enumerate() {
            match camera::posts::store_original(
                std::path::Path::new(src),
                &store_group,
                (i + 1) as u32,
            ) {
                Ok(p) => {
                    let stored = p.to_string_lossy().into_owned();
                    // Fall back to the original as its own preview when the
                    // format is not decodable (e.g. HEIC), so the index in
                    // `stored_previews` matches `stored_media`.
                    let preview = match camera::posts::make_preview(
                        std::path::Path::new(src),
                        &store_group,
                        (i + 1) as u32,
                    ) {
                        Ok(pv) => pv.to_string_lossy().into_owned(),
                        Err(_) => stored.clone(),
                    };
                    stored_media.push(stored);
                    stored_previews.push(preview);
                }
                Err(e) => {
                    tracing::warn!("[moment] store_original failed for {src}: {e}");
                    any_failed = true;
                }
            }
        }
        if any_failed && stored_media.is_empty() {
            set_moment_status(weak2.clone(), "Failed to save photos".to_string());
            if let Some(ui) = weak2.upgrade() {
                ui.global::<MomentState>().set_publishing(false);
            }
            return;
        }
        let media_json = serde_json::to_string(&stored_media).unwrap_or_default();
        let preview_json = if !stored_previews.is_empty() {
            Some(serde_json::to_string(&stored_previews).unwrap_or_default())
        } else {
            None
        };
        let created = match sqlite::social_feed::create_post(
            &pool,
            me_id,
            Some(my_name.as_str()),
            Some(body.as_str()),
            Some(media_json.as_str()),
            preview_json.as_deref(),
            0,
            sqlite::now_ms(),
        )
        .await
        {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("[moment] create_post failed: {e}");
                set_moment_status(weak2.clone(), "Publish failed".to_string());
                if let Some(ui) = weak2.upgrade() {
                    ui.global::<MomentState>().set_publishing(false);
                }
                return;
            }
        };
        // Mint the post's immutable cross-device identity and record the
        // canonical owner (our own device) so viewers can later dial us back
        // for a `React`. Both are carried on the wire to every friend.
        let post_uid = sqlite::new_id();
        let my_peer = crate::CLIENT.lock().unwrap().as_ref().map(|c| c.peer_base58().to_string());
        if let Err(e) = sqlite::social_feed::set_post_uid(&pool, created.id, post_uid).await {
            tracing::warn!("[moment] set_post_uid on publish failed: {e}");
        }
        if let Some(peer) = &my_peer {
            if let Err(e) = sqlite::social_feed::set_source_peer(&pool, created.id, peer).await {
                tracing::warn!("[moment] set_source_peer on publish failed: {e}");
            }
        }
        // Fire-and-forget notification to the signal server so friends can
        // learn about this new post (and sync it from us over the binary
        // moment channel). Failure here does NOT roll back the local publish.
        let client = crate::CLIENT.lock().unwrap().clone();
        if let Some(client) = client {
            let my_peer = client.peer_base58().to_string();
            let my_user = client.user_id().to_string();
            let created_ts = created.timestamp;
            let _ = client.dir().notify_post(&my_user, &my_peer, created_ts);
            tracing::debug!(
                "[moment] notify_post -> server: user={my_user} peer={my_peer} ts={created_ts}"
            );
        }
        let _ = slint::invoke_from_event_loop(move || {
            // Insert the new row at the front of discover.
            let my_nickname = if let Some(ui) = weak2.upgrade() {
                ui.global::<AppState>().get_nickname().to_string()
            } else {
                String::new()
            };
            {
                let mut g = backend.blocking_write();
                let key = g.key_for_post(created.id);
                // Cover = preview (small) for the card; the detail view loads
                // the full-resolution original from `media_urls` separately.
                let cover = stored_previews
                    .first()
                    .cloned()
                    .or_else(|| stored_media.first().cloned())
                    .unwrap_or_default();
                let row = data::DiscoverRow {
                    key,
                    post_id: created.id,
                    title: body,
                    author: my_nickname,
                    likes: 0,
                    liked: false,
                    recommends: 0,
                    recommended: false,
                    comments: 0,
                    source_peer_id: None, // locally created — I'm the owner
                    post_uid,
                    cover,
                };
                g.discover.insert(0, row);
            }
            if let Some(ui) = weak2.upgrade() {
                publish_to_views(&ui.global::<AppState>(), backend.clone());
                // Reset the draft state — otherwise `publishing` stays true and
                // the next time the user opens the publish page it's stuck in
                // "Publishing..." with a disabled button.
                let ms = ui.global::<MomentState>();
                ms.set_title(SharedString::new());
                ms.set_content(SharedString::new());
                ms.set_status(SharedString::new());
                ms.set_publishing(false);
                let empty: Vec<SlintImage> = Vec::new();
                ms.set_media(slint::ModelRc::new(slint::VecModel::from(empty)));
                // Pop the publish subpage.
                let st = ui.global::<AppState>();
                pop_sub_history(&st);
            }
            // Reset the draft: clears MOMENT_MEDIA and removes the temp-dir
            // sources (persistent copies already live in the post store).
            reset_moment_draft();
        });
    });
}

fn set_moment_status(weak: slint::Weak<MainWindow>, msg: String) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            ui.global::<MomentState>()
                .set_status(SharedString::from(msg));
        }
    });
}

fn moment_remove_photo(i: i32) {
    // `MOMENT_MEDIA` is the source of truth; the UI refresh needs a window.
    // Reuse the static `MainWindow` weak handle that `call.rs` already
    // installs at app start (so we don't have to thread `weak` through
    // the TouchArea callback).
    let weak = match call::weak_window() {
        Some(w) => w,
        None => return,
    };
    remove_moment_media(weak, i);
}

fn delete_contact(weak: slint::Weak<MainWindow>, key: i32) {
    let backend = BACKEND.lock().unwrap().clone();
    let Some(backend) = backend else {
        return;
    };
    // Capture the row before it is dropped so we can clean up sqlite in the
    // async arm — `friendships`, `fr_requests`, and any stale `users` row
    // would otherwise resurrect on the next launch.
    let row_opt: Option<(i64, String, String)> = {
        let g = backend.blocking_read();
        g.contacts
            .iter()
            .find(|c| c.key == key)
            .map(|c| (c.user_id, c.peer_id.clone(), c.name.clone()))
    };
    {
        let mut g = backend.blocking_write();
        g.remove_contact(key);
    }
    if let (Some((user_id, peer_id, _name)), Some(pool)) = (row_opt, POOL.lock().unwrap().clone()) {
        let me = current_me();
        // The `fr_requests` table stores libp2p base58 peer ids (not usernames),
        // so clear it using my own peer id on the "me" side.
        let my_peer = CLIENT
            .lock()
            .unwrap()
            .clone()
            .map(|c| c.peer_base58())
            .unwrap_or_default();
        let rt = runtime();
        rt.spawn(async move {
            let Ok(Some(me_row)) = sqlite::users::get_by_username(&pool, &me).await else {
                return;
            };
            let _ = sqlite::social::remove(&pool, me_row.id, user_id).await;
            if !my_peer.is_empty() {
                let _ = sqlite::social::frq_clear_between(&pool, &my_peer, &peer_id).await;
            }
        });
    }
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            publish_to_views(&ui.global::<AppState>(), backend);
        }
    });
}

fn delete_chat(weak: slint::Weak<MainWindow>, key: i32) {
    let backend = BACKEND.lock().unwrap().clone();
    let pool = POOL.lock().unwrap().clone();
    let (Some(pool), Some(backend)) = (pool, backend) else {
        return;
    };
    // Capture the string chat id before the in-memory row is dropped — it is the
    // key that ties the UI row to its sqlite `conversations` record.
    let chat_id = {
        let g = backend.blocking_read();
        g.chat_id_for(key).map(|s| s.to_string())
    };
    {
        let mut g = backend.blocking_write();
        g.remove_chat(key);
    }
    if let Some(chat_id) = chat_id {
        let rt = runtime();
        rt.spawn(async move {
            match sqlite::conversations::resolve_id(&pool, &chat_id).await {
                Ok(Some(conv_id)) => {
                    // Messages reference the conversation (FK, no CASCADE), so
                    // clear them before removing the parent row.
                    let _ = sqlx::query("DELETE FROM messages WHERE conversation_id = ?1")
                        .bind(conv_id)
                        .execute(&*pool)
                        .await;
                    let _ = sqlite::conversations::delete(&pool, conv_id).await;
                }
                Ok(None) => {}
                Err(e) => tracing::warn!("[delete_chat] resolve conversation failed: {e}"),
            }
            // Groups live in `groups`/`group_members` too; the chat id is
            // `grp-<id>`, so clean up that row as well (idempotent for DMs).
            if let Some(num) = chat_id.strip_prefix("grp-") {
                if let Ok(id) = num.parse::<i64>() {
                    if let Err(e) = sqlite::groups::delete(&pool, id).await {
                        tracing::warn!("[delete_chat] delete group failed: {e}");
                    }
                }
            }
        });
    }
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            publish_to_views(&ui.global::<AppState>(), backend);
        }
    });
}

/// Load the ChatSetting page state for the open group: its name, my nickname
/// in the group, and the pin flag. `key` is the open chat's UI key; on
/// success the values are pushed onto `GroupState` (which mirrors them into the
/// edit buffers once `loaded` flips true).
fn load_group_settings(weak: slint::Weak<MainWindow>, key: i32) {
    // Reset the prior page's draft so the page starts clean.
    if let Some(ui) = weak.upgrade() {
        let gs = ui.global::<GroupState>();
        gs.set_pinned(false);
        gs.set_group_name(SharedString::new());
        gs.set_my_nickname(SharedString::new());
        gs.set_loaded(false);
    }
    let backend = BACKEND.lock().unwrap().clone();
    let pool = POOL.lock().unwrap().clone();
    let (Some(backend), Some(pool)) = (backend, pool) else {
        return;
    };
    let chat_id: Option<String> = {
        backend
            .blocking_read()
            .chat_id_for(key)
            .map(|s| s.to_string())
    };
    let Some(chat_id) = chat_id else {
        return;
    };
    // Resolve the numeric group id (grp-<num>) so we can read `groups.name`
    // and my `group_members` nickname.
    let num = match chat_id.strip_prefix("grp-") {
        Some(n) => n.parse::<i64>().ok(),
        None => None,
    };
    let me_peer = current_me();
    let rt = runtime();
    let weak2 = weak.clone();
    // Snapshot the in-memory chat title so we can use it as a fallback when
    // `groups.name` is empty (older groups predate `persist_group`).
    let in_mem_title: Option<String> = {
        backend
            .blocking_read()
            .chats
            .iter()
            .find(|r| r.key == key)
            .map(|r| r.title.clone())
    };
    rt.spawn(async move {
        let mut name = String::new();
        let mut nickname = String::new();
        let mut pinned = false;
        if let Some(num) = num {
            if let Ok(Some(g)) = sqlite::groups::get(&pool, num).await {
                name = g.name.clone();
            }
            // If this group was created before the `groups` row existed (legacy),
            // lazily create one from the in-memory title so future renames &
            // re-opens work consistently.
            if name.is_empty() {
                if let Some(seed) = in_mem_title.clone() {
                    name = seed.clone();
                    let me_id = match sqlite::users::get_by_username(&pool, &me_peer).await {
                        Ok(Some(u)) => u.id,
                        _ => 0,
                    };
                    let my_libp2p = client_peer();
                    if let Err(e) = sqlite::groups::create(&pool, num, &seed, me_id, None).await {
                        tracing::warn!("[load_group_settings] groups.create({num}) failed: {e}");
                    }
                    if !my_libp2p.is_empty() {
                        let _ = sqlite::groups::add_member(
                            &pool,
                            num,
                            &my_libp2p,
                            sqlite::groups::ROLE_OWNER,
                        )
                        .await;
                    }
                }
            }
            // My nickname in this group: prefer the group-member row keyed by
            // my libp2p peer id; if unknown, fall back to my account nickname.
            let my_libp2p_peer = client_peer();
            if let Ok(members) = sqlite::groups::list_members(&pool, num).await {
                if let Some(m) = members.iter().find(|m| m.peer_id == my_libp2p_peer) {
                    if let Some(nk) = m.nickname.clone().filter(|s| !s.is_empty()) {
                        nickname = nk;
                    }
                }
            }
            if nickname.is_empty() {
                if let Ok(Some(u)) = sqlite::users::get_by_username(&pool, &me_peer).await {
                    nickname = u
                        .nickname
                        .clone()
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| me_peer.clone());
                }
            }
        }
        // Pin flag comes from the conversation row keyed by the string chat id.
        if let Ok(Some(conv_id)) = sqlite::conversations::resolve_id(&pool, &chat_id).await {
            if let Ok(Some(c)) = sqlite::conversations::get(&pool, conv_id).await {
                pinned = c.is_pinned;
            }
        }
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak2.upgrade() {
                let gs = ui.global::<GroupState>();
                gs.set_pinned(pinned);
                gs.set_group_name(SharedString::from(name));
                gs.set_my_nickname(SharedString::from(nickname));
                gs.set_loaded(true);
            }
        });
    });
}

/// Refresh the inline "group members" icon strip on the settings page: load
/// the current members of group chat `key` and push avatars + names onto
/// `GroupState.members`. Called when the page first loads and after a
/// successful add, so the strip always mirrors the group.
///
/// The authoritative member list is the core client's in-memory `Group`
/// (it sees every member added via `create_group` / `add_member`, including
/// ones not yet persisted to sqlite). We fall back to the sqlite
/// `group_members` table only when the core doesn't currently hold the group
/// (e.g. pre-reconnect), and sync the table to the core set so future reads
/// work.
fn refresh_group_members(weak: slint::Weak<MainWindow>, key: i32) {
    let client = CLIENT.lock().unwrap().clone();
    let pool = POOL.lock().unwrap().clone();
    let backend = BACKEND.lock().unwrap().clone();
    let (Some(client), Some(pool), Some(backend)) = (client, pool, backend) else {
        return;
    };
    let chat_id = backend
        .blocking_read()
        .chat_id_for(key)
        .map(|s| s.to_string());
    let chat_id = match chat_id {
        Some(c) => c,
        None => return,
    };
    let num = match chat_id
        .strip_prefix("grp-")
        .and_then(|n| n.parse::<i64>().ok())
    {
        Some(n) => n,
        None => {
            // Not a group: clear any stale strip.
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    ui.global::<GroupState>().set_members(slint::ModelRc::new(
                        slint::VecModel::from(Vec::<GroupMemberRow>::new()),
                    ));
                }
            });
            return;
        }
    };
    let me_peer = client_peer();
    // Snapshot the in-memory contacts so we can (a) pull each member's avatar
    // from the known contact rows and (b) build the "still-to-add" candidate
    // list.
    let contacts: Vec<(String, String, String)> = backend
        .blocking_read()
        .contacts
        .iter()
        .map(|c| (c.peer_id.clone(), c.name.clone(), c.image.clone()))
        .collect();
    let rt = runtime();
    let weak2 = weak.clone();
    rt.spawn(async move {
        // Resolve the authoritative member peer ids: the core client's
        // in-memory group (source of truth) if present, otherwise the sqlite
        // `group_members` table. Scope the guard tightly so it is dropped
        // before any `.await` (MutexGuard is !Send).
        let core_peer_ids: Option<Vec<String>> = {
            CLIENT
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|c| c.get_group(&chat_id))
                .map(|g| g.member_ids())
        };
        let from_core = core_peer_ids
            .clone()
            .map(|v| !v.is_empty())
            .unwrap_or(false);
        let member_peers: Vec<String> = if let Some(ids) = core_peer_ids {
            ids
        } else {
            match sqlite::groups::list_members(&pool, num).await {
                Ok(members) => members.into_iter().map(|m| m.peer_id).collect(),
                Err(_) => Vec::new(),
            }
        };
        // If the core held the group, mirror its members into sqlite so the
        // table (and the "already in" guard) stays consistent across restarts.
        if from_core {
            let all: Vec<String> = member_peers.clone();
            let my = me_peer.clone();
            if sqlite::groups::get(&pool, num)
                .await
                .ok()
                .flatten()
                .is_none()
            {
                if let Ok(Some(u)) = sqlite::users::get_by_username(&pool, &my).await {
                    let _ = sqlite::groups::create(&pool, num, &chat_id, u.id, None).await;
                }
            }
            for p in &all {
                let role = if *p == my {
                    sqlite::groups::ROLE_OWNER
                } else {
                    sqlite::groups::ROLE_MEMBER
                };
                let _ = sqlite::groups::add_member(&pool, num, p, role).await;
            }
        }
        // Resolve each member's name + avatar from the signaling server
        // (peer_id → device → user → profile) — the source of truth, which
        // works even for members who are not one of my local contacts. We
        // still keep the local contact list for the candidate list below and
        // as an avatar fallback.
        let member_set: std::collections::HashSet<&str> =
            member_peers.iter().map(String::as_str).collect();
        // Per-group nicknames (the "name within this group" override). Read from
        // the sqlite `group_members` table — the same authoritative source the
        // sender writes and `handle_group_meta` syncs (mirroring how the group
        // *name* is displayed from `groups.name`). Reading core's in-memory
        // `Group.nicknames` here would miss groups the receiver never loaded
        // into core, which is why synced nicknames didn't show before.
        let group_nicknames: std::collections::BTreeMap<String, String> =
            match sqlite::groups::list_members(&pool, num).await {
                Ok(members) => members
                    .into_iter()
                    .filter_map(|m| {
                        let nick = m.nickname?;
                        if nick.trim().is_empty() {
                            None
                        } else {
                            Some((m.peer_id, nick))
                        }
                    })
                    .collect(),
                Err(_) => std::collections::BTreeMap::new(),
            };
        let mut raws: Vec<(String, Option<String>, Option<Vec<u8>>, bool, String)> = Vec::new();
        for peer in &member_peers {
            let (srv_name, bytes) = resolve_member_profile_client(&client, peer).await;
            // Local contact (if any) as a fast avatar + name fallback.
            let local = contacts.iter().find(|(p, _, _)| p == peer);
            // Priority: per-group nickname override > global profile > local
            // contact > raw peer id.
            let name = group_nicknames
                .get(peer)
                .filter(|n| !n.trim().is_empty())
                .cloned()
                .or_else(|| (!srv_name.is_empty()).then(|| srv_name))
                .or_else(|| local.map(|(_, n, _)| n.clone()))
                .unwrap_or_else(|| peer.clone());
            let path = local.and_then(|(_, _, img)| (!img.is_empty()).then(|| img.clone()));
            raws.push((name, path, bytes, peer == &me_peer, peer.clone()));
        }
        // Candidates = contacts not yet a member and not myself.
        let candidates: Vec<(String, String, Option<String>)> = contacts
            .into_iter()
            .filter(|(p, _, _)| !member_set.contains(p.as_str()) && *p != me_peer)
            .map(|(p, n, img)| (p, n, (!img.is_empty()).then_some(img)))
            .collect::<Vec<_>>();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak2.upgrade() {
                let built: Vec<GroupMemberRow> = raws
                    .into_iter()
                    .map(|(name, path, bytes, is_self, peer)| GroupMemberRow {
                        name: SharedString::from(name.clone()),
                        image: member_image(&name, path.as_deref(), bytes.as_deref()),
                        is_self,
                        peer: SharedString::from(peer),
                    })
                    .collect();
                let peers: Vec<SharedString> = built.iter().map(|r| r.peer.clone()).collect();
                let cand: Vec<GroupMemberRow> = candidates
                    .into_iter()
                    .map(|(p, n, img)| GroupMemberRow {
                        name: SharedString::from(n.clone()),
                        image: member_image(&n, img.as_deref(), None),
                        is_self: false,
                        peer: SharedString::from(p),
                    })
                    .collect();
                let gs = ui.global::<GroupState>();
                gs.set_members(slint::ModelRc::new(slint::VecModel::from(built)));
                gs.set_member_peers(slint::ModelRc::new(slint::VecModel::from(peers.clone())));
                gs.set_add_candidates(slint::ModelRc::new(slint::VecModel::from(cand)));
                let st = ui.global::<AppState>();
                st.set_existing_member_peers(slint::ModelRc::new(slint::VecModel::from(peers)));
            }
        });
    });
}

/// Add a single contact directly to the currently-open group chat — no
/// navigation. `peer` is the libp2p base58 id of the contact (matches
/// `GroupState.add-candidates[].peer`). Resolves the contact's
/// `MemberInfo`, calls `client.add_member`, persists a `group_members` row,
/// then refreshes the inline member strip and the remaining-candidates list.
fn add_group_candidate(weak: slint::Weak<MainWindow>, peer: String) {
    let client = CLIENT.lock().unwrap().clone();
    let pool = POOL.lock().unwrap().clone();
    let backend = BACKEND.lock().unwrap().clone();
    let (Some(client), Some(pool), Some(backend)) = (client, pool, backend) else {
        show_app_error(weak, "Not ready".to_string());
        return;
    };
    let Some(ui) = weak.upgrade() else {
        return;
    };
    let chat_key = ui.global::<AppState>().get_current_chat_key();
    if chat_key < 0 {
        show_app_error(weak, "Not a group chat".to_string());
        return;
    }
    let chat_id: Option<String> = {
        backend
            .blocking_read()
            .chat_id_for(chat_key)
            .map(|s| s.to_string())
    };
    let Some(chat_id) = chat_id else {
        show_app_error(weak, "No group chat for this key".to_string());
        return;
    };
    // Resolve the candidate's username from the in-memory contact table by
    // libp2p peer id. Fall back to the raw peer id so the directory lookup
    // can still succeed.
    let username: Option<String> = {
        let g = backend.blocking_read();
        g.contacts
            .iter()
            .find(|c| c.peer_id == peer)
            .map(|c| c.name.clone())
            .or_else(|| Some(peer.clone()))
    };
    let Some(username) = username else {
        show_app_error(weak, "Unknown contact".to_string());
        return;
    };
    let me_peer = client_peer();
    let rt = runtime();
    rt.spawn(async move {
        // Fan out to **every approved device** of the contact — the same
        // `resolve → list_user_devices → filter(Approved)` dance
        // `create_group_flow` and `add_group_member` use. If we only added
        // the device that `resolve_user_registered` happened to pick, the
        // contact's other clients would never learn about the group.
        let ur = match client.resolve_user_registered(&username) {
            Ok(ur) => ur,
            Err(e) => {
                let _ = slint::invoke_from_event_loop(move || {
                    show_app_error(
                        weak.clone(),
                        format!("resolve_user({username}) failed: {e}"),
                    );
                });
                return;
            }
        };
        let devices = client
            .list_user_devices(&ur.user.user_id)
            .into_iter()
            .filter(|d| d.status == chatx_core::account::DeviceStatus::Approved)
            .filter(|d| !d.peer_id.is_empty() && d.peer_id != me_peer)
            .collect::<Vec<_>>();
        if devices.is_empty() {
            let _ = slint::invoke_from_event_loop(move || {
                show_app_notice(
                    weak.clone(),
                    "You are already in this group".to_string(),
                    false,
                );
            });
            return;
        }
        let member_pids: Vec<String> = devices.iter().map(|d| d.peer_id.clone()).collect();
        let infos: Vec<MemberInfo> = devices
            .into_iter()
            .map(|d| MemberInfo {
                peer_id: d.peer_id,
                sign_pk: ur.user.sign_pk.clone(),
                e2e_public: ur.user.e2e_public.clone(),
            })
            .collect();
        if let Err(e) = client.add_members(&chat_id, infos) {
            let _ = slint::invoke_from_event_loop(move || {
                show_app_error(weak.clone(), format!("add_members failed: {e}"));
            });
            return;
        }
        if let Some(num) = chat_id
            .strip_prefix("grp-")
            .and_then(|n| n.parse::<i64>().ok())
        {
            for pid in &member_pids {
                let _ =
                    sqlite::groups::add_member(&pool, num, pid, sqlite::groups::ROLE_MEMBER).await;
            }
        }
        let _ = slint::invoke_from_event_loop(move || {
            refresh_group_members(weak.clone(), chat_key);
        });
    });
}

/// Build a capped avatar `slint::Image` for name+optionally-a-stored-avatar
/// path. Uses the path when present (decoding on disk), otherwise falls
/// back to a colored initials avatar synthesized from `name`. Must run on
/// the main slint thread (not `Send`).
fn member_image(name: &str, path: Option<&str>, bytes: Option<&[u8]>) -> SlintImage {
    if let Some(p) = path {
        if !p.is_empty() {
            return load_avatar_path_capped(p, 40);
        }
    }
    if let Some(b) = bytes {
        if !b.is_empty() {
            return image::image_from_bytes(b, 40);
        }
    }
    let av = make_avatar(name, 40);
    let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(av.w, av.h);
    buf.make_mut_bytes().copy_from_slice(av.rgba.as_slice());
    SlintImage::from_rgba8(buf)
}

/// Resolve a group member's display name + avatar **from the signaling
/// server** (the source of truth — every user publishes their profile there,
/// so this works even for members who are not one of my contacts). Chain:
/// `peer_id` → `resolve_device` → `user_id` → `fetch_profile` → {nickname,
/// avatar b64}. Returns `(name, avatar_bytes?)`; on the main slint thread
/// these are folded into a `slint::Image`.
async fn resolve_member_profile_client(
    client: &std::sync::Arc<Client<Directory>>,
    peer_id: &str,
) -> (String, Option<Vec<u8>>) {
    let (user_id, profile) = match client.dir().resolve_device(peer_id) {
        Ok(dev) => {
            let uid = dev.user_id.clone();
            let prof = client.dir().fetch_profile(&uid).ok().flatten();
            (uid, prof)
        }
        Err(_) => (String::new(), None),
    };
    let name = profile
        .as_ref()
        .and_then(|p| p.nickname.clone())
        .filter(|s| !s.is_empty())
        .or_else(|| (!user_id.is_empty()).then_some(user_id))
        .unwrap_or_else(|| peer_id.to_string());
    let avatar = profile
        .as_ref()
        .and_then(|p| p.avatar.clone())
        .filter(|a| !a.is_empty())
        .and_then(|b64| {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD.decode(b64).ok()
        });
    (name, avatar)
}

/// Convenience: my libp2p peer id (base58), empty when no client is bound.
fn client_peer() -> String {
    CLIENT
        .lock()
        .unwrap()
        .as_ref()
        .map(|c| c.peer_base58())
        .unwrap_or_default()
}

/// Resolve the DM peer's full **device fan-out list** for `row_peer` (a
/// base58 the caller already knows). If the directory lists devices under
/// that peer's username, return them (excluding our own); otherwise fall
/// back to the single known base58. Empty when neither is available.
///
/// Used by the voice/image/file send paths so that a DM from friend A to
/// friend alice (devices B+C) lands on BOTH of alice's clients. The
/// "first success stops the loop" semantics the media sends use is
/// unchanged: we iterate in order, and the first device that acks is
/// enough to flip the bubble from "sending" to "sent" — the media is a
/// single blob and the other devices of the same user are typically either
/// the same device (same OS window) or will pick it up on their next
/// redelivery round from the queue row.
fn dm_target_devices(row_peer: &str) -> Vec<String> {
    if row_peer.is_empty() {
        return Vec::new();
    }
    let fallback = row_peer.to_string();
    let binding = CLIENT.lock().unwrap();
    let Some(client) = binding.as_ref() else {
        return vec![fallback];
    };
    let username = client.resolve_peer_username(row_peer);
    let mut devices = client.dm_devices_of_username(&username);
    // Always seed the known peer at the front. The directory's device list
    // may be stale or out-of-sync with the actual libp2p peer we have a live
    // link to (e.g. we connected to device C while the directory still
    // points the chat row at B, or the directory is briefly empty on
    // first-launch). Seeding `row_peer` keeps it first in the fan-out —
    // the send paths will try it before iterating the rest of the user's
    // devices, and the status-dot check will find it connected.
    devices.retain(|d| *d != fallback);
    devices.insert(0, fallback);
    devices
}

/// Pin / unpin chat `key` and republish the (reordered) chat list.
fn set_group_pinned(weak: slint::Weak<MainWindow>, key: i32, pinned: bool) {
    let backend = BACKEND.lock().unwrap().clone();
    let pool = POOL.lock().unwrap().clone();
    let (Some(backend), Some(pool)) = (backend, pool) else {
        return;
    };
    let chat_id: Option<String> = backend
        .blocking_read()
        .chat_id_for(key)
        .map(|s| s.to_string());
    // Flip the in-memory row so the toggle reflects immediately.
    {
        let mut g = backend.blocking_write();
        if !g.set_chat_pinned(key, pinned) {
            tracing::debug!("[set_pinned] no in-memory chat row for key={key}");
        }
    }
    if let Some(chat_id) = chat_id {
        let rt = runtime();
        rt.spawn(async move {
            if let Ok(Some(conv_id)) = sqlite::conversations::resolve_id(&pool, &chat_id).await {
                let _ = sqlite::conversations::set_pinned(&pool, conv_id, pinned).await;
            }
        });
    }
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            // Mirror the new flag onto the toggle so it flips immediately.
            ui.global::<GroupState>().set_pinned(pinned);
            publish_to_views(&ui.global::<AppState>(), backend);
        }
    });
}

/// Rename chat `key`: update `groups.name` (upsert), and the in-memory row
/// title. Does NOT touch `conversations.name` — that column holds the string
/// chat-id key used by `resolve_id`, not the display name.
fn rename_group(weak: slint::Weak<MainWindow>, key: i32, name: String) {
    if name.trim().is_empty() {
        tracing::debug!("[rename_group] empty name ignored");
        return;
    }
    let backend = BACKEND.lock().unwrap().clone();
    let pool = POOL.lock().unwrap().clone();
    let (Some(backend), Some(pool)) = (backend, pool) else {
        return;
    };
    let chat_id: Option<String> = backend
        .blocking_read()
        .chat_id_for(key)
        .map(|s| s.to_string());
    let Some(chat_id) = chat_id else {
        return;
    };
    // Update the in-memory title immediately.
    {
        let mut g = backend.blocking_write();
        g.set_chat_title(key, &name);
    }
    // Resolve my user id + peer id so `groups.create` can upsert a valid row
    // for older groups that were never persisted via `persist_group`.
    let me_username = current_me();
    let me_peer = client_peer();
    let client = CLIENT.lock().unwrap().clone();
    let rt = runtime();
    let name_owned = name.clone();
    rt.spawn(async move {
        if let Some(num) = chat_id
            .strip_prefix("grp-")
            .and_then(|n| n.parse::<i64>().ok())
        {
            let me_id = match sqlite::users::get_by_username(&pool, &me_username).await {
                Ok(Some(u)) => u.id,
                _ => 0,
            };
            // `groups.create` upserts on id, so this renames existing rows and
            // creates them for legacy groups.
            if let Err(e) = sqlite::groups::create(&pool, num, &name_owned, me_id, None).await {
                tracing::warn!("[rename_group] groups.create({num}) failed: {e}");
            }
            if !me_peer.is_empty() {
                if let Err(e) =
                    sqlite::groups::add_member(&pool, num, &me_peer, sqlite::groups::ROLE_OWNER)
                        .await
                {
                    tracing::warn!("[rename_group] groups.add_member failed: {e}");
                }
            }
        }
        // Push the new name to core (local Group + server announce), which fans
        // out a `group_meta` notice to the other members. Best-effort: a local
        // rename is valid even if the directory is unreachable right now.
        if let Some(client) = client {
            if let Err(e) = client.rename_group(&chat_id, &name_owned) {
                tracing::warn!("[rename_group] core rename_group({chat_id}) failed: {e}");
            }
        }
    });
    let w = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = w.upgrade() {
            publish_to_views(&ui.global::<AppState>(), backend);
        }
    });
    show_app_notice(weak, "Group name updated".to_string(), true);
}

/// Set my own nickname inside group chat `key` (`group_members.nickname`).
fn set_group_nickname(weak: slint::Weak<MainWindow>, key: i32, nickname: String) {
    let backend = BACKEND.lock().unwrap().clone();
    let pool = POOL.lock().unwrap().clone();
    let (Some(backend), Some(pool)) = (backend, pool) else {
        return;
    };
    let chat_id: Option<String> = backend
        .blocking_read()
        .chat_id_for(key)
        .map(|s| s.to_string());
    let Some(chat_id) = chat_id else {
        return;
    };
    let my_peer = client_peer();
    let client = CLIENT.lock().unwrap().clone();
    let rt = runtime();
    let nick = nickname.clone();
    rt.spawn(async move {
        if let Some(num) = chat_id
            .strip_prefix("grp-")
            .and_then(|n| n.parse::<i64>().ok())
        {
            if !my_peer.is_empty() {
                let _ =
                    sqlite::groups::set_member_nickname(&pool, num, &my_peer, Some(&nick)).await;
            }
        }
        // Push to core (local Group.nicknames + server announce) so the other
        // members see my new in-group nickname. Keyed by my peer_id (device id),
        // matching how `group_members.nickname` is stored and looked up.
        if let Some(client) = client {
            if !my_peer.is_empty() {
                if let Err(e) = client.set_group_member_nickname(&chat_id, &my_peer, &nick) {
                    tracing::warn!(
                        "[set_group_nickname] core set_group_member_nickname({chat_id}) failed: {e}"
                    );
                }
            }
        }
    });
    let w = weak.clone();
    let nick2 = nickname.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = w.upgrade() {
            let gs = ui.global::<GroupState>();
            gs.set_my_nickname(SharedString::from(nick2));
        }
    });
    show_app_notice(weak, "Nickname updated".to_string(), true);
}

/// Add the currently `group-picked` members (from the shared picker) to group
/// chat `key`: update the core group, persist the member rows to sqlite, then
/// clear the selection.
fn add_group_member(weak: slint::Weak<MainWindow>, key: i32) {
    let client = CLIENT.lock().unwrap().clone();
    let pool = POOL.lock().unwrap().clone();
    let (Some(client), Some(pool)) = (client, pool) else {
        return;
    };
    let Some(ui) = weak.upgrade() else {
        return;
    };
    use slint::Model;
    let st = ui.global::<AppState>();
    let m = st.get_group_picked();
    let picked: Vec<i32> = (0..m.row_count()).filter_map(|i| m.row_data(i)).collect();
    if picked.is_empty() {
        show_app_error(weak, "No members selected".to_string());
        return;
    }
    // Snapshot the existing member peer ids (from AppState) so the confirm
    // step can skip any picked contacts that are already in the group (the
    // picker intentionally lists them so the user can SEE them, but we should
    // never re-add them).
    let existing_peers: Vec<String> = {
        let peers = st.get_existing_member_peers();
        (0..peers.row_count())
            .filter_map(|i| peers.row_data(i))
            .map(|s| s.to_string())
            .collect()
    };
    let backend = BACKEND.lock().unwrap().clone();
    let backend2 = backend.clone();
    let Some(backend2) = backend2 else {
        return;
    };
    let chat_id: Option<String> = backend2
        .blocking_read()
        .chat_id_for(key)
        .map(|s| s.to_string());
    let Some(chat_id) = chat_id else {
        return;
    };
    // Resolve picked contact keys to MemberInfo (needs the core member keys).
    let usernames: Vec<String> = {
        let g = backend2.blocking_read();
        let mut v: Vec<String> = Vec::new();
        for k in &picked {
            if let Some(u) = g
                .username_for(*k)
                .map(|s| s.to_string())
                .or_else(|| g.peer_id_for(*k).map(|s| s.to_string()))
            {
                v.push(u);
            }
        }
        v
    };
    let rt = runtime();
    let weak2 = weak.clone();
    rt.spawn(async move {
        let mut added = 0usize;
        let mut failed = 0usize;
        // Resolve the user's *account* (sign_pk / e2e keys), then enumerate
        // every APPROVED device of that user and add them all in one
        // `client.add_members` call. A group invite is per-libp2p-peer: under
        // the hood `publish_group_key` fans the sealed g_secret out to one
        // `Cmd::GroupKeyDirect` per member. If we only added the device that
        // `resolve_user_registered` happened to pick, the user's other clients
        // would never learn about the group. Mirrors the fan-out in
        // `create_group_flow`.
        let my_peer = client.peer_base58();
        let mut pending: Vec<MemberInfo> = Vec::new();
        let mut pending_device_ids: Vec<String> = Vec::new();
        for username in &usernames {
            let ur = match client.resolve_user_registered(username) {
                Ok(ur) => ur,
                Err(e) => {
                    tracing::warn!("[add_group_member] resolve_user({username}) failed: {e}");
                    failed += 1;
                    continue;
                }
            };
            let devices = client
                .list_user_devices(&ur.user.user_id)
                .into_iter()
                .filter(|d| d.status == chatx_core::account::DeviceStatus::Approved)
                .filter(|d| !d.peer_id.is_empty() && d.peer_id != my_peer)
                .filter(|d| !existing_peers.iter().any(|p| p == &d.peer_id))
                .collect::<Vec<_>>();
            if devices.is_empty() {
                tracing::warn!(
                    "[add_group_member] user {username} has no new APPROVED devices to add"
                );
                failed += 1;
                continue;
            }
            for d in devices {
                pending.push(MemberInfo {
                    peer_id: d.peer_id.clone(),
                    sign_pk: ur.user.sign_pk.clone(),
                    e2e_public: ur.user.e2e_public.clone(),
                });
                pending_device_ids.push(d.peer_id);
            }
        }
        if !pending.is_empty() {
            if let Err(e) = client.add_members(&chat_id, pending) {
                tracing::warn!("[add_group_member] add_members failed: {e}");
                failed += pending_device_ids.len();
            } else {
                added = pending_device_ids.len();
                if let Some(num) = chat_id
                    .strip_prefix("grp-")
                    .and_then(|n| n.parse::<i64>().ok())
                {
                    for pid in &pending_device_ids {
                        let _ = sqlite::groups::add_member(
                            &pool,
                            num,
                            pid,
                            sqlite::groups::ROLE_MEMBER,
                        )
                        .await;
                    }
                }
            }
        }
        let msg = if added > 0 {
            format!("{} member(s) added", added)
        } else if failed > 0 {
            "Failed to add members".to_string()
        } else {
            "Nothing to add".to_string()
        };
        let ok = added > 0;
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak2.upgrade() {
                let st = ui.global::<AppState>();
                st.set_group_picked(slint::ModelRc::new(
                    slint::VecModel::from(Vec::<i32>::new()),
                ));
            }
            // Refresh the inline member strip so the newly added avatars show.
            if ok {
                refresh_group_members(weak.clone(), key);
            }
            show_app_notice(weak.clone(), msg, ok);
        });
    });
}

fn create_group_flow(weak: slint::Weak<MainWindow>, picked: Vec<i32>) -> bool {
    if !require_approved(weak.clone()) {
        return false;
    }
    tracing::debug!("[create_group_flow] picked={picked:?}");
    let client = CLIENT.lock().unwrap().clone();
    let backend = BACKEND.lock().unwrap().clone();
    let (Some(client), Some(backend)) = (client, backend) else {
        tracing::warn!("[create_group_flow] missing client/backend");
        return false;
    };
    if picked.is_empty() {
        tracing::debug!("[create_group_flow] picked is empty");
        return false;
    }
    let mut members: Vec<MemberInfo> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    let usernames: Vec<String> = {
        let g = backend.blocking_read();
        let mut v: Vec<String> = Vec::new();
        for key in &picked {
            match g
                .username_for(*key)
                .map(|s| s.to_string())
                .or_else(|| g.peer_id_for(*key).map(|s| s.to_string()))
            {
                Some(u) => v.push(u),
                None => failed.push(format!("#{key} (local id revoked)")),
            }
        }
        v
    };
    // Resolve MY OWN identity (user id + peer id) once, for the sqlite group
    // rows we persist below.
    let my_peer: String = client.peer_base58();

    for username in usernames {
        let user = match client.resolve_user_registered(&username).map(|ur| ur.user) {
            Ok(u) => u,
            Err(e) => {
                tracing::warn!("[create_group_flow] resolve_user({username}) failed: {e}");
                failed.push(format!("{username}({e})"));
                continue;
            }
        };
        let devices = client
            .list_user_devices(&user.user_id)
            .into_iter()
            .filter(|d| d.status == chatx_core::account::DeviceStatus::Approved)
            .collect::<Vec<_>>();
        if devices.is_empty() {
            tracing::warn!("[create_group_flow] user {username} has no APPROVED devices, skipping");
            failed.push(format!("{username}(no approved device)"));
            continue;
        }
        for d in devices {
            if members.iter().any(|m| m.peer_id == d.peer_id) || d.peer_id == my_peer {
                continue;
            }
            members.push(MemberInfo {
                peer_id: d.peer_id.clone(),
                sign_pk: user.sign_pk.clone(),
                e2e_public: user.e2e_public.clone(),
            });
        }
    }
    if members.is_empty() && !failed.is_empty() {
        let msg = format!(
            "Cannot resolve user device: {}\nMake sure their account is registered in the directory.",
            failed.join(", ")
        );
        tracing::debug!("[create_group_flow] {msg}");
        show_app_error(weak.clone(), String::from("Cannot resolve user device"));
        return false;
    }
    if !failed.is_empty() {
        tracing::warn!(
            "[create_group_flow] some members failed: {} (continuing with {} resolved)",
            failed.join(", "),
            members.len()
        );
    }
    let group_id = format!(
        "grp-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    );
    let title = format!("Group ({})", members.len());
    // Snapshot every member's device peer_id (owner + all selected users'
    // devices) so it can be persisted to the local `group_members` table.
    let member_peer_ids: Vec<String> = std::iter::once(my_peer.clone())
        .chain(members.iter().map(|m| m.peer_id.clone()))
        .collect();
    // All groups now use the unified delivery: keys distributed via server
    // key-slots (offline fallback) AND pushed live to online members.
    // `create_group` writes the key slots; we then push the key to any member
    // that's reachable now so the group is usable immediately (the slots are
    // the fallback for offline members).
    let create_ok = client
        .create_group(&group_id, members.clone())
        .and_then(|_| {
            client.publish_group_key(&group_id)?;
            Ok(())
        });
    match create_ok {
        Ok(_) => {
            let new_key = {
                let mut g = backend.blocking_write();
                g.append_chat(
                    group_id.clone(),
                    title.clone(),
                    true,
                    String::new(),
                    String::new(),
                )
            };
            // Persist the group to the local sqlite so it has a stable integer
            // id, a rename-able `groups.name`, and a `conversations.is_pinned`
            // pin flag (used by the ChatSetting "rename"/"pin" features).
            {
                let me_username = client.user_id().to_string();
                // Owner (my peer) gets ROLE_OWNER; every other device peer_id
                // (all selected users' approved devices) gets ROLE_MEMBER.
                let roles: Vec<(String, i64)> = member_peer_ids
                    .into_iter()
                    .map(|p| {
                        let role = if p == my_peer {
                            sqlite::groups::ROLE_OWNER
                        } else {
                            sqlite::groups::ROLE_MEMBER
                        };
                        (p, role)
                    })
                    .collect();
                let pool = POOL.lock().unwrap().clone();
                if let Some(pool) = pool {
                    let rt = runtime();
                    let title2 = title.clone();
                    let g_id = group_id.clone();
                    rt.spawn(async move {
                        let me_id = match sqlite::users::get_by_username(&pool, &me_username).await
                        {
                            Ok(Some(u)) => u.id,
                            _ => 0,
                        };
                        crate::data::persist_group(&pool, &g_id, &title2, me_id, &roles).await;
                    });
                }
            }
            let w = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = w.upgrade() {
                    let state = ui.global::<AppState>();
                    state.set_current_chat_key(new_key);
                    // `create_group_flow` opened a *group*, but `push_sub_history`
                    // below only mutates the nav model and does NOT fire the
                    // `on_push_sub` callback (lib.rs:563) — so nothing else sets
                    // `current_chat_is_group` for a freshly-created group. Without
                    // this, the 1.5s `refresh_chat_conn` poll takes the *DM* dot
                    // branch for the group (empty peer_id + no `dm:` username) and
                    // spams "no peer_id and no dm:username in chat_id=grp-...".
                    state.set_current_chat_is_group(true);
                    state.set_group_status(SharedString::new());
                    publish_to_views(&state, backend.clone());
                    load_chat_messages(ui.as_weak(), new_key);
                    push_sub_history(
                        &state,
                        SubPageEntry {
                            page: SubPageType::ChatRoom,
                            payload: new_key,
                        },
                    );
                }
            });
            true
        }
        Err(e) => {
            let msg = "Failed to create group".to_string();
            tracing::debug!("{e}");
            tracing::debug!("[create_group_flow] {msg}");
            show_app_error(weak.clone(), msg);
            false
        }
    }
}

/// Resolve raw avatar source for the Add Member search list. Returns
/// `(Option<local_path>, Option<bytes>)` — both fields `Send`, so the result
/// can travel from the async resolver into the `slint::invoke_from_event_loop`
/// closure that finally constructs the (non-`Send`) `slint::Image`.
/// Preference order:
///   1. local `users` row's `avatar_path` — only if the file still exists on
///      disk (avoids handing the UI a broken local path for a deleted image).
///   2. the signaling `/v1/users/{id}/profile` avatar (base64, decoded to
///      raw bytes).
///   3. `None, None` — caller falls back to the default (placeholder) image.
async fn resolve_search_avatar_source(
    client: &std::sync::Arc<Client<Directory>>,
    username: &str,
) -> (Option<String>, Option<Vec<u8>>) {
    let pool = POOL.lock().unwrap().clone();
    if let Some(pool) = pool {
        if let Ok(Some(u)) = sqlite::users::get_by_username(&pool, username).await {
            if let Some(p) = u.avatar_path.clone().filter(|p| !p.is_empty()) {
                if std::path::Path::new(&p).exists() {
                    return (Some(p), None);
                }
                // local file vanished — fall through to signaling below
            }
        }
    }
    if let Ok(Some(p)) = client.dir().fetch_profile(username) {
        if let Some(b64) = p.avatar.clone().filter(|a| !a.is_empty()) {
            use base64::Engine as _;
            if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                return (None, Some(bytes));
            }
        }
    }
    (None, None)
}

/// Build a 40×40 capped `slint::Image` from a source produced by
/// [`resolve_search_avatar_source`]. **Must be called on the Slint
/// event-loop thread** (`slint::Image` holds a platform handle that is not
/// `Send`).
fn build_search_avatar(path: Option<String>, bytes: Option<Vec<u8>>) -> slint::Image {
    if let Some(p) = path {
        return image::load_avatar_path_capped(&p, 40);
    }
    if let Some(b) = bytes {
        return image::image_from_bytes(&b, 40);
    }
    slint::Image::default()
}

// ─────────────────────────────────────────────────────────────────────────────
// Local (in-app) search — the shared SearchBar of the three tabs
// ─────────────────────────────────────────────────────────────────────────────

/// Re-entrance guard for [`reset_local_search`]: clearing `search-q`
/// programmatically can synchronously re-fire the shared SearchBar's
/// `changed => local-search("")`; the nested call must bail out instead of
/// republishing forever.
static SEARCH_RESET_IN_PROGRESS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Monotonic sequence for local-search publishes: an async result is dropped
/// when a newer search started before the DB work finished (fast typing).
static SEARCH_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn next_search_seq() -> u64 {
    SEARCH_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
}

/// Reset local search state: clear the shared query and republish every tab's
/// full list from the authoritative in-memory backend (`DataBackend` — the
/// full data always lives there, even while a search filters it on screen).
/// Called when the user clears the box, on tab switch, and on sign-out, so
/// stale filtered rows never survive into the next context.
fn reset_local_search(weak: &slint::Weak<MainWindow>) {
    if SEARCH_RESET_IN_PROGRESS
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        )
        .is_err()
    {
        return;
    }
    struct ResetGuard;
    impl Drop for ResetGuard {
        fn drop(&mut self) {
            SEARCH_RESET_IN_PROGRESS.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let _guard = ResetGuard;

    let Some(ui) = weak.upgrade() else { return };
    let st = ui.global::<AppState>();
    st.set_search_q(SharedString::new());
    st.set_search_active(false);
    if let Some(backend) = BACKEND.lock().unwrap().clone() {
        publish_to_views(&st, backend);
    }
}

/// Entry point for the shared `SearchBar` (bound to `AppState.local-search`,
/// fired on every keystroke, clears included). Dispatches to the visible tab
/// — each tab filters its own data; an empty query restores the full lists.
fn local_search(weak: slint::Weak<MainWindow>, q: String) {
    let q = q.trim().to_string();
    if q.is_empty() {
        reset_local_search(&weak);
        return;
    }
    let Some(ui) = weak.upgrade() else { return };
    let tab = ui.global::<AppState>().get_nav_state().active_tab;
    match tab {
        0 => search_chat(weak, q),
        1 => search_contacts(weak, q),
        2 => search_moments(weak, q),
        _ => {}
    }
}

/// Filter the in-memory conversation list by title / last preview (the
/// 1:1 message-body matches come from SQLite — see [`search_chat`]).
fn filter_chats_for_query(q: &str) -> Vec<data::ChatRow> {
    let Some(backend) = BACKEND.lock().unwrap().clone() else {
        return Vec::new();
    };
    let ql = q.to_lowercase();
    let snapshot = backend.blocking_read().clone();
    snapshot
        .chats
        .iter()
        .filter(|r| r.title.to_lowercase().contains(&ql) || r.preview.to_lowercase().contains(&ql))
        .cloned()
        .collect()
}

/// Filter the in-memory contact list by name.
fn filter_contacts_for_query(q: &str) -> Vec<data::ContactRow> {
    let Some(backend) = BACKEND.lock().unwrap().clone() else {
        return Vec::new();
    };
    let ql = q.to_lowercase();
    let snapshot = backend.blocking_read().clone();
    snapshot
        .contacts
        .iter()
        .filter(|r| r.name.to_lowercase().contains(&ql))
        .cloned()
        .collect()
}

/// Filter the in-memory moment feed by post content and author.
fn filter_discover_for_query(q: &str) -> Vec<data::DiscoverRow> {
    let Some(backend) = BACKEND.lock().unwrap().clone() else {
        return Vec::new();
    };
    let ql = q.to_lowercase();
    let snapshot = backend.blocking_read().clone();
    snapshot
        .discover
        .iter()
        .filter(|r| r.title.to_lowercase().contains(&ql) || r.author.to_lowercase().contains(&ql))
        .cloned()
        .collect()
}

/// Publish `rows` (already filtered by the query) into the chat tab's list
/// model, in the usual tab order (pinned first, latest activity second).
fn publish_chat_searched(state: &AppState, rows: &[data::ChatRow]) {
    let mut sorted: Vec<&data::ChatRow> = rows.iter().collect();
    sorted.sort_by(|a, b| {
        b.is_pinned
            .cmp(&a.is_pinned)
            .then_with(|| {
                if b.is_pinned && a.is_pinned {
                    b.pinned_at
                        .cmp(&a.pinned_at)
                        .then(a.time_ms.cmp(&b.time_ms))
                } else {
                    b.time_ms.cmp(&a.time_ms)
                }
            })
            .then(b.key.cmp(&a.key))
    });
    let out: Vec<ConversationRow> = sorted
        .into_iter()
        .map(|r| ConversationRow {
            chat_id: r.key,
            title: SharedString::from(r.title.clone()),
            preview: SharedString::from(r.preview.clone()),
            is_group: r.is_group,
            time_label: SharedString::from(fmt_time(r.time_ms)),
            image: load_avatar_path_capped(&r.avatar_path, 40),
            is_pinned: r.is_pinned,
            conv_type: r.conv_type,
            draft: SharedString::from(r.draft.clone()),
            unread: r.unread as i32,
        })
        .collect();
    state.set_chats(slint::ModelRc::new(slint::VecModel::from(out)));
}

/// Publish `rows` (already filtered) into the contacts tab's model; the A–Z
/// quick index is hidden while searching (see `contacts.slint`) and restored
/// with the full list on clear.
fn publish_contacts_searched(state: &AppState, rows: &[data::ContactRow]) {
    let out: Vec<ContactRow> = rows
        .iter()
        .map(|r| ContactRow {
            id: r.key,
            image: load_avatar_path_capped(&r.image, 40),
            peer_id: SharedString::from(r.peer_id.clone()),
            name: SharedString::from(r.name.clone()),
        })
        .collect();
    state.set_contacts(slint::ModelRc::new(slint::VecModel::from(out)));
    let letters: Vec<LetterEntry> = Vec::new();
    state.set_contact_letters(slint::ModelRc::new(slint::VecModel::from(letters)));
}

/// Publish `rows` (already filtered) into the moments tab's model.
/// `discover-has-more` is disabled while searching so the lazy-load timer can
/// never clobber the filtered set; it is restored with the full feed when
/// the search clears.
fn publish_discover_searched(state: &AppState, rows: &[data::DiscoverRow]) {
    let out: Vec<DiscoverCard> = rows
        .iter()
        .map(|r| DiscoverCard {
            id: r.key,
            title: SharedString::from(r.title.clone()),
            user: SharedString::from(r.author.clone()),
            likes: r.likes as i32,
            liked: r.liked,
            recommends: r.recommends as i32,
            recommended: r.recommended,
            comments: r.comments as i32,
            image: load_image_cached(&r.cover),
        })
        .collect();
    state.set_discover(slint::ModelRc::new(slint::VecModel::from(out)));
    state.set_discover_has_more(false);
}

/// Re-apply the active local-search filter to the visible tab after any
/// full-data refresh: every background path (inbound chat, the moment sync
/// timer, like toggles) funnels through [`publish_to_views`], which would
/// otherwise silently swap the search results back to the full list.
/// (The async 1:1 message-body merge is not part of the refresh — the next
/// keystroke re-runs the full chat search.)
fn refresh_active_search(state: &AppState) {
    let q = state.get_search_q().trim().to_string();
    if q.is_empty() {
        return;
    }
    match state.get_nav_state().active_tab {
        0 => publish_chat_searched(state, &filter_chats_for_query(&q)),
        1 => publish_contacts_searched(state, &filter_contacts_for_query(&q)),
        2 => publish_discover_searched(state, &filter_discover_for_query(&q)),
        _ => {}
    }
}

/// Tab 0 (chat): filter the conversation list in memory (title / last
/// preview) and publish it into `AppState.chats` (replacing what the tab's
/// list model points at), then merge the 1:1 message bodies found in SQLite
/// (plaintext at rest) into the list with a match-centred snippet as preview.
/// Group bodies are E2E-sealed and therefore unsearchable — the chat row
/// (group name) is how a group is found.
fn search_chat(weak: slint::Weak<MainWindow>, q: String) {
    let matched = filter_chats_for_query(&q);

    // Instant feedback for the in-memory matches; when the DB message-body
    // search lands, its rows are merged in (deduped by key) and republished.
    if let Some(ui) = weak.upgrade() {
        publish_chat_searched(&ui.global::<AppState>(), &matched);
    }

    let pool = POOL.lock().unwrap().clone();
    let backend = BACKEND.lock().unwrap().clone();
    let me = current_me();
    if pool.is_none() || backend.is_none() || me.is_empty() {
        return;
    }
    let rt = runtime();
    let seq = next_search_seq();
    rt.spawn(async move {
        let mut merged = matched;
        if let Ok(hits) = sqlite::joins::search_messages(pool.as_ref().unwrap(), &q, 20).await {
            for h in hits {
                let row = {
                    let mut g = backend.as_ref().unwrap().write().await;
                    // Materialise the row when the conversation is not in the
                    // in-memory list yet (an older DM that was never opened
                    // only exists in SQLite), so the hit stays clickable back
                    // to its conversation.
                    let _ = data::refresh_chat_row(pool.as_ref().unwrap(), &me, &mut g, &h.chat_id)
                        .await;
                    g.chats.iter().find(|r| r.chat_id == h.chat_id).cloned()
                };
                let Some(row) = row else { continue };
                let snippet = data::snippet_around(&h.text, &q, 24);
                // Dedup by key: a row already on screen just gets the richer
                // snippet preview; otherwise append it.
                if let Some(existing) = merged.iter_mut().find(|r| r.key == row.key) {
                    existing.preview = snippet;
                } else {
                    merged.push(data::ChatRow {
                        preview: snippet,
                        ..row
                    });
                }
            }
        }
        // Discard if a newer search started while this was in flight.
        if SEARCH_SEQ.load(std::sync::atomic::Ordering::SeqCst) != seq {
            return;
        }
        if let Some(ui) = weak.upgrade() {
            publish_chat_searched(&ui.global::<AppState>(), &merged);
        }
    });
}

/// Tab 1 (users): filter the in-memory contact list by name and publish it
/// into `AppState.contacts` — instant, no DB. Rows and the A–Z quick index
/// are both restored on clear via `publish_to_views`.
fn search_contacts(weak: slint::Weak<MainWindow>, q: String) {
    let rows = filter_contacts_for_query(&q);
    if let Some(ui) = weak.upgrade() {
        publish_contacts_searched(&ui.global::<AppState>(), &rows);
    }
}

/// Tab 2 (moments): filter the in-memory feed by post content and author and
/// publish it into `AppState.discover` — instant, no DB.
fn search_moments(weak: slint::Weak<MainWindow>, q: String) {
    let rows = filter_discover_for_query(&q);
    if let Some(ui) = weak.upgrade() {
        publish_discover_searched(&ui.global::<AppState>(), &rows);
    }
}

fn search_users(weak: slint::Weak<MainWindow>, q_raw: String) {
    let q: String = q_raw.chars().filter(|c| !c.is_whitespace()).collect();
    if q.is_empty() {
        return;
    }

    let client = CLIENT.lock().unwrap().clone();
    match client {
        Some(client) => {
            let rt = runtime();
            let q2 = q.clone();
            rt.spawn(async move {
                let ur = client.resolve_user_registered(&q);
                match &ur {
                    Ok(ur) => tracing::debug!("[search] resolve_user OK: user_id={} e2e_public={} sign_pk={} | peer_id={} label={} endpoints={:?}",
                        ur.user.user_id, ur.user.e2e_public, ur.user.sign_pk,
                        ur.device.peer_id, ur.device.label, ur.device.endpoints),
                    Err(e) => tracing::warn!("[search] resolve_user ERR: {e}"),
                }
                if let Ok(ur) = ur {
                    let uname = ur.user.user_id;
                    let peer = ur.device.peer_id;
                    // Resolve the avatar *source* (a local path or raw bytes,
                    // both `Send`) on this worker thread. The non-`Send`
                    // `slint::Image` is built inside the UI-thread closure.
                    let avatar_src = resolve_search_avatar_source(&client, &uname).await;
                    tracing::debug!("[search] -> result name={uname} username={uname} peer_id={peer} avatar={:?}", avatar_src.0.is_some() || avatar_src.1.is_some());
                    let weak2 = weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak2.upgrade() {
                            let row = SearchUser {
                                name: SharedString::from(uname.clone()),
                                username: SharedString::from(uname),
                                peer_id: SharedString::from(peer),
                                image: build_search_avatar(avatar_src.0, avatar_src.1),
                            };
                            ui.global::<AppState>().set_search_results(slint::ModelRc::new(slint::VecModel::from(vec![row])));
                            ui.global::<AppState>().set_add_status(SharedString::new());
                        }
                    });
                    return;
                }

                tracing::debug!("[search] NOT FOUND: {q2}");
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.global::<AppState>().set_add_status(SharedString::from(format!("User not found: {q2}")));
                    }
                });
            });
        }
        _ => {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    ui.global::<AppState>()
                        .set_add_status(SharedString::from("Not signed in or backend not ready"));
                }
            });
        }
    }
}

fn search_users_by_peer_id(weak: slint::Weak<MainWindow>, q_raw: String) {
    let q: String = q_raw.chars().filter(|c| !c.is_whitespace()).collect();
    if q.is_empty() {
        return;
    }

    let client = CLIENT.lock().unwrap().clone();
    match client {
        Some(client) => {
            let rt = runtime();
            let q2 = q.clone();
            rt.spawn(async move {
                let dev = client.dir().resolve_device(&q);
                match &dev {
                    Ok(dev) => tracing::debug!("[search] resolve_device OK: user_id={} peer_id={} label={} endpoints={:?} status={:?}",
                        dev.user_id, dev.peer_id, dev.label, dev.endpoints, dev.status),
                    Err(e) => tracing::warn!("[search] resolve_device ERR: {e}"),
                }
                if let Ok(dev) = dev {
                    let uname = dev.user_id;
                    let peer = dev.peer_id;
                    // Avatar source resolved on the worker thread; the
                    // non-`Send` `slint::Image` is built on the UI thread.
                    let avatar_src = resolve_search_avatar_source(&client, &uname).await;
                    tracing::debug!("[search] -> result name={uname} username={uname} peer_id={peer} avatar={:?}", avatar_src.0.is_some() || avatar_src.1.is_some());
                    let weak2 = weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak2.upgrade() {
                            let row = SearchUser {
                                name: SharedString::from(uname.clone()),
                                username: SharedString::from(uname),
                                peer_id: SharedString::from(peer),
                                image: build_search_avatar(avatar_src.0, avatar_src.1),
                            };
                            ui.global::<AppState>().set_search_results(slint::ModelRc::new(slint::VecModel::from(vec![row])));
                            ui.global::<AppState>().set_add_status(SharedString::new());
                        }
                    });
                    return;
                }

                tracing::debug!("[search] NOT FOUND: {q2}");
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.global::<AppState>().set_add_status(SharedString::from(format!("User not found: {q2}")));
                    }
                });
            });
        }
        _ => {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    ui.global::<AppState>()
                        .set_add_status(SharedString::from("Not signed in or backend not ready"));
                }
            });
        }
    }
}

fn add_contact(weak: slint::Weak<MainWindow>, username_raw: String, peer_id_raw: String) {
    let username: String = username_raw
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let peer_id: String = peer_id_raw.chars().filter(|c| !c.is_whitespace()).collect();
    if username.is_empty() && peer_id.is_empty() {
        return;
    }

    let backend = BACKEND.lock().unwrap().clone();
    let pool = POOL.lock().unwrap().clone();
    let client = CLIENT.lock().unwrap().clone();
    let (Some(backend), Some(pool), Some(client)) = (backend.clone(), pool, client) else {
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.global::<AppState>()
                    .set_add_status(SharedString::from("Not signed in or backend not ready"));
            }
        });
        return;
    };

    let me = current_me();
    let me_peer = client.peer_base58();

    if !me.is_empty() && username.eq_ignore_ascii_case(&me) {
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.global::<AppState>()
                    .set_add_status(SharedString::from("Can't add yourself"));
            }
        });
        return;
    }

    // Already friends — nothing to do.
    if !peer_id.is_empty() && backend.blocking_read().has_contact(&peer_id, &username) {
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.global::<AppState>()
                    .set_add_status(SharedString::from("Already in your contacts"));
            }
        });
        return;
    }

    // The target must be reachable over P2P for the request to arrive.
    if peer_id.is_empty() {
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.global::<AppState>().set_add_status(SharedString::from(
                    "Cannot fetch the other party's device info",
                ));
            }
        });
        return;
    }

    let rt = runtime();
    rt.spawn(async move {
        // Server-mediated: POST to `/v1/friend-requests{requester: me,
        // recipient: <peer>} ` and let the server fan the `fr_inquire` Notice
        // out to the recipient's online devices. We no longer need to dial the
        // peer over P2P — the server does the work and the recipient's other
        // devices pick it up on their next long-poll tick. Offline? The
        // request persists in the server's table and shows up in their inbox
        // when they come back.
        let sender_name = if username.is_empty() {
            client.resolve_peer_username(&peer_id)
        } else {
            username
        };
        let err = match client.send_friend_request(&sender_name) {
            Ok(()) => None,
            Err(e) => Some(e.to_string()),
        };
        if let Some(err) = err {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    ui.global::<AppState>()
                        .set_add_status(SharedString::from(format!("Failed to send: {err}")));
                }
            });
            return;
        }

        // Locally persist (peer-keyed row) the sent request so the inbox /
        // "sent" view is correct on this device; other devices get the row
        // via the `fr_inquire` Notice they receive.
        let _ = sqlite::social::frq_upsert(&pool, &me_peer, &peer_id, Some(&sender_name)).await;
        {
            let mut g = backend.write().await;
            if !g
                .friend_requests
                .iter()
                .any(|r| r.peer_id == peer_id && r.dir == data::FrqDir::Sent)
            {
                g.add_friend_request(
                    &peer_id,
                    sender_name.clone(),
                    sqlite::now_ms(),
                    data::FrqDir::Sent,
                );
            }
        }
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                let state = ui.global::<AppState>();
                publish_to_views(&state, backend.clone());
                state.set_add_status(SharedString::from(
                    "Request sent. Waiting for the other party to approve.",
                ));
            }
        });
    });
}

/// Create a contact entry for `their_peer` (a libp2p peer id), using `name`
/// (the other party's display name / username). When `profile` is provided
/// (either from the wire frame or from the signaling profile endpoint) the
/// local `users` row is upserted with nickname / bio / research / E2E public
/// key / avatar (base64 → disk) so the contact list and profile page render
/// the full rich UI instead of just a bare username.
async fn do_add(
    pool: &sqlx::SqlitePool,
    me: &str,
    their_peer: &str,
    name: &str,
    backend: &ArcBackend,
    profile: Option<&chatx_core::friendq::UserProfile>,
) -> anyhow::Result<()> {
    let me_id = sqlite::users::get_by_username(pool, me)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no user row for {me}; run login to create one"))?
        .id;

    // If the peer sent a profile, persist it first so the avatar bytes are on
    // disk and the upsert below can reference the local path.
    let avatar_path: Option<String> = match profile {
        Some(p) if !p.is_empty() => {
            let avatar_local = persist_inbound_profile(pool, name, p).await?;
            if let Some(_) = avatar_local {
                avatar_local
            } else {
                // A profile without an avatar (rare) — fall through to the
                // plain upsert.
                None
            }
        }
        _ => None,
    };

    // Ensure their user + device rows exist locally so future messaging,
    // contact lookups, etc. work without a live directory.
    let their_row = match sqlite::users::get_by_username(pool, name).await? {
        Some(u) => u,
        None => {
            sqlite::users::upsert(
                pool,
                sqlite::new_id(),
                &sqlite::users::UserPatch {
                    username: Some(name.to_string()),
                    nickname: Some(name.to_string()),
                    ..Default::default()
                },
            )
            .await?
        }
    };
    let their_id = their_row.id;
    if their_id == me_id {
        anyhow::bail!("Can't add yourself");
    }
    sqlite::social::add(pool, me_id, their_id).await?;
    if !their_peer.is_empty() {
        let _ = sqlite::devices::bind_device(pool, their_id, their_peer).await;
    }

    // Avatar for the contact row: prefer the one just persisted from the wire
    // frame, else fall back to whatever is already on disk for this user (e.g.
    // captured earlier when their Inquire arrived).
    let avatar = avatar_path
        .or_else(|| their_row.avatar_path.clone())
        .unwrap_or_default();

    let mut g = backend.write().await;
    if !g.has_contact(their_peer, name) {
        g.append_contact(
            their_id,
            their_peer.to_string(),
            name.to_string(),
            avatar.clone(),
        );
    } else if !avatar.is_empty() {
        // Contact already existed — refresh the avatar slot in place so the
        // list reflects the newly-persisted image.
        for c in g.contacts.iter_mut() {
            if c.peer_id == their_peer || c.name == name {
                c.image = avatar.clone();
            }
        }
    }
    Ok(())
}

fn accept_friend_request(weak: slint::Weak<MainWindow>, key: i32) {
    let backend = BACKEND.lock().unwrap().clone();
    let pool = POOL.lock().unwrap().clone();
    let (Some(backend), Some(pool)) = (backend.clone(), pool) else {
        return;
    };

    let (dir, other_peer, other_name) = match backend.blocking_read().frq_for_name(key) {
        Some((dir, peer, name)) => (dir, peer.to_string(), name.to_string()),
        None => return,
    };
    if dir != data::FrqDir::Inbox {
        return; // only the inbox can be accepted here.
    }

    let me = current_me();
    let client = match CLIENT.lock().unwrap().clone() {
        Some(c) => c,
        None => return,
    };
    let me_peer = client.peer_base58();

    // 1. Tell the signaling server to accept (fan-out to the requester's
    //    devices — they receive a `ChatEvent::FriendAction` on their next
    //    long-poll and add us to their contacts locally).
    if let Err(e) = client.decide_friend_request(&other_name, true) {
        tracing::warn!("[friendq] decide(accept) for {other_name} failed: {e}");
    }

    let rt = runtime();
    rt.spawn(async move {
        // 2. Persist the acceptance in the local DB (peer-keyed row).
        let _ = sqlite::social::frq_set_status_for_me(
            &pool,
            &me_peer,
            &other_name,
            sqlite::social::FRQ_ACCEPTED,
        )
        .await;

        // 3. Resolve a friendly name (username is what the server gave us
        //    for `actor_user`, but the local row's `note` is what the
        //    requester's device set originally — prefer the local row).
        let name = sqlite::social::frq_note_for_me(&pool, &me_peer, &other_name)
            .await
            .unwrap_or_else(|_| other_name.clone());

        // `other_peer` (read from the local `fr_requests` row above) is the
        // counter-party's base58 peer id: for an inbox row it was stored from
        // the inbound `fr_inquire` notice's `actor_peer` field, and for a
        // sent row it was the peer id captured at `send_friend_request` time.
        // `do_add` binds it directly into `devices.peer_id`.
        if let Err(e) = do_add(&pool, &me, &other_peer, &name, &backend, None).await {
            tracing::warn!("[friendq] accept failed: {e}");
        }

        // 5. Refresh UI.
        {
            let mut g = backend.write().await;
            g.remove_friend_request(key);
        }
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                let state = ui.global::<AppState>();
                publish_to_views(&state, backend.clone());
                state.set_notice_text(SharedString::from(format!("{name} joined your contacts")));
            }
        });
    });
}

fn reject_friend_request(weak: slint::Weak<MainWindow>, key: i32) {
    let backend = BACKEND.lock().unwrap().clone();
    let pool = POOL.lock().unwrap().clone();
    let (Some(backend), Some(pool)) = (backend.clone(), pool) else {
        return;
    };

    let (dir, other_name) = match backend.blocking_read().frq_for_name(key) {
        Some((dir, _peer, name)) => (dir, name.to_string()),
        None => return,
    };
    if dir != data::FrqDir::Inbox {
        return;
    }

    let client = match CLIENT.lock().unwrap().clone() {
        Some(c) => c,
        None => return,
    };

    // 1. Tell the signaling server to reject (fan-out to the requester's
    //    devices — they receive a `ChatEvent::FriendAction`).
    if let Err(e) = client.decide_friend_request(&other_name, false) {
        tracing::warn!("[friendq] decide(reject) for {other_name} failed: {e}");
    }

    let me_peer = client.peer_base58();
    let rt = runtime();
    rt.spawn(async move {
        let _ = sqlite::social::frq_set_status_for_me(
            &pool,
            &me_peer,
            &other_name,
            sqlite::social::FRQ_REJECTED,
        )
        .await;
        {
            let mut g = backend.write().await;
            g.remove_friend_request(key);
        }
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                let state = ui.global::<AppState>();
                publish_to_views(&state, backend.clone());
            }
        });
    });
}

/// Handle an inbound server-mediated friend action (delivered through the
/// long-poll `Notice` channel and surfaced as
/// [`chatx_core::swarm::ChatEvent::FriendAction`]) . Three cases:
///
/// * `fr_inquire`: the counterparty (`actor_user`) wants to add me. Insert a
///   local `fr_requests` row with `recipient=me_peer, requester=???,
///   note=actor_user` and surface it in the inbox. We don't have the
///   counterparty's *peer id* here, so we use their username as the row key
///   — `data::name_for_peer` already tolerates username-shaped input.
///
/// * `fr_accept`: the counterparty accepted my pending request. Flip my
///   local row to `accepted` and create the contact.
///
/// * `fr_reject`: the counterparty declined my request. Flip my local row to
///   `rejected`.
async fn handle_friend_action(
    weak: slint::Weak<MainWindow>,
    kind: &str,
    payload: serde_json::Value,
) {
    use serde_json::Value;
    // Pull the counterparty's username out of the payload (the server always
    // sets `actor_user` for `fr_inquire` / `fr_accept` / `fr_reject`).
    let actor_user = payload
        .get("actor_user")
        .and_then(Value::as_str)
        .map(String::from);
    // `actor_peer` is the counter-party's real base58 peer id, present on
    // `fr_inquire` notices (the server sets it from the requester's device at
    // `post_friend_request`). Used to seed the inbox row with a real peer id
    // rather than the username, so the accept path can bind `devices.peer_id`
    // directly without a directory round-trip.
    let actor_peer = payload
        .get("actor_peer")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from);
    tracing::debug!(
        "[friend-action] kind={kind} actor_user={:?} actor_peer={:?}",
        actor_user,
        actor_peer
    );
    if actor_user.as_deref().map(str::is_empty).unwrap_or(true) {
        tracing::debug!("[friend-action] no actor_user — ignoring");
        return;
    }
    let actor_user = actor_user.unwrap();

    let pool = POOL.lock().unwrap().clone();
    let backend = BACKEND.lock().unwrap().clone();
    let (Some(pool), Some(backend)) = (pool.clone(), backend.clone()) else {
        return;
    };
    let client = match CLIENT.lock().unwrap().clone() {
        Some(c) => c,
        None => return,
    };
    let me_peer = client.peer_base58();
    let me = client.current_username();

    match kind {
        "fr_inquire" => {
            // Persist our inbox. The counter-party is `actor_peer` (their real
            // base58 device id, when the notice carried it) or, as a fallback,
            // their username `actor_user`. I am the *recipient* of this
            // request, so I go in the `recipient` slot and they in `requester`
            // — this mirrors `frq_inbox` (which queries `recipient = me`) and
            // keeps the `fr_accept` bookkeeping (`frq_set_status_for_me`)
            // consistent. `note` is the display username.
            let their_id = actor_peer.clone().unwrap_or_else(|| actor_user.clone());
            let _ = sqlite::social::frq_upsert(
                &pool,
                &their_id, // requester (the counter-party)
                &me_peer,  // recipient (me)
                Some(&actor_user),
            )
            .await;
            let mut g = backend.write().await;
            if !g
                .friend_requests
                .iter()
                .any(|r| r.peer_id == their_id && r.dir == data::FrqDir::Inbox)
            {
                g.add_friend_request(
                    &their_id,
                    actor_user.clone(),
                    sqlite::now_ms(),
                    data::FrqDir::Inbox,
                );
            }
            drop(g);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    let state = ui.global::<AppState>();
                    publish_to_views(&state, backend.clone());
                    state.set_notice_text(SharedString::from(format!(
                        "{actor_user} asked to add you"
                    )));
                }
            });
        }
        "fr_accept" => {
            // The counterparty accepted my request. Flip my local row (the
            // row I wrote when I called `send_friend_request`) to accepted,
            // and create the contact.
            let _ = sqlite::social::frq_set_status_for_me(
                &pool,
                &me_peer,
                &actor_user,
                sqlite::social::FRQ_ACCEPTED,
            )
            .await;
            let name = sqlite::social::frq_note_for_me(&pool, &me_peer, &actor_user)
                .await
                .unwrap_or_else(|_| actor_user.clone());

            // I am the originator of this request (the counter-party accepted
            // it). The server echoes back the decision-maker's base58 peer id
            // in the notice payload (see `fr_decision` — the URL carries
            // `{actor_peer}`, which is exactly the peer we want to add as a
            // contact). No local sqlite lookup needed.
            let their_peer = payload
                .get("actor_peer")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .unwrap_or_else(|| actor_user.clone());

            if let Err(e) = do_add(&pool, &me, &their_peer, &name, &backend, None).await {
                tracing::warn!("[friend-action] accept add failed: {e}");
            }
            let mut g = backend.write().await;
            g.remove_friend_request_if(&their_peer, data::FrqDir::Sent);
            drop(g);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    let state = ui.global::<AppState>();
                    publish_to_views(&state, backend.clone());
                    state.set_notice_text(SharedString::from(format!(
                        "{actor_user} accepted your add request"
                    )));
                }
            });
        }
        "fr_reject" => {
            let _ = sqlite::social::frq_set_status_for_me(
                &pool,
                &me_peer,
                &actor_user,
                sqlite::social::FRQ_REJECTED,
            )
            .await;
            let their_peer = payload
                .get("actor_peer")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .unwrap_or_else(|| actor_user.clone());
            let mut g = backend.write().await;
            g.remove_friend_request_if(&their_peer, data::FrqDir::Sent);
            drop(g);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    let state = ui.global::<AppState>();
                    publish_to_views(&state, backend.clone());
                    state.set_notice_text(SharedString::from(format!(
                        "{actor_user} declined your add request"
                    )));
                }
            });
        }
        _ => {
            tracing::debug!("[friend-action] unknown kind {kind} — ignoring");
        }
    }
}

fn refresh_devices(weak: slint::Weak<MainWindow>) {
    let client = CLIENT.lock().unwrap().clone();
    let Some(client) = client else {
        return;
    };
    let me_peer = client.peer_base58();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let list: Vec<MyDevice> = client
        .my_devices()
        .into_iter()
        .map(|d| {
            let status = match d.status {
                chatx_core::account::DeviceStatus::Pending => 0,
                chatx_core::account::DeviceStatus::Approved => 1,
                chatx_core::account::DeviceStatus::Revoked => 2,
            };
            MyDevice {
                peer_id: SharedString::from(d.peer_id.clone()),
                label: SharedString::from(if d.label.is_empty() {
                    d.peer_id.clone()
                } else {
                    d.label
                }),
                online: now - d.seen as i64 <= chatx_core::signal::ONLINE_TTL_MS as i64,
                status,
                self_device: d.peer_id == me_peer,
            }
        })
        .collect();

    // The currently-logged-in device's status (0=Pending/1=Approved/2=Revoked),
    // defaulting to Pending if the list has no row for us (e.g. a transient
    // directory lookup miss). Drives both `device-status` and the banner text.
    let my_status = list
        .iter()
        .find(|d| d.peer_id.to_string() == me_peer)
        .map(|d| d.status)
        .unwrap_or(0);
    let approved = my_status == 1;
    let revoked = my_status == 2;
    DEVICE_APPROVED.with(|c| c.set(approved));

    let notice = if approved {
        String::new()
    } else if revoked {
        "This device was revoked · reset it below to re-register".to_string()
    } else {
        "Device pending approval · have an approved device approve it to send/receive".to_string()
    };

    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            let st = ui.global::<AppState>();
            st.set_my_devices(slint::ModelRc::new(slint::VecModel::from(list)));
            st.set_device_status(my_status);
            st.set_notice_text(SharedString::from(notice));
        }
    });
}

fn approve_device(weak: slint::Weak<MainWindow>, peer: String) {
    let client = CLIENT.lock().unwrap().clone();
    let Some(client) = client else {
        return;
    };
    if !device_is_approved() {
        require_approved(weak.clone());
        return;
    }
    match client.approve_device(&peer) {
        Ok(_) => {
            tracing::debug!("[approve] device {peer} approved");
            refresh_devices(weak.clone());
            show_app_notice(weak, "This device was approved".to_string(), true);
        }
        Err(e) => {
            tracing::warn!("[approve] device {peer} failed: {e}");
            show_app_error(weak, format!("Failed to approve: {e}"));
        }
    }
}

fn revoke_device(weak: slint::Weak<MainWindow>, peer: String) {
    let client = CLIENT.lock().unwrap().clone();
    let Some(client) = client else {
        return;
    };
    if !device_is_approved() {
        require_approved(weak.clone());
        return;
    }
    match client.revoke_device(&peer) {
        Ok(_) => {
            tracing::debug!("[revoke] device {peer} revoked");
            refresh_devices(weak.clone());
            show_app_notice(weak, "This device was revoked".to_string(), true);
        }
        Err(e) => {
            tracing::warn!("[revoke] device {peer} failed: {e}");
            show_app_error(weak, format!("Failed to revoke: {e}"));
        }
    }
}

fn reset_device(weak: slint::Weak<MainWindow>, peer: String) {
    let client = CLIENT.lock().unwrap().clone();
    let Some(client) = client else {
        return;
    };
    // Re-registration (`refresh_directory_auto`) needs the app runtime (STUN
    // prewarm + relay discovery). Dispatch it off the UI thread and refresh the
    // device list once it resolves.
    runtime().spawn(async move {
        let result = client.reset_device(&peer).await;
        match result {
            Ok(_) => {
                tracing::debug!("[reset] device {peer} record reset");
                refresh_devices(weak.clone());
                show_app_notice(weak, "Device record reset".to_string(), true);
            }
            Err(e) => {
                tracing::warn!("[reset] device {peer} failed: {e}");
                show_app_error(weak, format!("Failed to reset: {e}"));
            }
        }
    });
}

fn require_approved(weak: slint::Weak<MainWindow>) -> bool {
    if device_is_approved() {
        return true;
    }
    show_app_error(
        weak,
        "This device is pending approval. Approve it from an approved device first.".to_string(),
    );
    false
}

fn show_app_error(weak: slint::Weak<MainWindow>, msg: String) {
    show_app_notice(weak, msg, false);
}

fn show_app_notice(weak: slint::Weak<MainWindow>, msg: String, success: bool) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            let state = ui.global::<AppState>();
            state.set_error_message(SharedString::from(msg));
            state.set_error_is_success(success);
            let mut nav = state.get_nav_state();
            nav.global_overlay = GlobalOverlayType::Error;
            state.set_nav_state(nav);
        }
    });
}

pub(crate) fn show_call_overlay(weak: slint::Weak<MainWindow>, overlay: GlobalOverlayType) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            let state = ui.global::<AppState>();
            let mut nav = state.get_nav_state();
            nav.global_overlay = overlay;
            state.set_nav_state(nav);
        }
    });
}

/// Resolve a peer's libp2p base58 to (peer_base58, display-name-or-None).
/// Used by `call::answer_offer` to present the remote peer's name in the
/// call UI without requiring a UI-side key lookup (which doesn't exist for
/// inbound peers — they may not be in the local contact list yet).
pub(crate) fn resolve_peer_display(peer_base58: &str) -> (String, Option<String>) {
    let backend = BACKEND.lock().unwrap().clone();
    let Some(backend) = backend else {
        return (peer_base58.to_string(), None);
    };
    let g = backend.blocking_read();
    let name = g
        .contacts
        .iter()
        .find(|r| r.peer_id == peer_base58)
        .map(|r| r.name.clone());
    (peer_base58.to_string(), name)
}

/// Reset `CallState` to a clean active / inactive baseline. Exposed as
/// `pub(crate)` so the inbound (`answer_offer`) path in `call.rs` can
/// present the UI the same way the outbound `begin_*_call` paths do.
pub(crate) fn publish_call_state(
    weak: slint::Weak<MainWindow>,
    peer_base58: Option<String>,
    peer_name: Option<String>,
    active: bool,
) {
    publish_call_state_with(weak, peer_base58, peer_name, active, false);
}

/// Like `publish_call_state` but also sets the `ringing` flag — used by the
/// inbound path to present the Accept/Decline panel.
pub(crate) fn publish_call_state_with(
    weak: slint::Weak<MainWindow>,
    peer_base58: Option<String>,
    peer_name: Option<String>,
    active: bool,
    ringing: bool,
) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            let cs = ui.global::<CallState>();
            cs.set_active(active);
            cs.set_ringing(ringing);
            cs.set_connected(false);
            cs.set_muted(false);
            cs.set_audio_muted(call::is_remote_muted());
            // Reset device state — callers set these again after a
            // successful `start_call` + `toggle_my_video` (for video).
            cs.set_cam_on(false);
            cs.set_scr_on(false);
            // Availability defaults to true; the call bootstrap paths override
            // a specific one to false when that device failed to start.
            cs.set_mic_available(true);
            cs.set_speaker_available(true);
            cs.set_cam_available(true);
            // Reset local image sources + "has-*" flags so the surfaces and
            // device buttons start gray; they come back on when each local
            // camera / screen frame is pushed + `has_my_*` is set. Release
            // BOTH the local (`my_*`) and remote (`remote_*`) `Image` props
            // — each holds a `SharedPixelBuffer` (remote at native res).
            // Previously only `has_remote_*` was cleared, so the remote
            // pixel buffer stayed pinned to the `CallState` property after
            // hangup (visible only as retained memory / VRAM, not a visible
            // image, since the flag hid it).
            cs.set_my_cam(slint::Image::default());
            cs.set_my_scr(slint::Image::default());
            cs.set_remote_cam(slint::Image::default());
            cs.set_remote_scr(slint::Image::default());
            cs.set_has_my_cam(false);
            cs.set_has_my_scr(false);
            cs.set_has_remote_cam(false);
            cs.set_has_remote_scr(false);
            cs.set_swapped(false);
            cs.set_minimized(false);
            cs.set_error_message(SharedString::new());
            cs.set_status(SharedString::from("Calling…"));
            if let Some(p) = peer_base58 {
                cs.set_peer_base58(SharedString::from(p));
            }
            if let Some(n) = peer_name {
                cs.set_peer_name(SharedString::from(n));
            }
        }
    });
}

/// Resolve a 1:1 chat row key to its peer's contact-list key (or -1 for
/// group chats / unknown peers). The key is what `ProfileState.start-*`
/// callbacks consume.
fn chat_key_to_contact_key(chat_key: i32) -> i32 {
    let backend = BACKEND.lock().unwrap().clone();
    let Some(backend) = backend else {
        return -1;
    };
    let me_peer = CLIENT
        .lock()
        .unwrap()
        .as_ref()
        .map(|c| c.peer_base58().to_string());
    let g = backend.blocking_read();
    let Some(row) = g.chats.iter().find(|r| r.key == chat_key) else {
        return -1;
    };
    if row.is_group || row.peer_id.is_empty() {
        return -1;
    }
    let peer_id = row.peer_id.clone();
    drop(g);
    let g = backend.blocking_read();
    g.contacts
        .iter()
        .find(|c| {
            c.peer_id == peer_id && me_peer.as_deref().map(|m| m != c.peer_id).unwrap_or(true)
        })
        .map(|c| c.key)
        .unwrap_or(-1)
}

fn begin_voice_call(weak: slint::Weak<MainWindow>, key: i32) {
    if !require_approved(weak.clone()) {
        return;
    }
    tracing::debug!("[audio.call] begin_voice_call: enter key={key}");
    let client = CLIENT.lock().unwrap().clone();
    let backend = BACKEND.lock().unwrap().clone();
    let (Some(client), Some(backend)) = (client, backend) else {
        tracing::debug!("[audio.call] begin_voice_call: CLIENT or BACKEND not ready — abort");
        publish_call_state(weak.clone(), None, None, false);
        show_app_error(
            weak,
            String::from("Cannot start a call: not signed in or backend not ready"),
        );
        return;
    };
    let client = Arc::new(client);

    let (peer_base58, peer_name) = {
        let g = backend.blocking_read();
        let Some(pid) = g.peer_id_for(key).map(|s| s.to_string()) else {
            tracing::debug!("[audio.call] begin_voice_call: no peer_id for key={key} — abort");
            show_app_error(
                weak,
                format!("Contact is invalid (key={key}); cannot start a call"),
            );
            return;
        };
        let name = g
            .contacts
            .iter()
            .find(|r| r.key == key)
            .map(|r| r.name.clone())
            .unwrap_or_else(|| pid.clone());
        tracing::debug!("[audio.call] begin_voice_call: resolving peer_base58={pid} name={name}");
        (pid, name)
    };

    tracing::debug!("[audio.call] begin_voice_call: about to call::start_call");
    match call::start_call(
        Arc::clone(&client),
        &peer_base58,
        call::CallOptions {
            include_cam: false,
            include_scr: false,
        },
    ) {
        Ok((mic_available, speaker_available, _)) => {
            tracing::debug!(
                "[audio.call] begin_voice_call: start_call OK — showing AudioCall overlay"
            );
            publish_call_state(weak.clone(), Some(peer_base58), Some(peer_name), true);
            let wk = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = wk.upgrade() {
                    ui.global::<CallState>().set_mic_available(mic_available);
                    ui.global::<CallState>().set_speaker_available(speaker_available);
                }
            });
            show_call_overlay(weak, GlobalOverlayType::AudioCall);
        }
        Err(e) => {
            tracing::warn!("[audio.call] begin_voice_call: start_call FAILED: {e}");
            show_app_error(weak, format!("Failed to start call: {e}"));
        }
    }
}

fn begin_video_call(weak: slint::Weak<MainWindow>, key: i32) {
    if !require_approved(weak.clone()) {
        return;
    }
    let client = CLIENT.lock().unwrap().clone();
    let backend = BACKEND.lock().unwrap().clone();
    let (Some(client), Some(backend)) = (client, backend) else {
        publish_call_state(weak, None, None, false);
        return;
    };
    let client = Arc::new(client);

    let (peer_base58, peer_name) = {
        let g = backend.blocking_read();
        let Some(pid) = g.peer_id_for(key).map(|s| s.to_string()) else {
            return;
        };
        let name = g
            .contacts
            .iter()
            .find(|r| r.key == key)
            .map(|r| r.name.clone())
            .unwrap_or_else(|| pid.clone());
        (pid, name)
    };

    let (mic_available, speaker_available, cam_available) = match call::start_call(
        Arc::clone(&client),
        &peer_base58,
        call::CallOptions {
            include_cam: true,
            include_scr: false,
        },
    ) {
        Ok(v) => v,
        Err(e) => {
            publish_call_error(weak, format!("Failed to start video call: {e}"));
            return;
        }
    };
    publish_call_state(weak.clone(), Some(peer_base58), Some(peer_name), true);
    let wk = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = wk.upgrade() {
            ui.global::<CallState>().set_mic_available(mic_available);
            ui.global::<CallState>().set_speaker_available(speaker_available);
            ui.global::<CallState>().set_cam_available(cam_available);
        }
    });
    // Cam is on for this call (it was attached in the initial offer).
    let wk = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = wk.upgrade() {
            ui.global::<CallState>().set_cam_on(true);
        }
    });
    show_call_overlay(weak, GlobalOverlayType::VideoCall);
}

fn publish_call_error(weak: slint::Weak<MainWindow>, msg: String) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            let state = ui.global::<CallState>();
            state.set_error_message(SharedString::from(msg));
        }
    });
}

fn end_voice_call(weak: slint::Weak<MainWindow>) {
    // Always tear down + dismiss, even when no live call exists. An inbound
    // call that fails during accept (e.g. "no default input device") shows the
    // call overlay with an error but leaves `is_active()` false; the old
    // `had_active` gate then skipped the `show_call_overlay(None)` call and the
    // overlay stayed stuck on screen (END had no effect and the app looked
    // frozen). `stop_call` is a safe no-op when there is nothing active.
    call::stop_call();
    publish_call_state(weak.clone(), None, None, false);
    show_call_overlay(weak, GlobalOverlayType::None);
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
fn screen_sink_adapter(bytes: Vec<u8>, w: u32, h: u32) {
    call_dispatcher::on_screen_frame_rgba(bytes, w, h);
}

fn begin_screen_share(weak: slint::Weak<MainWindow>, key: i32) {
    if !require_approved(weak.clone()) {
        return;
    }
    let client = CLIENT.lock().unwrap().clone();
    let backend = BACKEND.lock().unwrap().clone();
    let (Some(client), Some(backend)) = (client, backend) else {
        return;
    };
    let client = Arc::new(client);
    let (peer_base58, peer_name) = {
        let g = backend.blocking_read();
        let Some(pid) = g.peer_id_for(key).map(|s| s.to_string()) else {
            return;
        };
        let name = g
            .contacts
            .iter()
            .find(|r| r.key == key)
            .map(|r| r.name.clone())
            .unwrap_or_else(|| pid.clone());
        (pid, name)
    };

    // `start_call` → `bootstrap_media` → `start_local_capture(Scr)` starts
    // the capture device (xcap / MediaProjection / ReplayKit) and wires the
    // dispatcher. We don't start it here.
    let (mic_available, speaker_available, _) = match call::start_call(
        Arc::clone(&client),
        &peer_base58,
        call::CallOptions {
            include_cam: false,
            include_scr: true,
        },
    ) {
        Ok(v) => v,
        Err(e) => {
            publish_call_error(weak, format!("Failed to start screen share: {e}"));
            return;
        }
    };
    publish_call_state(weak.clone(), Some(peer_base58), Some(peer_name), true);
    let wk = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = wk.upgrade() {
            ui.global::<CallState>().set_mic_available(mic_available);
            ui.global::<CallState>().set_speaker_available(speaker_available);
        }
    });
    let wk = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = wk.upgrade() {
            ui.global::<CallState>().set_scr_on(true);
        }
    });
    show_call_overlay(weak, GlobalOverlayType::ScreenShare);
}

/// Handle a mid-call CAMERA / SCREEN on-off toggle (one of the four always-
/// on UI buttons). Enforces mutual exclusivity (CAMERA and SCREEN cannot
/// both be on at once — the new button the user tapped wins, and the other
/// device is stopped first). Also:
///   * On-attach: starts the local device, builds a `VidSource`, attaches it
///     to the active call via `PeerCall::upgrade_offer`, sends a
///     `Cam(true)` / `Screen(true)` control signal so the *peer* updates
///     their UI, and installs the UI preview sink.
///   * On-detach: stops the local device, mutes the `VidSource` (last frame
///     stays on the peer's side), sends `Cam(false)` / `Screen(false)`,
///     clears the local preview sink, and resets the local "has-my-*" flag.
fn toggle_my_video(weak: slint::Weak<MainWindow>, kind: media::VKind) {
    // Read the target state from the UI.
    let target_on = match weak.upgrade() {
        Some(ui) => {
            let st = ui.global::<CallState>();
            if kind == media::VKind::Cam {
                !st.get_cam_on()
            } else {
                !st.get_scr_on()
            }
        }
        None => return,
    };

    if target_on {
        // Enforce exclusivity: if the *other* local device is on, stop it
        // first so we never have two local video tracks attached.
        let other = if kind == media::VKind::Cam {
            media::VKind::Scr
        } else {
            media::VKind::Cam
        };
        let other_on = match weak.upgrade() {
            Some(ui) => {
                let st = ui.global::<CallState>();
                if other == media::VKind::Scr {
                    st.get_scr_on()
                } else {
                    st.get_cam_on()
                }
            }
            None => return,
        };
        if other_on {
            // Detach the other one first (stop device, mute source — no
            // control signal; internal state reconciliation). Keep the other
            // source alive for reuse (don't stop its encoder); just detach it
            // from the webrtc slot and release its last frame.
            stop_local_device(other);
            if let Some(c) = call::active_call() {
                c.set_video_mute(other, true);
                if let Some(s) = c.local_source(other) {
                    s.clear();
                }
            }
            detach_video_source_kept(other);
            match weak.upgrade() {
                Some(ui) => {
                    let st = ui.global::<CallState>();
                    if other == media::VKind::Cam {
                        st.set_cam_on(false);
                        st.set_my_cam(slint::Image::default());
                        st.set_has_my_cam(false);
                    } else {
                        st.set_scr_on(false);
                        st.set_my_scr(slint::Image::default());
                        st.set_has_my_scr(false);
                    }
                }
                None => return,
            }
        }

        // Attach the new source. Reuse this call's existing source for the
        // kind if we already have one (the `Arc` is pinned in
        // `PeerCall.inner.cam/scr`); only allocate a fresh `VidSource` on the
        // first attach. Reusing keeps the number of live sources bounded (one
        // per kind) instead of leaking a new one (openh264 encoder + full-res
        // frame + webrtc track binding) on every toggle.
        start_local_device(kind);
        let src = match call::active_call().and_then(|c| c.local_source(kind)) {
            Some(s) => s,
            None => match capture_source(kind) {
                Ok(s) => s,
                Err(e) => {
                    tracing::debug!("[call] toggle_video: capture_source({:?}): {e}", kind);
                    return;
                }
            },
        };
        // Make sure the capture dispatcher forwards frames to this source.
        match kind {
            media::VKind::Cam => call_dispatcher::set_cam_source(Some(std::sync::Arc::clone(&src))),
            media::VKind::Scr => call_dispatcher::set_scr_source(Some(std::sync::Arc::clone(&src))),
        }
        // Re-enabling a kind that was previously muted (on its last detach)
        // — unmute the reused source so frames actually encode/transmit again.
        if let Some(c) = call::active_call() {
            c.set_video_mute(kind, false);
        }
        if let Err(e) = call::upgrade_outgoing(kind, false, src) {
            tracing::debug!("[call] toggle_video: upgrade_outgoing({:?}): {e}", kind);
            // `upgrade_outgoing` moved/recorded `src` into `PeerCall.inner`;
            // just detach the dispatcher slot. Keep the source alive (no
            // stop) so a retry can reuse it.
            detach_video_source_kept(kind);
            return;
        }
        // Tell the peer that our cam / screen is now ON (so their UI flips
        // `has-remote-cam`/`has-remote-scr`).
        if let Some(c) = call::active_call() {
            c.send_control(match kind {
                media::VKind::Cam => media::SignalKind::Cam(true),
                media::VKind::Scr => media::SignalKind::Screen(true),
            });
        }
        // Install the local camera preview so the A slot shows *me*. Screen
        // share has NO local preview (the UI shows only the remote peer; the
        // A-slot `my-scr` thumbnail was removed to save CPU on the capture
        // thread).
        if kind == media::VKind::Cam {
            call::install_local_cam_preview();
        }
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                let st = ui.global::<CallState>();
                if kind == media::VKind::Cam {
                    st.set_cam_on(true);
                } else {
                    st.set_scr_on(true);
                }
            }
        });
    } else {
        // Detach: stop the device, mute the source, tell the peer, release
        // the last frame. The `VidSource` itself stays alive (its
        // `Arc` is in `PeerCall.inner.{cam,scr}`) so it can be reused on the
        // next attach — no new encoder / track binding allocated.
        stop_local_device(kind);
        if let Some(c) = call::active_call() {
            c.set_video_mute(kind, true);
            if let Some(s) = c.local_source(kind) {
                s.clear();
            }
            c.send_control(match kind {
                media::VKind::Cam => media::SignalKind::Cam(false),
                media::VKind::Scr => media::SignalKind::Screen(false),
            });
        }
        // Detach the dispatcher slot (device is already stopped, so no more
        // frames will arrive). Do NOT stop the encoder: we want to reuse
        // this source later.
        detach_video_source_kept(kind);
        // Stop forwarding frames to the UI preview sink.
        match kind {
            media::VKind::Cam => call_dispatcher::set_cam_preview(None),
            media::VKind::Scr => call_dispatcher::set_scr_preview(None),
        }
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                let st = ui.global::<CallState>();
                if kind == media::VKind::Cam {
                    st.set_cam_on(false);
                    st.set_my_cam(slint::Image::default());
                    st.set_has_my_cam(false);
                } else {
                    st.set_scr_on(false);
                    st.set_my_scr(slint::Image::default());
                    st.set_has_my_scr(false);
                }
            }
        });
    }
}

/// Start the local hardware capture device (`VKind`) **only**. Does NOT
/// create a `VidSource` or register it in the dispatcher — call
/// [`capture_source`] separately once you need an outbound track. Idempotent.
/// Must be called on the UI thread (it mutates the `CAMERA` / `SCREEN`
/// thread_locals).
pub(crate) fn start_local_device(kind: media::VKind) {
    match kind {
        media::VKind::Cam => {
            CAMERA.with(|slot| {
                if slot.borrow().is_none() {
                    *slot.borrow_mut() = Some(Camera::new());
                }
                let mut guard = slot.borrow_mut();
                let cam = guard.as_mut().expect("camera inited");
                if !cam.is_running() {
                    cam.set_frame_sink(call_dispatcher::on_camera_frame);
                    if let Err(e) = cam.start() {
                        tracing::debug!("[video.call] cam.start: {e}");
                    }
                }
            });
        }
        media::VKind::Scr => {
            #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
            {
                SCREEN.with(|slot| {
                    if slot.borrow().is_none() {
                        *slot.borrow_mut() = Some(Screen::new());
                    }
                    let mut guard = slot.borrow_mut();
                    let scr = guard.as_mut().expect("screen inited");
                    if !scr.is_running() {
                        scr.set_sink(screen_sink_adapter);
                        if let Err(e) = scr.start() {
                            tracing::warn!("[screen] start failed: {e}");
                        }
                    }
                });
            }
            #[cfg(target_os = "android")]
            {
                tracing::debug!("[screen] requesting MediaProjection from Java shell");
                bridge::request_screen_share_start();
            }
            #[cfg(target_os = "ios")]
            {
                tracing::debug!("[screen] requesting RPScreenRecorder from ObjC shim");
                bridge::request_screen_share_start();
            }
        }
    }
}

/// Build a fresh outbound `VidSource` for `VKind` and register it in the
/// call dispatcher (so the platform capture sink's frames flow into it).
/// Callers then attach the returned source to their active `PeerCall`
/// (either via `PeerCall::upgrade_offer` / `upgrade_answer` during a
/// mid-call upgrade, or via `PeerCall::offer`/`answer` when starting one).
pub(crate) fn capture_source(
    kind: media::VKind,
) -> anyhow::Result<std::sync::Arc<media::VidSource>> {
    let src = std::sync::Arc::new(
        media::VidSource::new(kind).map_err(|e| anyhow::anyhow!("VidSource::new: {e}"))?,
    );
    match kind {
        media::VKind::Cam => call_dispatcher::set_cam_source(Some(std::sync::Arc::clone(&src))),
        media::VKind::Scr => call_dispatcher::set_scr_source(Some(std::sync::Arc::clone(&src))),
    }
    Ok(src)
}

/// Detach a `VidSource` from the webrtc dispatcher slot WITHOUT stopping it,
/// so the source (encoder thread + last frame + track binding) can be
/// reused on the next attach. The `Arc` stays alive via
/// `PeerCall.inner.cam/scr` (and `CallInner`), so nothing is dropped.
///
/// This is what mid-call toggles use: switching between cam/scr must not
/// allocate a fresh `VidSource` each time — old ones would accumulate
/// (openh264 native encoders, full-res frames, webrtc track bindings), which
/// is the source of the memory climb. `stop()` (encoder exit) still happens
/// on hangup via `PeerCall::close` / end-call.
fn detach_video_source_kept(kind: media::VKind) {
    match kind {
        media::VKind::Cam => {
            let _ = call_dispatcher::take_cam_source();
        }
        media::VKind::Scr => {
            let _ = call_dispatcher::take_scr_source();
        }
    }
}

/// Convenience: start the device AND its matching `VidSource` in one call.
/// Reused by `begin_video_call`-style bootstrap AND mid-call upgrades.
pub(crate) fn start_local_capture(
    kind: media::VKind,
) -> anyhow::Result<std::sync::Arc<media::VidSource>> {
    start_local_device(kind);
    capture_source(kind)
}

/// Stop just one local capture device (`Cam` or `Scr`). Used by the
/// mid-call CAMERA / SCREEN button to release the hardware without touching
/// the other device.
pub(crate) fn stop_local_device(kind: media::VKind) {
    match kind {
        media::VKind::Cam => {
            CAMERA.with(|slot| {
                if let Some(cam) = slot.borrow_mut().as_mut() {
                    if cam.is_running() {
                        cam.stop();
                    }
                }
            });
        }
        media::VKind::Scr => {
            #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
            {
                SCREEN.with(|slot| {
                    if let Some(s) = slot.borrow_mut().as_mut() {
                        if s.is_running() {
                            s.stop();
                        }
                    }
                });
            }
            #[cfg(target_os = "android")]
            {
                bridge::request_screen_share_stop();
            }
            #[cfg(target_os = "ios")]
            {
                bridge::request_screen_share_stop();
            }
        }
    }
}

/// Release both local capture devices. Called on `stop_call`.
pub(crate) fn stop_local_media_capture() {
    stop_local_device(media::VKind::Cam);
    stop_local_device(media::VKind::Scr);
}

fn end_screen_share(weak: slint::Weak<MainWindow>) {
    stop_local_media_capture();
    show_call_overlay(weak, GlobalOverlayType::None);
}

fn publish_profile_status(weak: slint::Weak<MainWindow>, key: i32, msg: SharedString) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            let ps = ui.global::<ProfileState>();
            ps.set_key(key);
            ps.set_status(msg);
        }
    });
}

fn load_profile_data(weak: slint::Weak<MainWindow>, key: i32) {
    let backend = BACKEND.lock().unwrap().clone();
    let pool = POOL.lock().unwrap().clone();
    let (Some(backend), Some(pool)) = (backend, pool) else {
        publish_profile_status(
            weak,
            key,
            SharedString::from("Not signed in or backend not ready"),
        );
        return;
    };
    let Some(user_id) = backend.blocking_read().contact_id_for(key) else {
        publish_profile_status(weak, key, SharedString::from("Contact is no longer valid"));
        return;
    };
    let peer_id = backend
        .blocking_read()
        .peer_id_for(key)
        .map(|s| s.to_string())
        .unwrap_or_default();

    let seq = PROFILE_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    PROFILE_LATEST.store(seq, std::sync::atomic::Ordering::SeqCst);
    let my_key = key;

    let rt = runtime();
    let weak2 = weak.clone();
    rt.spawn(async move {
        let st = match sqlite::users::get(&pool, user_id).await {
            Ok(Some(u)) => u,
            Ok(None) => {
                if PROFILE_LATEST.load(std::sync::atomic::Ordering::SeqCst) == seq {
                    publish_profile_status(
                        weak2,
                        my_key,
                        SharedString::from("This user is not synced on this device"),
                    );
                }
                return;
            }
            Err(e) => {
                if PROFILE_LATEST.load(std::sync::atomic::Ordering::SeqCst) == seq {
                    publish_profile_status(
                        weak2,
                        my_key,
                        SharedString::from(format!("Read failed: {e}")),
                    );
                }
                return;
            }
        };
        let (avatar_path, nickname, username, bio, research, created_at, moment) = {
            let m = sqlite::joins::author_feed(&pool, user_id, 1, 0)
                .await
                .ok()
                .and_then(|v| v.into_iter().next());
            (
                st.avatar_path.clone().unwrap_or_default(),
                st.nickname
                    .clone()
                    .unwrap_or_else(|| st.username.clone().unwrap_or_default()),
                st.username.clone().unwrap_or_default(),
                st.bio.clone().unwrap_or_default(),
                st.research.clone().unwrap_or_default(),
                st.created_at,
                m.map(|m| {
                    (
                        m.content.unwrap_or_default(),
                        m.timestamp,
                        m.like_count as i32,
                    )
                }),
            )
        };
        if PROFILE_LATEST.load(std::sync::atomic::Ordering::SeqCst) != seq {
            return;
        }
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak2.upgrade() else { return };
            let ps = ui.global::<ProfileState>();
            let avatar = load_avatar_path_capped(&avatar_path, 40);
            let (has_moment, mt, mtime, ml) = match moment {
                Some((text, ts, likes)) => (true, text, ts, likes),
                None => (false, String::new(), 0, 0),
            };
            ps.set_key(my_key);
            ps.set_avatar(avatar);
            ps.set_avatar_path(SharedString::from(avatar_path));
            ps.set_nickname(SharedString::from(nickname));
            ps.set_username(SharedString::from(username));
            ps.set_peer_id(SharedString::from(peer_id));
            ps.set_bio(SharedString::from(bio));
            ps.set_research(SharedString::from(research));
            ps.set_created_at(SharedString::from(fmt_profile_date(created_at)));
            ps.set_has_moment(has_moment);
            ps.set_moment_text(SharedString::from(mt));
            ps.set_moment_time(SharedString::from(fmt_profile_date(mtime)));
            ps.set_moment_likes(ml);
            ps.set_status(SharedString::new());
        });
    });
}

/// Open the album photo picker for the EditProfile avatar. The flag
/// `PICKING_AVATAR` is set here so the shared photo sink can route the first
/// selection to the avatar draft (instead of the Moment share draft).
fn open_avatar_picker(weak: slint::Weak<MainWindow>) {
    let weak1 = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = weak1.upgrade() else { return };
        let es = ui.global::<EditProfileState>();
        es.set_avatar_picking(true);
    });
    PICKING_AVATAR.store(true, std::sync::atomic::Ordering::SeqCst);
    if let Err(e) = camera::album::pick_photos(1) {
        tracing::warn!("[profile] avatar pick failed: {e}");
        PICKING_AVATAR.store(false, std::sync::atomic::Ordering::SeqCst);
        let weak = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                let es = ui.global::<EditProfileState>();
                es.set_avatar_picking(false);
                show_app_notice(
                    ui.as_weak(),
                    format!("Failed to open photo picker: {e}"),
                    false,
                );
            }
        });
    }
}

/// Load a profile row by username ("self" = the signed-in account, or one of
/// the contact's username strings) into ProfileState. The EditProfile page
/// calls this on entry; we read the row, publish the fields, then flip
/// `name-loaded` so the edit view can copy the defaults into its edit boxes.
fn load_edit_profile_by_username(weak: slint::Weak<MainWindow>, username: String) {
    let pool = POOL.lock().unwrap().clone();
    let Some(pool) = pool else {
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                let es = ui.global::<EditProfileState>();
                es.set_avatar_picking(false);
                show_app_notice(ui.as_weak(), "Not signed in".to_string(), false);
            }
        });
        return;
    };

    let me = current_me();
    let rt = runtime();
    rt.spawn(async move {
        let u = if username == "self" || username == me {
            sqlite::users::get_by_username(&pool, &me)
                .await
                .ok()
                .flatten()
        } else {
            sqlite::users::get_by_username(&pool, &username)
                .await
                .ok()
                .flatten()
        };
        let Some(u) = u else {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    let es = ui.global::<EditProfileState>();
                    es.set_avatar_picking(false);
                    show_app_notice(
                        ui.as_weak(),
                        "Profile not found on this device".to_string(),
                        false,
                    );
                }
            });
            return;
        };
        let (avatar_path, nickname, bio, research) = (
            u.avatar_path.clone().unwrap_or_default(),
            u.nickname
                .clone()
                .unwrap_or_else(|| u.username.clone().unwrap_or_default()),
            u.bio.clone().unwrap_or_default(),
            u.research.clone().unwrap_or_default(),
        );
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            let avatar = load_image_cached(&avatar_path);
            let es = ui.global::<EditProfileState>();
            es.set_avatar_draft_image(avatar);
            es.set_nickname(SharedString::from(nickname));
            es.set_bio(SharedString::from(bio));
            es.set_research(SharedString::from(research));
            es.set_avatar_picking(false);
            es.set_saving(false);
            es.set_save_status(SharedString::new());
            es.set_name_loaded(true);
        });
    });
}

/// Persist profile edits. For the own account (`edit-username == user-id` or
/// "self"): apply avatar, nickname, bio and research. For a contact: apply
/// only the nickname (per the product rule).
fn save_profile_data(
    weak: slint::Weak<MainWindow>,
    avatar_path: String,
    nickname: String,
    bio: String,
    research: String,
) {
    let pool = POOL.lock().unwrap().clone();
    let Some(pool) = pool else {
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                let es = ui.global::<EditProfileState>();
                es.set_saving(false);
                show_app_notice(ui.as_weak(), "Not signed in".to_string(), false);
            }
        });
        return;
    };
    let Some(ui) = weak.upgrade() else { return };
    let target = ui
        .global::<EditProfileState>()
        .get_edit_username()
        .to_string();
    ui.global::<EditProfileState>().set_saving(true);

    let me = current_me();
    let is_own = target == "self" || target == me;
    let target_username = if is_own { me.clone() } else { target.clone() };

    // Copy avatar into a stable location so we don't depend on the picker's
    // temp path (which the OS/user may clean at any time). We compress it to a
    // 40×40 JPEG on the way in so the on-disk row, the profile page, and any
    // future wire copy all share one small canonical file.
    let stored_avatar = if !avatar_path.is_empty() {
        let dir = if let Some(home) =
            std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        {
            std::path::PathBuf::from(home)
                .join(".config")
                .join("chatx")
                .join("media")
                .join("avatars")
        } else {
            std::env::temp_dir().join("chatx_avatars")
        };
        let _ = std::fs::create_dir_all(&dir);
        let dst = dir.join(format!("avatar_{target_username}.jpg"));
        match image::compress_avatar_to_disk(&avatar_path, &dst, 40) {
            Ok(_) => Some(dst.to_string_lossy().to_string()),
            Err(e) => {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        let es = ui.global::<EditProfileState>();
                        es.set_saving(false);
                        show_app_notice(
                            ui.as_weak(),
                            format!("Failed to store avatar: {e}"),
                            false,
                        );
                    }
                });
                return;
            }
        }
    } else {
        None
    };

    let patch = if is_own {
        sqlite::users::UserPatch {
            nickname: Some(nickname),
            bio: Some(bio),
            research: Some(research),
            avatar_path: stored_avatar,
            ..Default::default()
        }
    } else {
        sqlite::users::UserPatch {
            nickname: Some(nickname),
            ..Default::default()
        }
    };

    let rt = runtime();
    let weak2 = weak.clone();
    let pool2 = pool.clone();
    rt.spawn(async move {
        // Look up the user row by username (self -> me; contact -> target).
        let Some(row) = (match sqlite::users::get_by_username(&pool2, &target_username).await {
            Ok(Some(u)) => Some(u),
            _ => None,
        }) else {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak2.upgrade() {
                    let es = ui.global::<EditProfileState>();
                    es.set_saving(false);
                    show_app_notice(ui.as_weak(), "Profile row not found".to_string(), false);
                }
            });
            return;
        };
        let result = sqlite::users::upsert(&pool2, row.id, &patch).await;
        match result {
            Ok(u) => {
                let new_nickname = u
                    .nickname
                    .clone()
                    .unwrap_or_else(|| u.username.clone().unwrap_or_default());
                let new_bio = u.bio.clone().unwrap_or_default();
                let new_research = u.research.clone().unwrap_or_default();
                let new_avatar = u.avatar_path.clone().unwrap_or_default();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak2.upgrade() else { return };
                    let ps = ui.global::<ProfileState>();
                    let es = ui.global::<EditProfileState>();
                    es.set_saving(false);
                    if is_own {
                        let st = ui.global::<AppState>();
                        st.set_nickname(SharedString::from(new_nickname.clone()));
                        st.set_own_bio(SharedString::from(new_bio));
                        st.set_own_research(SharedString::from(new_research));
                        st.set_own_avatar(load_avatar_path_capped(&new_avatar, 56));
                    }
                    // Only refresh the *displayed* contact profile if it is actually
                    // showing the user we just saved; otherwise it still holds a
                    // different contact and would get clobbered.
                    if ps.get_username().to_string() == new_username_of(&u) {
                        if !new_avatar.is_empty() {
                            ps.set_avatar(load_avatar_path_capped(&new_avatar, 40));
                            ps.set_avatar_path(SharedString::from(new_avatar));
                        }
                        ps.set_nickname(SharedString::from(new_nickname));
                    }
                    show_app_notice(ui.as_weak(), "Saved".to_string(), true);
                    // Publish our updated profile to the signaling server so the
                    // other devices / users see the fresh avatar, bio, research.
                    if is_own {
                        publish_profile_now();
                    }
                    // Leave the edit page (if it is still the top subpage); the
                    // "Saved" notice floats on top of the page the user returns to.
                    let st = ui.global::<AppState>();
                    use slint::Model;
                    let nav = st.get_nav_state();
                    let active = nav.active_tab as usize;
                    let is_top = (active < nav.tabs.row_count())
                        && nav
                            .tabs
                            .row_data(active)
                            .map(|t| {
                                t.sub_top >= 0
                                    && t.sub_history
                                        .row_data(t.sub_top as usize)
                                        .map(|e| e.page == SubPageType::EditProfile)
                                        .unwrap_or(false)
                            })
                            .unwrap_or(false);
                    if is_top {
                        let popped = pop_sub_history(&st);
                        if let Some(entry) = &popped {
                            release_popped_page(&ui, entry.page);
                        }
                    }
                });
            }
            Err(e) => {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak2.upgrade() {
                        let es = ui.global::<EditProfileState>();
                        es.set_saving(false);
                        show_app_notice(ui.as_weak(), format!("Save failed: {e}"), false);
                    }
                });
            }
        }
    });
}

fn new_username_of(u: &sqlite::users::User) -> String {
    u.username.clone().unwrap_or_default()
}

fn open_conversation_with_contact(weak: slint::Weak<MainWindow>, key: i32) {
    let t0 = std::time::Instant::now();
    tracing::debug!("[chat] open_conversation_with_contact: enter key={key}");
    let client = CLIENT.lock().unwrap().clone();
    tracing::debug!(
        "[chat] open_conversation: +{}ms grabbed CLIENT",
        t0.elapsed().as_millis()
    );
    let backend = BACKEND.lock().unwrap().clone();
    tracing::debug!(
        "[chat] open_conversation: +{}ms grabbed BACKEND",
        t0.elapsed().as_millis()
    );
    let (Some(_client), Some(backend)) = (client, backend) else {
        show_app_error(weak, format!("Not signed in or backend not ready"));
        return;
    };
    let row_clone = {
        let g = backend.blocking_read();
        let row = g.contacts.iter().find(|r| r.key == key).cloned();
        drop(g);
        row
    };
    tracing::debug!(
        "[chat] open_conversation: +{}ms backend row_clone ok={}",
        t0.elapsed().as_millis(),
        row_clone.is_some()
    );
    let Some(c) = row_clone else {
        show_app_error(weak, format!("Contact is no longer valid"));
        return;
    };
    if c.peer_id.is_empty() {
        show_app_error(
            weak,
            format!("Contact has no peer id; cannot start a conversation"),
        );
        return;
    }
    let peer_id = c.peer_id;
    let username = if c.name.is_empty() {
        peer_id.clone()
    } else {
        c.name.clone()
    };
    let title = username.clone();
    tracing::debug!(
        "[chat] open_conversation: +{}ms peer_id={peer_id} username={username}",
        t0.elapsed().as_millis()
    );
    let chat_id = dm_chat_id(&username);
    tracing::debug!(
        "[chat] open_conversation: +{}ms chat_id={chat_id}",
        t0.elapsed().as_millis()
    );
    tracing::debug!(
        "[chat] open_conversation: +{}ms THREAD {:?} about to acquire READ lock (2nd time, after row_clone)",
        t0.elapsed().as_millis(),
        std::thread::current().id()
    );
    let existing_key = backend
        .blocking_read()
        .chats
        .iter()
        .find(|c| c.chat_id == chat_id)
        .map(|c| c.key);
    tracing::debug!(
        "[chat] open_conversation: +{}ms THREAD {:?} READ lock released, existing={:?}",
        t0.elapsed().as_millis(),
        std::thread::current().id(),
        existing_key
    );
    let new_key = match existing_key {
        Some(k) => k,
        None => {
            tracing::debug!(
                "[chat] open_conversation: +{}ms THREAD {:?} about to acquire WRITE lock (append_chat)",
                t0.elapsed().as_millis(),
                std::thread::current().id()
            );
            // Pass the contact's avatar so the new chat row in the list renders
            // the counterparty's 40×40 image instead of a blank slot.
            let avatar_path = c.image.clone();
            let mut g = backend.blocking_write();
            let k = g.append_chat(chat_id, title, false, peer_id.clone(), avatar_path);
            drop(g);
            tracing::debug!(
                "[chat] open_conversation: +{}ms THREAD {:?} WRITE lock released, appended new chat key={k}",
                t0.elapsed().as_millis(),
                std::thread::current().id()
            );
            k
        }
    };
    tracing::debug!(
        "[chat] open_conversation: +{}ms new_key={new_key}, about to invoke_from_event_loop",
        t0.elapsed().as_millis()
    );
    let _ = slint::invoke_from_event_loop(move || {
        tracing::debug!(
            "[chat] open_conversation: +{}ms eventloop cb enter",
            t0.elapsed().as_millis()
        );
        let Some(ui) = weak.upgrade() else {
            tracing::warn!(
                "[chat] open_conversation: +{}ms weak upgrade failed",
                t0.elapsed().as_millis()
            );
            return;
        };
        tracing::debug!("[chat] open_conversation: eventloop cb calling publish_chat_rows");
        let state = ui.global::<AppState>();
        publish_chat_rows(&state, backend.clone());
        tracing::debug!(
            "[chat] open_conversation: eventloop cb publish_chat_rows done, calling load_chat_messages"
        );
        load_chat_messages(ui.as_weak(), new_key);
        // Keep `current-chat-key` + group-ness in sync (this entry navigates
        // directly from profile, bypassing the Slint `push-sub` callback that
        // sets them). Without this, `refresh_chat_conn` reads a stale key and
        // paints the header dot from the *previous* chat (or red) until the
        // user re-clicks the row. Mirror `on_push_sub`(SubPageType::ChatRoom).
        state.set_current_chat_peer_key(chat_key_to_contact_key(new_key));
        state.set_current_chat_key(new_key);
        state.set_current_chat_is_group(false);
        refresh_chat_conn(&ui);
        tracing::debug!(
            "[chat] open_conversation: eventloop cb load_chat_messages spawned, calling push_sub_history"
        );
        {
            let mut nav = state.get_nav_state();
            if nav.active_tab != 0 {
                nav.active_tab = 0;
                state.set_nav_state(nav);
            }
        }
        push_sub_history(
            &state,
            SubPageEntry {
                page: SubPageType::ChatRoom,
                payload: new_key,
            },
        );
        tracing::debug!(
            "[chat] open_conversation: +{}ms eventloop cb done",
            t0.elapsed().as_millis()
        );
    });
    tracing::debug!(
        "[chat] open_conversation: +{}ms invoke_from_event_loop queued (not yet run)",
        t0.elapsed().as_millis()
    );
}

fn send_dm_to_contact(weak: slint::Weak<MainWindow>, key: i32, body: String) -> Option<i32> {
    if !require_approved(weak.clone()) {
        return None;
    }
    let backend = BACKEND.lock().unwrap().clone();
    let Some(backend) = backend else {
        return None;
    };
    let c = {
        let g = backend.blocking_read();
        g.contacts.iter().find(|r| r.key == key).cloned()
    };
    let Some(c) = c else {
        return None;
    };
    if c.peer_id.is_empty() || body.trim().is_empty() {
        return None;
    }
    match CLIENT.lock().unwrap().as_ref() {
        Some(_client) => {}
        None => return None,
    }
    let username = if c.name.is_empty() {
        c.peer_id.clone()
    } else {
        c.name.clone()
    };
    let title = if c.name.is_empty() {
        c.peer_id.clone()
    } else {
        c.name.clone()
    };
    let chat_id = dm_chat_id(&username);
    let chat_key = {
        let existing = backend
            .blocking_read()
            .chats
            .iter()
            .find(|c| c.chat_id == chat_id)
            .map(|c| c.key);
        match existing {
            Some(k) => k,
            None => {
                let mut g = backend.blocking_write();
                g.append_chat(chat_id, title, false, c.peer_id.clone(), c.image.clone())
            }
        }
    };
    send_chat_message(weak, chat_key, body, false);
    Some(chat_key)
}

fn publish_detail_status(weak: slint::Weak<MainWindow>, key: i32, msg: SharedString) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            let ps = ui.global::<PostDetailState>();
            ps.set_key(key);
            ps.set_status(msg);
        }
    });
}

fn detail_key_post(backend: &ArcBackend, key: i32) -> Option<i64> {
    backend.blocking_read().post_id_for(key)
}

fn parse_media_urls(s: &str) -> Vec<String> {
    let t = s.trim();
    if t.is_empty() {
        return Vec::new();
    }
    if let Ok(v) = serde_json::from_str::<Vec<String>>(t) {
        let v: Vec<String> = v.into_iter().filter(|x| !x.trim().is_empty()).collect();
        if !v.is_empty() {
            return v;
        }
    }
    if !t.starts_with('[') {
        return vec![t.to_string()];
    }
    Vec::new()
}

fn load_post_detail(weak: slint::Weak<MainWindow>, key: i32) {
    let backend = BACKEND.lock().unwrap().clone();
    let pool = POOL.lock().unwrap().clone();
    let (Some(backend), Some(pool)) = (backend, pool) else {
        publish_detail_status(
            weak,
            key,
            SharedString::from("Not signed in or backend not ready"),
        );
        return;
    };
    let Some(post_id) = detail_key_post(&backend, key) else {
        publish_detail_status(weak, key, SharedString::from("Post is no longer available"));
        return;
    };

    let me = current_me();
    let author = {
        let g = backend.blocking_read();
        g.discover
            .iter()
            .find(|r| r.key == key)
            .map(|r| r.author.clone())
            .unwrap_or_default()
    };

    let seq = POST_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    POST_LATEST.store(seq, std::sync::atomic::Ordering::SeqCst);

    let rt = runtime();
    let weak2 = weak.clone();
    rt.spawn(async move {
        let post = match sqlite::social_feed::get_post(&pool, post_id).await {
            Ok(Some(p)) => p,
            _ => {
                if POST_LATEST.load(std::sync::atomic::Ordering::SeqCst) == seq {
                    publish_detail_status(weak2, key, SharedString::from("Post does not exist"));
                }
                return;
            }
        };

        let me_id = sqlite::users::get_by_username(&pool, &me)
            .await
            .ok()
            .flatten()
            .map(|u| u.id)
            .unwrap_or(0);
        let i_liked = sqlite::social_feed::has_liked(&pool, post_id, me_id)
            .await
            .unwrap_or(false);
        let i_recommended = sqlite::social_feed::has_recommended(&pool, post_id, me_id)
            .await
            .unwrap_or(false);
        let mut likers: Vec<String> = Vec::new();
        if let Ok(ids) = sqlite::social_feed::likers(&pool, post_id).await {
            for uid in ids.iter().cloned().take(20) {
                let name = match sqlite::users::get(&pool, uid).await {
                    Ok(Some(u)) => u
                        .nickname
                        .clone()
                        .unwrap_or_else(|| u.username.clone().unwrap_or_default()),
                    _ => uid.to_string(),
                };
                if !name.is_empty() {
                    likers.push(name);
                }
            }
        }
        let likers_line = if likers.is_empty() {
            String::new()
        } else {
            let head = likers.join("、");
            if likers.len() > 5 {
                format!("{} and {} more liked this", head, likers.len())
            } else {
                format!("{} liked this", head)
            }
        };
        let mut recs: Vec<String> = Vec::new();
        if let Ok(ids) = sqlite::social_feed::recommenders(&pool, post_id).await {
            for uid in ids.iter().cloned().take(20) {
                let name = match sqlite::users::get(&pool, uid).await {
                    Ok(Some(u)) => u
                        .nickname
                        .clone()
                        .unwrap_or_else(|| u.username.clone().unwrap_or_default()),
                    _ => uid.to_string(),
                };
                if !name.is_empty() {
                    recs.push(name);
                }
            }
        }
        let recs_line = if recs.is_empty() {
            String::new()
        } else {
            let head = recs.join("、");
            if recs.len() > 5 {
                format!("{} and {} more recommended this", head, recs.len())
            } else {
                format!("{} recommended this", head)
            }
        };

        let comments = match sqlite::joins::post_comments(&pool, post_id, 200, 0).await {
            Ok(rows) => rows,
            Err(e) => {
                if POST_LATEST.load(std::sync::atomic::Ordering::SeqCst) == seq {
                    publish_detail_status(
                        weak2,
                        key,
                        SharedString::from(format!("Failed to read comments: {e}")),
                    );
                }
                return;
            }
        };

        let media_urls = match post.media_urls.clone() {
            Some(s) if !s.trim().is_empty() => parse_media_urls(&s),
            _ => Vec::new(),
        };

        if POST_LATEST.load(std::sync::atomic::Ordering::SeqCst) != seq {
            return;
        }
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak2.upgrade() else { return };
            let ps = ui.global::<PostDetailState>();
            ps.set_key(key);
            ps.set_title(SharedString::from(post.content.clone().unwrap_or_default()));
            ps.set_author(SharedString::from(author));
            ps.set_time(SharedString::from(fmt_time(post.timestamp)));
            ps.set_liked(i_liked);
            ps.set_likes(post.like_count as i32);
            ps.set_recommended(i_recommended);
            ps.set_recommends(post.recommend_count as i32);
            ps.set_comments(post.comment_count as i32);
            ps.set_liked_by(SharedString::from(likers_line));
            ps.set_recommended_by(SharedString::from(recs_line));
            let media: Vec<SlintImage> = media_urls
                .into_iter()
                .filter(|s| !s.is_empty())
                .filter_map(|p| SlintImage::load_from_path(std::path::Path::new(&p)).ok())
                .collect();
            ps.set_media(slint::ModelRc::new(slint::VecModel::from(media)));
            let rows: Vec<CommentRow> = comments
                .iter()
                .map(|c| CommentRow {
                    name: SharedString::from(
                        c.author_nickname
                            .clone()
                            .unwrap_or_else(|| c.author_id.to_string()),
                    ),
                    text: SharedString::from(c.content.clone()),
                    is_mine: me_id != 0 && c.author_id == me_id,
                    time_label: SharedString::from(fmt_time(c.created_at)),
                })
                .collect();
            ps.set_comment_list(slint::ModelRc::new(slint::VecModel::from(rows)));
            ps.set_status(SharedString::new());
        });
    });
}

fn toggle_detail_like(weak: slint::Weak<MainWindow>, key: i32) {
    let backend = BACKEND.lock().unwrap().clone();
    let pool = POOL.lock().unwrap().clone();
    let (Some(backend), Some(pool)) = (backend, pool) else {
        publish_detail_status(
            weak,
            key,
            SharedString::from("Not signed in or backend not ready"),
        );
        return;
    };
    let post_id = detail_key_post(&backend, key);
    let (want_liked, likes) = {
        let mut g = backend.blocking_write();
        let (liked, likes) = g.toggle_like(key);
        (liked, likes)
    };
    if let Some(ui) = weak.upgrade() {
        publish_to_views(&ui.global::<AppState>(), backend.clone());
        let ps = ui.global::<PostDetailState>();
        ps.set_liked(want_liked);
        ps.set_likes(likes as i32);
    }
    if let Some(post_id) = post_id {
        let rt = runtime();
        let me = current_me();
        let me_username = me.clone();
        rt.spawn(async move {
            let _ = data::persist_like_toggle(&pool, &me, post_id, want_liked).await;
            if want_liked {
                // Re-share so my friends see the updated post.
                bump_ts_and_notify(post_id).await;
                // B path: push my like back to the post's canonical owner so it
                // is aggregated into their canonical copy.
                push_reaction_to_owner(
                    key,
                    chatx_core::moment::ReactionWire::Like { username: me_username },
                )
                .await;
            }
            reconcile_post_counts(weak, key, post_id);
        });
    }
}

fn toggle_detail_recommend(weak: slint::Weak<MainWindow>, key: i32) {
    let backend = BACKEND.lock().unwrap().clone();
    let pool = POOL.lock().unwrap().clone();
    let (Some(backend), Some(pool)) = (backend, pool) else {
        publish_detail_status(
            weak,
            key,
            SharedString::from("Not signed in or backend not ready"),
        );
        return;
    };
    let post_id = detail_key_post(&backend, key);
    let (want_recommended, recs) = {
        let mut g = backend.blocking_write();
        let (recommended, recs) = g.toggle_recommend(key);
        (recommended, recs)
    };
    if let Some(ui) = weak.upgrade() {
        publish_to_views(&ui.global::<AppState>(), backend.clone());
        let ps = ui.global::<PostDetailState>();
        ps.set_recommended(want_recommended);
        ps.set_recommends(recs as i32);
    }
    if let Some(post_id) = post_id {
        let rt = runtime();
        let me = current_me();
        let me_username = me.clone();
        rt.spawn(async move {
            let _ = data::persist_recommend_toggle(&pool, &me, post_id, want_recommended).await;
            propagate_recommend(post_id, want_recommended).await;
            // B path: push my recommend back to the post's canonical owner.
            if want_recommended {
                push_reaction_to_owner(
                    key,
                    chatx_core::moment::ReactionWire::Recommend {
                        username: me_username,
                    },
                )
                .await;
            }
            reconcile_post_counts(weak, key, post_id);
        });
    }
}

/// Make the detail page + in-memory feed row reflect the **authoritative DB**
/// counts after a like/recommend toggle has been persisted. Previously the
/// display value came from the in-memory `row.likes` (a local ±1) while first
/// load read the DB column — so the two sources could disagree (e.g. toggled in
/// the feed, then opened the detail before the write landed). After persist we
/// treat the DB as the single source of truth and re-publish both views from it.
fn reconcile_post_counts(weak: slint::Weak<MainWindow>, key: i32, post_id: i64) {
    let me = current_me();
    let pool = POOL.lock().unwrap().clone();
    let Some(pool) = pool else { return };
    let backend = BACKEND.lock().unwrap().clone();
    let Some(backend) = backend else { return };
    let rt = runtime();
    rt.spawn(async move {
        let me_id = match sqlite::users::get_by_username(&pool, &me).await.ok().flatten() {
            Some(u) => u.id,
            None => return,
        };
        let (i_liked, i_recommended) =
            match (
                sqlite::social_feed::has_liked(&pool, post_id, me_id).await,
                sqlite::social_feed::has_recommended(&pool, post_id, me_id).await,
            ) {
                (Ok(a), Ok(b)) => (a, b),
                _ => return,
            };
        let (likes, recs, comments) =
            match sqlite::social_feed::get_post(&pool, post_id).await.ok().flatten() {
                Some(p) => (p.like_count, p.recommend_count, p.comment_count),
                None => return,
            };

        // In-memory feed row (the discover card badge + counts).
        {
            let mut g = backend.blocking_write();
            if let Some(r) = g.discover.iter_mut().find(|r| r.key == key) {
                r.liked = i_liked;
                r.likes = likes;
                r.recommended = i_recommended;
                r.recommends = recs;
                r.comments = comments;
            }
        }

        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            let ps = ui.global::<PostDetailState>();
            if ps.get_key() == key {
                ps.set_liked(i_liked);
                ps.set_likes(likes as i32);
                ps.set_recommended(i_recommended);
                ps.set_recommends(recs as i32);
                ps.set_comments(comments as i32);
            }
            publish_to_views(&ui.global::<AppState>(), backend.clone());
        });
    });
}

fn add_post_comment(weak: slint::Weak<MainWindow>, key: i32, body: String) {
    let backend = BACKEND.lock().unwrap().clone();
    let pool = POOL.lock().unwrap().clone();
    let (Some(backend), Some(pool)) = (backend, pool) else {
        publish_detail_status(
            weak,
            key,
            SharedString::from("Not signed in or backend not ready"),
        );
        return;
    };
    let Some(post_id) = detail_key_post(&backend, key) else {
        publish_detail_status(weak, key, SharedString::from("Post is no longer available"));
        return;
    };
    let me = CLIENT
        .lock()
        .unwrap()
        .as_ref()
        .map(|c| c.user_id().to_string())
        .unwrap_or_default();
    let my_name = {
        let n = weak
            .clone()
            .upgrade()
            .map(|ui| ui.global::<AppState>().get_nickname().to_string())
            .unwrap_or_default();
        if n.is_empty() { me.clone() } else { n }
    };
    // Capture the post's canonical owner + identity for the B path (push the
    // comment back to the author's device so it's aggregated).
    let rt = runtime();
    rt.spawn(async move {
        let me_id = match sqlite::users::get_by_username(&pool, &me).await {
            Ok(Some(u)) => u.id,
            Ok(None) => {
                publish_detail_status(weak.clone(), key, SharedString::from("Comment failed"));
                return;
            }
            Err(e) => {
                publish_detail_status(
                    weak.clone(),
                    key,
                    SharedString::from(format!("Comment failed: {e}")),
                );
                return;
            }
        };
        match sqlite::social_feed::add_comment(&pool, post_id, me_id, &body, None).await {
            Ok(_) => {
                // Re-share this post so friends who have already pulled it
                // re-pull it and pick up the new comment (full comment text,
                // not just the count). Bumps the local row's timestamp and
                // notifies the signal server under our peer/user.
                bump_ts_and_notify(post_id).await;
                // B path: push my comment back to the post's canonical owner so
                // it's aggregated into their canonical copy (their friends then
                // pull it on their next round).
                {
                    let my_username = crate::current_me();
                    let created_at = sqlite::now_ms();
                    push_reaction_to_owner(
                        key,
                        chatx_core::moment::ReactionWire::Comment {
                            username: my_username,
                            content: body.clone(),
                            created_at,
                        },
                    )
                    .await;
                }
                // Bump the in-memory feed row so the discover card badge stays in
                // lock-step with the detail page (DB `comment_count` is bumped by
                // `add_comment` above; this keeps the two views consistent).
                {
                    let mut g = backend.blocking_write();
                    if let Some(r) = g.discover.iter_mut().find(|r| r.key == key) {
                        r.comments += 1;
                    }
                }
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak.upgrade() else { return };
                    let ps = ui.global::<PostDetailState>();
                    let mut list: Vec<CommentRow> = {
                        use slint::Model;
                        let m = ps.get_comment_list();
                        (0..m.row_count()).filter_map(|i| m.row_data(i)).collect()
                    };
                    let new = CommentRow {
                        name: SharedString::from(my_name),
                        text: SharedString::from(body),
                        is_mine: true,
                        time_label: SharedString::from("just now"),
                    };
                    list.insert(0, new);
                    ps.set_comment_list(slint::ModelRc::new(slint::VecModel::from(list)));
                    ps.set_comments((ps.get_comments() as i64 + 1) as i32);
                    ps.set_status(SharedString::new());
                    // Refresh the discover feed (and active search) so the new
                    // comment count is reflected on the card without a re-enter.
                    publish_to_views(&ui.global::<AppState>(), backend.clone());
                });
            }
            Err(e) => {
                publish_detail_status(
                    weak,
                    key,
                    SharedString::from(format!("Comment failed: {e}")),
                );
            }
        }
    });
}
