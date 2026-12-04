//! A messenger that uses standard input/output.

use axum::extract::Query;
use http::Uri;
use oauth2::CsrfToken;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader, stdin, stdout,
};

use super::{AuthContext, Authorization, ChannelMessenger, Rejection};
use crate::error::Error;
use crate::token::callback::AuthRequest;

/// How many times the user may paste a wrong URL before giving up.
const MAX_ATTEMPTS: usize = 3;

/// How many times a login is started over when the authorization server rejects the code.
const MAX_LOGINS: usize = 3;

const PROMPT: &str = "Redirect URL> ";

/// Takes the user through the login by hand: it prints a link, and the user pastes the
/// address their browser was redirected to.
///
/// Works with a browser on another device, which makes it the natural fallback for the
/// local server.
#[derive(Debug, Default, Clone, Copy)]
pub struct StdioMessenger;

impl StdioMessenger {
    #[must_use]
    pub fn new() -> Self {
        Self
    }

    /// Extracts the authorization code from a pasted callback address.
    ///
    /// Neither the address nor the code is ever logged: both are credentials.
    fn uri_to_auth_code(uri: &Uri, csrf: &CsrfToken) -> Result<String, Error> {
        let Query(query): Query<AuthRequest> = Query::try_from_uri(uri)
            .map_err(|e| Error::InvalidCallback(format!("Invalid callback URI format: {e}")))?;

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

impl StdioMessenger {
    /// What the user is shown before the prompt.
    fn instructions(context: &AuthContext) -> String {
        let notice = context
            .notice
            .as_ref()
            .map(|reason| {
                format!(
                    "\nAutomatic login could not be completed: {reason}\n\
                     Switching to the manual login flow.\n"
                )
            })
            .unwrap_or_default();
        let auth_url = &context.auth_url;

        format!(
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
        )
    }

    /// One login over any reader and writer.
    ///
    /// Each round shows a new link (a rejected code is spent, and so is its CSRF state) and
    /// asks for the address the browser ended up at.
    ///
    /// Nothing here is instrumented: a tracing event between the instructions and the read
    /// could scroll the prompt away.
    async fn login_with<R, W, A>(
        reader: &mut R,
        writer: &mut W,
        auth: &A,
    ) -> Result<A::Output, Error>
    where
        R: AsyncBufRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send,
        A: Authorization,
    {
        for round in 1..=MAX_LOGINS {
            let context = auth.new_context();

            // The tracing events go before anything the user has to react to.
            tracing::info!(
                url_len = %context.auth_url.as_str().len(),
                "displaying authentication instructions"
            );
            tracing::debug!("waiting for user to paste callback URL");

            writer
                .write_all(Self::instructions(&context).as_bytes())
                .await
                .map_err(Error::from)?;

            let code = Self::prompt_for_code(reader, writer, &context.csrf)
                .await
                .map_err(|e| {
                    tracing::error!(error = %e, "failed to obtain the callback URL from stdin");
                    // The terminal failed this login; another channel may still work.
                    Error::ChannelMessenger(e.to_string())
                })?;

            match auth.exchange(code).await {
                Ok(output) => return Ok(output),
                Err(Rejection::Rejected(reason)) if round < MAX_LOGINS => {
                    let message = format!(
                        "\nThe authorization server did not accept that login: {reason}\n\
                         Starting over with a new link ({} attempt(s) left).\n",
                        MAX_LOGINS - round
                    );
                    writer
                        .write_all(message.as_bytes())
                        .await
                        .map_err(Error::from)?;
                }
                Err(rejection) => return Err(rejection.into()),
            }
        }

        unreachable!("the loop always returns on its last round")
    }
}

impl ChannelMessenger for StdioMessenger {
    async fn login<A: Authorization>(&self, auth: &A) -> Result<A::Output, Error> {
        // Use async stdin/stdout to avoid blocking Tokio worker threads.
        Self::login_with(&mut BufReader::new(stdin()), &mut stdout(), auth).await
    }
}

#[cfg(test)]
mod tests {
    use test_log::test;

    use super::*;
    use crate::token::channel_messenger::mock::{Answer, MockAuth};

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
        assert!(matches!(result, Err(Error::InvalidCallback(_))));
    }

    #[test]
    fn test_uri_to_auth_code_invalid_format() {
        let csrf = CsrfToken::new("test_state".to_string());
        let uri = Uri::from_static("/callback?invalid=params");

        let result = StdioMessenger::uri_to_auth_code(&uri, &csrf);
        assert!(matches!(result, Err(Error::InvalidCallback(_))));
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
            Err(Error::InvalidCallback(_))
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

    /// The messenger's output for a scripted conversation.
    async fn converse(input: &[u8], auth: &MockAuth) -> (Result<String, Error>, String) {
        let mut reader = input;
        let mut writer = Vec::new();
        let result = StdioMessenger::login_with(&mut reader, &mut writer, auth).await;
        (result, String::from_utf8(writer).unwrap())
    }

    #[test(tokio::test)]
    async fn test_login_reads_the_pasted_address() {
        let auth = MockAuth::with_fixed_csrf("s");

        let (result, out) = converse(b"https://127.0.0.1/?code=c&state=s\n", &auth).await;

        assert_eq!(result.unwrap(), "c");
        assert!(out.contains("https://auth.example/login"), "{out}");
        assert!(out.ends_with(PROMPT), "the prompt must come last: {out:?}");
    }

    #[test(tokio::test)]
    async fn test_login_shows_why_it_is_a_fallback() {
        let mut context = MockAuth::default().new_context();
        assert!(!StdioMessenger::instructions(&context).contains("could not be completed"));

        context.notice = Some("no browser".to_string());
        let shown = StdioMessenger::instructions(&context);
        assert!(
            shown.contains("could not be completed: no browser"),
            "{shown}"
        );
    }

    #[test(tokio::test)]
    async fn test_a_rejected_code_starts_over_with_a_new_link() {
        let auth = MockAuth::with_fixed_csrf("s");
        auth.answer(Answer::Reject("expired"));

        let (result, out) = converse(
            b"https://127.0.0.1/?code=bad&state=s\nhttps://127.0.0.1/?code=good&state=s\n",
            &auth,
        )
        .await;

        assert_eq!(result.unwrap(), "good");
        assert_eq!(auth.exchanged(), ["bad", "good"]);
        assert_eq!(auth.contexts().len(), 2, "every round has its own context");
        assert!(out.contains("did not accept that login: expired"), "{out}");
        assert_eq!(out.matches("manual login and token creation").count(), 2);
        assert!(out.ends_with(PROMPT), "{out:?}");
    }

    #[test(tokio::test)]
    async fn test_gives_up_after_too_many_rejected_codes() {
        let auth = MockAuth::with_fixed_csrf("s");
        for _ in 0..MAX_LOGINS {
            auth.answer(Answer::Reject("expired"));
        }
        let line = b"https://127.0.0.1/?code=c&state=s\n".repeat(MAX_LOGINS + 1);

        let (result, _) = converse(&line, &auth).await;

        assert!(matches!(result, Err(Error::CodeRejected(_))), "{result:?}");
        assert_eq!(auth.exchanged().len(), MAX_LOGINS);
    }

    #[test(tokio::test)]
    async fn test_a_failed_exchange_is_not_retried() {
        let auth = MockAuth::with_fixed_csrf("s");
        auth.answer(Answer::Fail("invalid client"));
        let line = b"https://127.0.0.1/?code=c&state=s\n".repeat(2);

        let (result, _) = converse(&line, &auth).await;

        assert!(
            matches!(&result, Err(e) if !e.is_channel_failure()),
            "{result:?}"
        );
        assert_eq!(auth.exchanged().len(), 1);
    }

    #[test(tokio::test)]
    #[ignore = "Testing manually for stdio verification. Should be --nocapture"]
    async fn test_stdio_messenger() {
        let auth = MockAuth::with_fixed_csrf("CSRF").with_redirect_url("https://127.0.0.1:8081");

        // you should input https://127.0.0.1:8081/?state=CSRF&code=code
        assert_eq!("code", StdioMessenger.login(&auth).await.unwrap());
    }
}
