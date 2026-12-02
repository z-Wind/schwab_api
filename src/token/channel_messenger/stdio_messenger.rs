//! A messenger that uses standard input/output.

use axum::extract::Query;
use http::Uri;
use oauth2::CsrfToken;
use std::sync::{Mutex, PoisonError};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader, stdin, stdout,
};
use tracing::instrument;

use super::{AuthContext, ChannelMessenger};
use crate::error::Error;
use crate::token::auth::AuthRequest;

/// How many times the user may paste a wrong URL before giving up.
const MAX_ATTEMPTS: usize = 3;

const PROMPT: &str = "Redirect URL> ";

#[derive(Debug, Default)]
pub struct StdioMessenger {
    context: Option<AuthContext>,
    /// Why this messenger is used as a fallback; shown once with the instructions.
    notice: Mutex<Option<String>>,
}

impl StdioMessenger {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Extracts the authorization code from a pasted callback address.
    ///
    /// Neither the address nor the code is ever logged: both are credentials.
    fn uri_to_auth_code(uri: &Uri, csrf: &CsrfToken) -> Result<String, Error> {
        let Query(query): Query<AuthRequest> = Query::try_from_uri(uri)
            .map_err(|e| Error::Token(format!("Invalid callback URI format: {e}")))?;

        query.into_code(csrf)
    }

    /// Parses what the user pasted. Tolerates surrounding whitespace and quotes.
    fn parse_input(input: &str, csrf: &CsrfToken) -> Result<String, Error> {
        let input = input.trim().trim_matches(|c| c == '"' || c == '\'');

        let uri: Uri = input
            .parse()
            .map_err(|e| Error::ChannelMessenger(format!("Invalid URL format: {e}")))?;

        Self::uri_to_auth_code(&uri, csrf)
    }

    /// Prompts for the callback address and reads it, retrying on invalid input.
    ///
    /// Everything the user needs to see is written directly to `writer` instead of going
    /// through `tracing`, and the prompt is always the last thing written before reading,
    /// so log output cannot bury it.
    async fn prompt_for_code<R, W>(
        reader: &mut R,
        writer: &mut W,
        csrf: &CsrfToken,
    ) -> Result<String, Error>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        for attempt in 1..=MAX_ATTEMPTS {
            writer.write_all(PROMPT.as_bytes()).await?;
            writer.flush().await?;

            // Nothing may log between the prompt and the read.
            let mut input = String::new();
            let bytes_read = reader.read_line(&mut input).await?;

            // Handle EOF (e.g., Ctrl+D or closed pipe) explicitly.
            if bytes_read == 0 {
                return Err(Error::ChannelMessenger(
                    "Unexpected EOF while reading from stdin".to_string(),
                ));
            }

            match Self::parse_input(&input, csrf) {
                Ok(code) => return Ok(code),
                Err(e) if attempt == MAX_ATTEMPTS => return Err(e),
                Err(e) => {
                    let message = format!(
                        "\nThat did not work: {e}\n\
                         Please copy the ENTIRE address from the browser's address bar \
                         ({} attempt(s) left).\n\n",
                        MAX_ATTEMPTS - attempt
                    );
                    writer.write_all(message.as_bytes()).await?;
                }
            }
        }

        unreachable!("the loop always returns on its last attempt")
    }
}

impl ChannelMessenger for StdioMessenger {
    #[instrument(skip(self, context), fields(redirect_url = %context.redirect_url))]
    async fn with_context(&mut self, context: AuthContext) -> Result<(), Error> {
        self.context = Some(context);
        tracing::debug!("stdio messenger configured");
        Ok(())
    }

    #[instrument(skip(self))]
    async fn send_auth_message(&self) -> Result<(), Error> {
        let context = self.context.as_ref().ok_or_else(|| {
            let err = "missing context for authentication";
            tracing::error!(reason = %err);
            Error::ChannelMessenger(err.to_string())
        })?;

        let auth_url = context.auth_url.clone();

        let notice = self
            .notice
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .map(|reason| {
                format!(
                    "\nAutomatic login could not be completed: {reason}\n\
                     Switching to the manual login flow.\n"
                )
            })
            .unwrap_or_default();

        let message = format!(
            r#"{notice}
**************************************************************

This is the manual login and token creation flow for schwab_api.
Please follow these instructions exactly:

 1. Open the following link by copy-pasting it into the browser
    of your choice. It can be a browser on ANOTHER device:

    {auth_url}

 2. Log in with your account credentials. You may be asked to
    perform two-factor authentication using text messaging or
    another method, as well as whether to trust the browser.

 3. When asked whether to allow your app access to your account,
    select "Allow".

 4. Your browser will be redirected to your callback URI. If you
    are on another device, the page may fail to load; that is
    expected. Copy the ENTIRE address from the address bar, paste
    it into the prompt below, and press Enter/Return.

    Log lines may scroll past the prompt. You can still paste
    the address and press Enter.

**************************************************************

"#
        );

        // The tracing event goes before anything the user has to react to.
        tracing::info!(
            url_len = %auth_url.as_str().len(),
            "displaying authentication instructions"
        );

        // Use async stdout and flush immediately so the text is visible right away.
        let mut stdout = stdout();
        stdout
            .write_all(message.as_bytes())
            .await
            .inspect_err(|e| {
                tracing::error!(error = %e, "failed to write instructions to stdout");
            })?;
        stdout.flush().await.inspect_err(|e| {
            tracing::error!(error = %e, "failed to flush stdout");
        })?;

        Ok(())
    }

    // No `#[instrument]` here: span events could print between the prompt and the read.
    async fn receive_auth_message(&self) -> Result<String, Error> {
        let context = self.context.as_ref().ok_or_else(|| {
            tracing::error!("context not configured; with_context must be called first");
            Error::ChannelMessenger("No context configured".to_string())
        })?;

        // Must come before the prompt.
        tracing::debug!("waiting for user to paste callback URL");

        // Use async stdin to avoid blocking Tokio worker threads.
        let mut reader = BufReader::new(stdin());
        let mut writer = stdout();

        Self::prompt_for_code(&mut reader, &mut writer, &context.csrf)
            .await
            .inspect_err(|e| {
                tracing::error!(error = %e, "failed to obtain the callback URL from stdin");
            })
    }

    fn notify_fallback(&self, reason: &str) {
        *self.notice.lock().unwrap_or_else(PoisonError::into_inner) = Some(reason.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use test_log::test;

    use super::*;

    #[test]
    fn test_uri_to_auth_code() {
        let csrf = CsrfToken::new("CSRF".to_string());
        let uri: Uri = format!("https://127.0.0.1:8080/?state={}&code=code", csrf.secret())
            .parse()
            .unwrap();
        let auth_code = StdioMessenger::uri_to_auth_code(&uri, &csrf).unwrap();
        assert_eq!(auth_code, "code");
    }

    #[test]
    fn test_uri_to_auth_code_success() {
        let csrf = CsrfToken::new("test_state".to_string());
        let uri = Uri::from_static("/callback?code=test_code&state=test_state");

        let result = StdioMessenger::uri_to_auth_code(&uri, &csrf);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), "test_code");
    }

    #[test]
    fn test_uri_to_auth_code_csrf_mismatch() {
        let csrf = CsrfToken::new("expected_state".to_string());
        let uri = Uri::from_static("/callback?code=test_code&state=wrong_state");

        let result = StdioMessenger::uri_to_auth_code(&uri, &csrf);
        assert!(matches!(result, Err(Error::Token(_))));
    }

    #[test]
    fn test_uri_to_auth_code_invalid_format() {
        let csrf = CsrfToken::new("test_state".to_string());
        let uri = Uri::from_static("/callback?invalid=params");

        let result = StdioMessenger::uri_to_auth_code(&uri, &csrf);
        assert!(matches!(result, Err(Error::Token(_))));
    }

    #[test]
    fn test_uri_to_auth_code_error_param() {
        let csrf = CsrfToken::new("s".to_string());
        let uri = Uri::from_static("/callback?error=access_denied&state=s");

        let err = StdioMessenger::uri_to_auth_code(&uri, &csrf).unwrap_err();
        assert!(err.to_string().contains("access_denied"));
    }

    #[test]
    fn test_uri_to_auth_code_empty_code() {
        let csrf = CsrfToken::new("s".to_string());
        let uri = Uri::from_static("/callback?code=&state=s");

        assert!(matches!(
            StdioMessenger::uri_to_auth_code(&uri, &csrf),
            Err(Error::Token(_))
        ));
    }

    #[test]
    fn test_parse_input_trims_whitespace_and_quotes() {
        let csrf = CsrfToken::new("s".to_string());
        let code =
            StdioMessenger::parse_input("  \"https://127.0.0.1:8080/?code=c&state=s\"\r\n", &csrf)
                .unwrap();
        assert_eq!(code, "c");
    }

    #[test(tokio::test)]
    async fn test_prompt_retries_then_succeeds() {
        let csrf = CsrfToken::new("s".to_string());
        let mut reader: &[u8] = b"not a url\nhttps://127.0.0.1/?code=c&state=wrong\nhttps://127.0.0.1/?code=c&state=s\n";
        let mut writer = Vec::new();

        let code = StdioMessenger::prompt_for_code(&mut reader, &mut writer, &csrf)
            .await
            .unwrap();

        assert_eq!(code, "c");
        let out = String::from_utf8(writer).unwrap();
        assert_eq!(out.matches(PROMPT).count(), 3);
        assert!(out.contains("1 attempt(s) left"));
    }

    #[test(tokio::test)]
    async fn test_prompt_gives_up_after_max_attempts() {
        let csrf = CsrfToken::new("s".to_string());
        let mut reader: &[u8] = b"bad\nbad\nbad\nhttps://127.0.0.1/?code=c&state=s\n";
        let mut writer = Vec::new();

        let result = StdioMessenger::prompt_for_code(&mut reader, &mut writer, &csrf).await;

        assert!(result.is_err());
        assert_eq!(
            String::from_utf8(writer).unwrap().matches(PROMPT).count(),
            MAX_ATTEMPTS
        );
    }

    #[test(tokio::test)]
    async fn test_prompt_is_the_last_output_before_reading() {
        let csrf = CsrfToken::new("s".to_string());
        let mut reader: &[u8] = b"";
        let mut writer = Vec::new();

        let err = StdioMessenger::prompt_for_code(&mut reader, &mut writer, &csrf)
            .await
            .unwrap_err();

        assert!(matches!(err, Error::ChannelMessenger(_)));
        assert_eq!(String::from_utf8(writer).unwrap(), PROMPT);
    }

    #[test(tokio::test)]
    async fn test_notice_is_shown_once() {
        let mut messenger = StdioMessenger::new();
        messenger
            .with_context(AuthContext {
                auth_url: "https://127.0.0.1:8081".parse().unwrap(),
                csrf: CsrfToken::new("CSRF".to_string()),
                redirect_url: "https://127.0.0.1:8081".parse().unwrap(),
            })
            .await
            .unwrap();

        messenger.notify_fallback("no browser");
        assert_eq!(
            messenger.notice.lock().unwrap().as_deref(),
            Some("no browser")
        );

        messenger.send_auth_message().await.unwrap();
        assert!(messenger.notice.lock().unwrap().is_none());
    }

    #[test(tokio::test)]
    #[ignore = "Testing manually for stdio verification. Should be --nocapture"]
    async fn test_stdio_messenger() {
        let context = AuthContext {
            auth_url: "https://127.0.0.1:8081".parse().unwrap(),
            csrf: CsrfToken::new("CSRF".to_string()),
            redirect_url: "https://127.0.0.1:8081".parse().unwrap(),
        };

        let mut messenger = StdioMessenger::new();
        messenger.with_context(context).await.unwrap();
        messenger.send_auth_message().await.unwrap();

        // you should input https://127.0.0.1:8081/?state=CSRF&code=code
        assert_eq!("code", messenger.receive_auth_message().await.unwrap());
    }
}
