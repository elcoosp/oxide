//! Moved verbatim from lib.rs by `scripts/split_cli.py` (V2-A01).

use crate::SESSION_TTL_SECS;

pub(crate) fn session_ttl_secs() -> u64 {
    SESSION_TTL_SECS.load(std::sync::atomic::Ordering::Relaxed)
}

/// The framework's session cookie name — the ONE definition site (the
/// `Set-Cookie` emission here and the §13.4 stream binding source the
/// stream wiring injects both spell it through this constant, so a rename
/// cannot split the two sides).
pub(crate) const SESSION_COOKIE_NAME: &str = "oxide_session";

/// Set the session cookie TTL. Called by the CLI at server start from
/// `cfg.security.session_ttl_secs`.
pub(crate) fn set_session_ttl(ttl: u64) {
    SESSION_TTL_SECS.store(ttl, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn encode_session_cookie(
    after: Option<&serde_json::Value>,
    before: Option<&serde_json::Value>,
    codec: Option<&oxide_fw_server::SessionCodec>,
) -> Option<String> {
    let codec = codec?;
    let after = after?;
    let ttl_secs = session_ttl_secs();
    // Unchanged object → no cookie. `Some({})` (the worker's default for a
    // project with no inbound cookie) equals `None` before → not a change.
    let is_empty_object = after.as_object().is_some_and(serde_json::Map::is_empty);
    let changed = match (after, before) {
        (a, Some(b)) => a != b,
        (a, None) => !is_empty_object && !a.is_null(),
    };
    if !changed {
        return None;
    }
    let mut sess = oxide_fw_server::Session::new();
    if let Some(obj) = after.as_object() {
        for (k, v) in obj {
            sess.insert(k.clone(), v.clone());
        }
    }
    match sess.encode(codec) {
        Ok(token) => Some(format!(
            "{SESSION_COOKIE_NAME}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={ttl_secs}"
        )),
        Err(e) => {
            tracing::warn!(error = %e.0.message, "session encode failed; cookie not set");
            None
        }
    }
}
