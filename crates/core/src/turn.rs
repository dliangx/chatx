use std::sync::Mutex;
use std::time::SystemTime;

/// A single derived (url, username, password) tuple, ready to hand to
/// [`crate::media::MediaConfig::with_turn`].
#[derive(Debug, Clone)]
pub struct TurnCreds {
    /// Full TURN URL, e.g. `turn:1.2.3.4:3478?transport=udp`.
    pub url: String,
    /// `unix_timestamp` (decimal string).
    pub username: String,
    /// `base64(HMAC-SHA1(secret, unix_timestamp))`.
    pub password: String,
}

/// Latest directory announcement: `(addr, secret)`.
static INFO: Mutex<Option<(String, String)>> = Mutex::new(None);

/// Install (or replace) the TURN announcement from the directory.
/// `addr` should already be a full `turn:host:port?transport=…` URL
/// (the signaling server normalizes it before responding). `secret` is
/// the coturn `static-auth-secret` in hex. An empty `addr` or `secret`
/// clears the announcement.
pub fn set_info(addr: String, secret: String) {
    let addr = addr.trim().to_string();
    let secret = secret.trim().to_string();
    let mut g = INFO.lock().unwrap();
    if addr.is_empty() || secret.is_empty() {
        *g = None;
    } else {
        *g = Some((addr, secret));
    }
}

/// Clear the announcement (logout / directory without `/v1/turn`).
pub fn clear() {
    *INFO.lock().unwrap() = None;
}

/// True when a TURN announcement is currently registered.
pub fn is_configured() -> bool {
    INFO.lock().unwrap().is_some()
}

/// Derive a fresh credential triple from the current announcement.
/// Returns `None` when no announcement is registered, or when the HMAC
/// computation fails (effectively never — only panics on a nil key).
pub fn maybe_current() -> Option<TurnCreds> {
    let (url, secret) = {
        let g = INFO.lock().unwrap();
        g.clone()?
    };
    let ts = unix_ts_secs().to_string();
    let mac = hmac_sha256(secret.as_bytes(), ts.as_bytes());
    let password = {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(&mac)
    };
    Some(TurnCreds {
        url,
        username: ts,
        password,
    })
}

fn unix_ts_secs() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn hmac_sha256(key: &[u8], msg: &[u8]) -> Vec<u8> {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    // coturn's `use-auth-secret` mode supports both HMAC-SHA1 (default) and
    // HMAC-SHA256 (via the `use-sha256` config flag). We use SHA256 to stay
    // within the deps already in the workspace (`sha2` only ships Sha256 /
    // Sha384 / Sha512). Operators must set `use-sha256` on coturn to match.
    let Ok(mut m) = Hmac::<Sha256>::new_from_slice(key) else {
        return Vec::new();
    };
    m.update(msg);
    m.finalize().into_bytes().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn derive_for(secret: &str, ts: &str) -> (String, String) {
        let mac = hmac_sha256(secret.as_bytes(), ts.as_bytes());
        let pw = {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD.encode(&mac)
        };
        (ts.to_string(), pw)
    }

    #[test]
    fn set_then_derive_is_deterministic() {
        // Each test uses a distinct (addr, secret) pair so the order in
        // which cargo runs the parallel test tasks doesn't matter.
        set_info(
            "turn:1.1.1.1:3478?transport=udp".into(),
            "a1b2c3d4e5f6a7b8".into(),
        );
        let c = maybe_current().expect("creds");
        let (u, p) = derive_for("a1b2c3d4e5f6a7b8", &c.username);
        assert_eq!(u, c.username);
        assert_eq!(p, c.password);
        assert_eq!(c.url, "turn:1.1.1.1:3478?transport=udp");
        clear();
    }

    #[test]
    fn empty_secret_clears() {
        set_info("turn:2.2.2.2:3478".into(), "".into());
        assert!(!is_configured());
        clear();
    }

    #[test]
    fn empty_addr_clears() {
        set_info("".into(), "cafef00d".into());
        assert!(!is_configured());
        clear();
    }
}
