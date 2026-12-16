//! Secret wrappers that keep credentials out of logs, UI strings, and serialized payloads.

use std::fmt;

/// A credential token (such as a Linear API key or OAuth bearer token).
///
/// Intentionally does not implement `Display` or `Serialize`, and redacts its
/// value in `Debug` output so it cannot accidentally leak into rendered views,
/// error banners, or logs.
#[derive(Clone, PartialEq, Eq)]
pub struct AuthToken(String);

impl AuthToken {
    /// Wrap a non-empty trimmed token; returns `None` if blank.
    #[must_use]
    pub fn new(raw: impl Into<String>) -> Option<Self> {
        let trimmed = raw.into().trim().to_owned();
        if trimmed.is_empty() {
            None
        } else {
            Some(Self(trimmed))
        }
    }

    /// Format as an HTTP `Authorization` header value for Linear API / uploads.
    ///
    /// Personal API keys (`lin_api_...`) are sent raw per Linear's API spec;
    /// OAuth tokens are prefixed with `Bearer `.
    #[must_use]
    pub fn linear_auth_header(&self) -> String {
        if self.0.starts_with("lin_api_") {
            self.0.clone()
        } else {
            format!("Bearer {}", self.0)
        }
    }

    /// Access the raw token only at the HTTP client boundary.
    #[must_use]
    pub fn expose_for_http(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for AuthToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AuthToken([REDACTED])")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_tokens_are_rejected() {
        assert!(AuthToken::new("").is_none());
        assert!(AuthToken::new("   \n\t ").is_none());
    }

    #[test]
    fn debug_never_reveals_token_value() {
        let tok = AuthToken::new("lin_api_test_00000000000000000000").unwrap();
        let dbg = format!("{tok:?}");
        assert_eq!(dbg, "AuthToken([REDACTED])");
        assert!(!dbg.contains("lin_api_"));
    }

    #[test]
    fn linear_header_formats_api_key_and_bearer_correctly() {
        let api_key = AuthToken::new("  lin_api_test_00000000000000000000 \n").unwrap();
        assert_eq!(
            api_key.linear_auth_header(),
            "lin_api_test_00000000000000000000"
        );
        assert_eq!(
            api_key.expose_for_http(),
            "lin_api_test_00000000000000000000"
        );

        let oauth = AuthToken::new("oauth_tok_abc").unwrap();
        assert_eq!(oauth.linear_auth_header(), "Bearer oauth_tok_abc");
    }
}
