//! The OAuth redirect (callback) as the user's browser delivers it.

use oauth2::CsrfToken;
use serde::Deserialize;

use crate::error::Error;

/// Query parameters of the OAuth redirect.
///
/// Every field is optional so that an abnormal callback (user pressed "Deny", missing
/// parameters, ...) can be reported precisely instead of being rejected by the extractor.
#[derive(Debug, Deserialize)]
pub(crate) struct AuthRequest {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

/// Makes text that came from a callback URL safe to log and to print on a terminal:
/// no control characters (escape sequences, newlines) and a bounded length.
pub(crate) fn sanitize(text: &str) -> String {
    const MAX_CHARS: usize = 200;

    text.chars()
        .filter(|c| !c.is_control())
        .take(MAX_CHARS)
        .collect()
}

impl AuthRequest {
    /// Whether the request carries any OAuth callback parameter at all.
    ///
    /// Anything else (a port scanner, a health check, another local program) is not a
    /// callback and must not abort a login that is still in progress.
    pub(super) fn is_callback(&self) -> bool {
        self.code.is_some() || self.state.is_some() || self.error.is_some()
    }

    /// Validates the callback and returns the authorization code.
    ///
    /// The code itself is never written to the error message or to the logs. The error
    /// text comes from the URL, which anybody can craft, so it is sanitized.
    pub(super) fn into_code(self, csrf: &CsrfToken) -> Result<String, Error> {
        if let Some(error) = self.error {
            let error = sanitize(&error);
            let description = sanitize(&self.error_description.unwrap_or_default());
            return Err(Error::InvalidCallback(format!(
                "authorization server returned error `{error}` {description}"
            )));
        }

        let state = self
            .state
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::InvalidCallback("callback is missing `state`".to_string()))?;
        if &state != csrf.secret() {
            return Err(Error::InvalidCallback("CSRF token mismatch".to_string()));
        }

        self.code
            .filter(|c| !c.is_empty())
            .ok_or_else(|| Error::InvalidCallback("callback is missing `code`".to_string()))
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn test_is_callback() {
        let request = |code: Option<&str>, state: Option<&str>, error: Option<&str>| AuthRequest {
            code: code.map(str::to_owned),
            state: state.map(str::to_owned),
            error: error.map(str::to_owned),
            error_description: None,
        };

        assert!(!request(None, None, None).is_callback());
        assert!(request(Some("c"), None, None).is_callback());
        assert!(request(None, Some("s"), None).is_callback());
        assert!(request(None, None, Some("access_denied")).is_callback());
    }

    #[test]
    fn test_callback_error_text_is_sanitized() {
        let csrf = CsrfToken::new("s".to_string());
        let request = AuthRequest {
            code: None,
            state: Some("s".to_string()),
            error: Some("\u{1b}[31mevil\u{7}".to_string()),
            error_description: Some(format!("line1\nline2{}", "x".repeat(500))),
        };

        let message = request.into_code(&csrf).unwrap_err().to_string();

        assert!(!message.chars().any(char::is_control), "{message:?}");
        assert!(message.len() < 400, "the text must be bounded");
        assert!(message.contains("evil"));
    }

    #[test]
    fn test_auth_request_into_code() {
        let csrf = CsrfToken::new("s".to_string());
        let request = |code: Option<&str>, state: Option<&str>, error: Option<&str>| AuthRequest {
            code: code.map(str::to_owned),
            state: state.map(str::to_owned),
            error: error.map(str::to_owned),
            error_description: None,
        };

        assert_eq!(
            request(Some("c"), Some("s"), None)
                .into_code(&csrf)
                .unwrap(),
            "c"
        );
        for bad in [
            request(Some("c"), Some("other"), None),
            request(Some("c"), None, None),
            request(None, Some("s"), None),
            request(Some(""), Some("s"), None),
            request(None, Some("s"), Some("access_denied")),
        ] {
            assert!(matches!(
                bad.into_code(&csrf),
                Err(Error::InvalidCallback(_))
            ));
        }
    }
}
