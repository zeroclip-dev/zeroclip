//! Discord webhooks: the first destination.
//!
//! A webhook upload is a multipart POST to a URL — no OAuth, no quota, no API
//! project, no audit. The catch is size: the free per-file cap has changed four
//! times in as many years (20 MB as of August 2026, Nitro Basic 50 MB, Nitro 500
//! MB). So the limit is a *learned* value, not a constant: start from
//! [`ASSUMED_LIMIT_BYTES`], and when Discord rejects a file as too large
//! (HTTP 413), remember a lower limit for that webhook.
//!
//! Clips over the limit need either a "compress for Discord" re-encode (the one
//! deliberate exception to the zero-encode rule) or a link fallback.

use std::sync::Mutex;

use crate::{
    AuthState, BoxFuture, ClipUpload, Destination, ProgressSink, UploadError, UploadedUrl,
};

/// Starting guess for the per-file limit on a free account. Refined at runtime.
pub const ASSUMED_LIMIT_BYTES: u64 = 20 * 1024 * 1024;

/// A Discord channel webhook.
pub struct DiscordWebhook {
    url: String,
    learned_limit: Mutex<Option<u64>>,
}

/// The URL carries the token, so `Debug` never prints it.
impl std::fmt::Debug for DiscordWebhook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiscordWebhook")
            .field("url", &"<redacted>")
            .field("learned_limit", &self.learned_limit)
            .finish()
    }
}

/// Allowed Discord webhook hosts (`https://<host>/api/webhooks/<id>/<token>`).
const ALLOWED_HOSTS: &[&str] = &[
    "discord.com",
    "discordapp.com",
    "ptb.discord.com",
    "canary.discord.com",
    "ptb.discordapp.com",
    "canary.discordapp.com",
];

/// Returns whether `url` is a valid HTTPS Discord webhook URL (`discord.com`, `discordapp.com`,
/// `ptb.`, or `canary.`, with `/api/webhooks/<numeric_id>/<token>` or
/// `/api/v<N>/webhooks/<numeric_id>/<token>` and no userinfo, query string, or fragment).
#[must_use]
pub fn is_valid_webhook_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let Some((host, path)) = rest.split_once('/') else {
        return false;
    };
    if !ALLOWED_HOSTS.contains(&host) {
        return false;
    }
    let Some(after_api) = path.strip_prefix("api/") else {
        return false;
    };
    let after_webhooks = if let Some(tail) = after_api.strip_prefix("webhooks/") {
        tail
    } else if let Some(v_rest) = after_api.strip_prefix('v') {
        let Some((ver, tail)) = v_rest.split_once("/webhooks/") else {
            return false;
        };
        if ver.is_empty() || !ver.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        tail
    } else {
        return false;
    };
    let Some((id, token)) = after_webhooks.split_once('/') else {
        return false;
    };
    !id.is_empty()
        && id.bytes().all(|b| b.is_ascii_digit())
        && !token.is_empty()
        && token.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

impl DiscordWebhook {
    /// A destination posting to `url` (`https://discord.com/api/webhooks/<id>/<token>`).
    /// The URL is a secret: anyone holding it can post to the channel.
    #[must_use]
    pub fn new(url: impl Into<String>) -> Self {
        Self { url: url.into(), learned_limit: Mutex::new(None) }
    }

    /// Validates `url` with [`is_valid_webhook_url`] before constructing a [`DiscordWebhook`].
    ///
    /// # Errors
    /// [`UploadError::Rejected`] if `url` is not a valid HTTPS Discord webhook URL.
    pub fn try_new(url: impl Into<String>) -> Result<Self, UploadError> {
        let url = url.into();
        if !is_valid_webhook_url(&url) {
            return Err(UploadError::Rejected("invalid Discord webhook URL".into()));
        }
        Ok(Self { url, learned_limit: Mutex::new(None) })
    }

    /// The webhook URL.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }
}

impl Destination for DiscordWebhook {
    fn id(&self) -> &'static str {
        "discord"
    }

    fn name(&self) -> &str {
        "Discord"
    }

    fn max_size(&self) -> Option<u64> {
        let learned = *self.learned_limit.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        Some(learned.unwrap_or(ASSUMED_LIMIT_BYTES))
    }

    fn auth_state(&self) -> AuthState {
        AuthState::NotRequired
    }

    fn upload<'a>(
        &'a self,
        clip: &'a ClipUpload,
        progress: ProgressSink,
    ) -> BoxFuture<'a, Result<UploadedUrl, UploadError>> {
        let _ = (clip, progress);
        todo!(
            "Phase 6: reqwest multipart POST (payload_json + files[0]) with ?wait=true; \
             on 413 lower `learned_limit`; return the attachment URL from the response"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_does_not_leak_the_token() {
        let hook = DiscordWebhook::new("https://discord.com/api/webhooks/1/SECRETTOKEN");
        assert!(!format!("{hook:?}").contains("SECRETTOKEN"));
    }

    #[test]
    fn webhook_url_validation_allows_official_hosts_and_rejects_others() {
        for valid in [
            "https://discord.com/api/webhooks/123456789/abc_DEF-012.xyz",
            "https://discordapp.com/api/webhooks/123456789/token",
            "https://ptb.discord.com/api/webhooks/123456789/token",
            "https://canary.discord.com/api/webhooks/123456789/token",
            "https://discord.com/api/v10/webhooks/123456789/token",
        ] {
            assert!(is_valid_webhook_url(valid), "should accept {valid}");
            assert!(DiscordWebhook::try_new(valid).is_ok(), "try_new should accept {valid}");
        }
        for invalid in [
            "http://discord.com/api/webhooks/123/token",
            "https://discord.com.evil.com/api/webhooks/123/token",
            "https://user@discord.com/api/webhooks/123/token",
            "https://discord.com:443/api/webhooks/123/token",
            "https://discord.com/api/webhooks/notanumber/token",
            "https://discord.com/api/webhooks/123/",
            "https://discord.com/api/webhooks/123/tok/extra",
            "https://discord.com/api/webhooks/123/token?wait=true",
            "https://discord.com/api/webhooks/123/token#frag",
            "https://discord.com/api/webhooks/123/tok en",
        ] {
            assert!(!is_valid_webhook_url(invalid), "should reject {invalid}");
            assert!(
                matches!(DiscordWebhook::try_new(invalid), Err(UploadError::Rejected(_))),
                "try_new should reject {invalid}"
            );
        }
    }
}
