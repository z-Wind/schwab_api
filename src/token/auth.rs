use oauth2::{
    AuthUrl, AuthorizationCode, ClientId, ClientSecret, CsrfToken, EndpointNotSet, EndpointSet,
    HttpClientError, RedirectUrl, RefreshToken, Scope, TokenResponse, TokenUrl,
    basic::{BasicClient, BasicErrorResponseType, BasicRequestTokenError, BasicTokenResponse},
};
use oauth2_reqwest::ReqwestClient;
use reqwest::Client;
use serde::Deserialize;
use std::{path::Path, sync::LazyLock, time::Duration};
use tokio::sync::Mutex;
use tracing::instrument;
use url::Url;

use super::channel_messenger::{AuthContext, ChannelMessenger};
use crate::error::Error;
use crate::token::Token;

const SCHWAB_AUTH_URL: &str = "https://api.schwabapi.com/v1/oauth/authorize";
const SCHWAB_TOKEN_URL: &str = "https://api.schwabapi.com/v1/oauth/token";

type RequestTokenError = BasicRequestTokenError<HttpClientError<reqwest::Error>>;

/// Query parameters of the OAuth redirect.
///
/// Every field is optional so that an abnormal callback (user pressed "Deny", missing
/// parameters, ...) can be reported precisely instead of being rejected by the extractor.
#[derive(Debug, Deserialize)]
pub(super) struct AuthRequest {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

/// Makes text that came from a callback URL safe to log and to print on a terminal:
/// no control characters (escape sequences, newlines) and a bounded length.
fn sanitize(text: &str) -> String {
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
            return Err(Error::Token(format!(
                "authorization server returned error `{error}` {description}"
            )));
        }

        let state = self
            .state
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::Token("callback is missing `state`".to_string()))?;
        if &state != csrf.secret() {
            return Err(Error::Token("CSRF token mismatch".to_string()));
        }

        self.code
            .filter(|c| !c.is_empty())
            .ok_or_else(|| Error::Token("callback is missing `code`".to_string()))
    }
}

/// The authorization server answered, but refused the code (expired, already used,
/// malformed), so logging in again can help.
///
/// Schwab does not always answer with a standard OAuth error response. A bad code can come
/// back as a body the oauth2 crate cannot parse (`Parse`) or as an empty one (`Other`), so
/// those count as rejected too. Only the cases where logging in again cannot help are
/// excluded: no answer at all (network failure) and explicitly bad client credentials.
fn is_code_rejected(err: &RequestTokenError) -> bool {
    match err {
        oauth2::RequestTokenError::Request(_) => false,
        oauth2::RequestTokenError::ServerResponse(resp) => !matches!(
            resp.error(),
            BasicErrorResponseType::InvalidClient | BasicErrorResponseType::UnauthorizedClient
        ),
        _ => true,
    }
}

/// A readable description of a failed token request.
///
/// "Failed to parse server response" alone says nothing, so when the server answered with
/// something that is not a standard OAuth error, a short sanitized piece of its answer is
/// added. It is left out when it could hold credentials.
fn describe(err: &RequestTokenError) -> String {
    if let oauth2::RequestTokenError::Parse(_, body) = err {
        if body.is_empty() {
            return err.to_string();
        }

        let Ok(text) = std::str::from_utf8(body) else {
            return format!("{err}; server response: {}", describe_binary(body));
        };
        let may_hold_credentials = ["access_token", "refresh_token", "id_token"]
            .iter()
            .any(|key| text.contains(key));

        if !may_hold_credentials && !text.trim().is_empty() {
            return format!("{err}; server response: {}", sanitize(text));
        }
    }

    err.to_string()
}

/// A body that is not text (typically compressed data the HTTP client did not decode) is
/// never printed: it would only fill the terminal with garbage. Its size and first bytes
/// are enough to recognize what it is.
fn describe_binary(body: &[u8]) -> String {
    let kind = match body {
        [0x1f, 0x8b, ..] => ", looks like gzip",
        [0x28, 0xb5, 0x2f, 0xfd, ..] => ", looks like zstd",
        _ => "",
    };
    let head = body
        .iter()
        .take(4)
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ");

    format!(
        "<{} bytes of non-text data{kind}; first bytes: {head}>",
        body.len()
    )
}

/// The request never got an answer (no connection, DNS failure, timeout, ...).
///
/// Logging in again cannot fix that, so it must not start an interactive login.
pub(super) fn is_network_error(err: &RequestTokenError) -> bool {
    matches!(err, oauth2::RequestTokenError::Request(_))
}

/// How long to wait when checking that the authorization server can be reached.
const REACHABILITY_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub(super) struct Authorizer<CM: ChannelMessenger> {
    oauth2_client:
        BasicClient<EndpointSet, EndpointNotSet, EndpointNotSet, EndpointNotSet, EndpointSet>,
    async_client: ReqwestClient,
    /// Used for the reachability check before a login is started.
    http: Client,
    token_endpoint: Url,
    /// Held for the whole of an authorization round: rounds never overlap, and every
    /// round installs a fresh [`AuthContext`] (new CSRF state) through `&mut`.
    messenger: Mutex<CM>,
    redirect_url: Url,
}

impl<CM: ChannelMessenger> Authorizer<CM> {
    #[instrument(skip_all, fields(redirect_url = %redirect_url))]
    pub(super) async fn new(
        app_key: String,
        secret: String,
        redirect_url: String,
        async_client: Client,
        messenger: CM,
    ) -> Result<Self, Error> {
        static AUTH_URL: LazyLock<AuthUrl> = LazyLock::new(|| {
            AuthUrl::new(SCHWAB_AUTH_URL.to_string()).expect("Invalid SCHWAB_AUTH_URL")
        });
        static TOKEN_URL: LazyLock<TokenUrl> = LazyLock::new(|| {
            TokenUrl::new(SCHWAB_TOKEN_URL.to_string()).expect("Invalid SCHWAB_TOKEN_URL")
        });

        Self::with_endpoints(
            app_key,
            secret,
            redirect_url,
            async_client,
            messenger,
            AUTH_URL.clone(),
            TOKEN_URL.clone(),
        )
        .await
    }

    /// Like [`new`](Self::new), with explicit OAuth endpoints (the tests point them at a
    /// mock server).
    #[instrument(skip_all, fields(redirect_url = %redirect_url))]
    pub(super) async fn with_endpoints(
        app_key: String,
        secret: String,
        redirect_url: String,
        async_client: Client,
        messenger: CM,
        auth_url: AuthUrl,
        token_url: TokenUrl,
    ) -> Result<Self, Error> {
        let redirect_url = RedirectUrl::new(redirect_url).map_err(|e| {
            tracing::error!(error = %e, "invalid redirect URL provided");
            Error::Config(format!("Invalid redirect URL: {e}"))
        })?;

        let redirect_url_raw = redirect_url.url().clone();

        let token_endpoint = token_url.url().clone();
        let oauth2_client = BasicClient::new(ClientId::new(app_key))
            .set_client_secret(ClientSecret::new(secret))
            .set_auth_uri(auth_url)
            .set_token_uri(token_url)
            .set_redirect_uri(redirect_url);

        let http = async_client.clone();
        let async_client = ReqwestClient::from(async_client);
        let mut auth = Authorizer {
            oauth2_client,
            async_client,
            http,
            token_endpoint,
            messenger: Mutex::new(messenger),
            redirect_url: redirect_url_raw,
        };

        // Validate the messenger configuration early. Every authorization round installs
        // its own fresh context again, so this one is only used for this check.
        tracing::debug!("validating messenger with an initial auth context");
        let context = auth.create_auth_context();
        auth.messenger
            .get_mut()
            .with_context(context)
            .await
            .inspect_err(|e| {
                tracing::error!(error = %e, "failed to initialize messenger with auth context");
            })?;

        tracing::info!("Schwab OAuth2 authorizer initialized successfully");
        Ok(auth)
    }

    /// Fails early, before the user is sent to a login page, when this machine cannot reach
    /// the authorization server: they could log in, but the code could never be exchanged.
    ///
    /// Any HTTP response proves the server is reachable, whatever its status.
    async fn ensure_reachable(&self) -> Result<(), Error> {
        match self
            .http
            .get(self.token_endpoint.clone())
            .timeout(REACHABILITY_TIMEOUT)
            .send()
            .await
        {
            Ok(_) => Ok(()),
            Err(e) if e.is_connect() || e.is_timeout() => {
                let host = self.token_endpoint.host_str().unwrap_or_default();
                tracing::error!(error = %e, host, "authorization server is not reachable");
                Err(Error::Token(format!(
                    "cannot reach {host} ({e}); no login was started, check the network connection"
                )))
            }
            // Anything else is reported with more detail by the token exchange itself.
            Err(e) => {
                tracing::debug!(error = %e, "reachability check failed in an unexpected way");
                Ok(())
            }
        }
    }

    #[cfg(test)]
    pub(super) async fn messenger(&self) -> tokio::sync::MutexGuard<'_, CM> {
        self.messenger.lock().await
    }

    #[instrument(skip(self))]
    async fn authorize(&self) -> Result<Token, Error> {
        self.ensure_reachable().await?;

        let mut messenger = self.messenger.lock().await;

        // A new attempt always gets a new CSRF state and a new authorization URL.
        messenger
            .with_context(self.create_auth_context())
            .await
            .inspect_err(|e| {
                tracing::error!(error = %e, "failed to initialize messenger with auth context");
            })?;

        let token_result = loop {
            messenger.send_auth_message().await?;

            tracing::debug!("waiting for user to provide authorization code/URL");
            let raw_message = messenger.receive_auth_message().await.inspect_err(|e| {
                tracing::error!(error = %e, "failed to receive authorization message");
            })?;

            tracing::info!("exchanging authorization code for tokens");
            match self
                .refresh_token(AuthorizationCode::new(raw_message))
                .await
            {
                Ok(token_result) => {
                    messenger.notify_result(true);
                    break token_result;
                }
                Err(e) if is_code_rejected(&e) => {
                    messenger.notify_result(false);
                    let reason = describe(&e);
                    tracing::warn!(error = %reason, "authorization code was rejected");
                    if messenger.fallback(self.create_auth_context()).await? {
                        messenger.notify_fallback(&format!(
                            "the authorization server rejected the authorization code ({reason})"
                        ));
                        continue;
                    }
                    return Err(Error::Token(reason));
                }
                Err(e) => {
                    messenger.notify_result(false);
                    let reason = describe(&e);
                    tracing::error!(error = %reason, "token exchange failed");
                    return Err(Error::Token(reason));
                }
            }
        };
        drop(messenger);

        let token = Token {
            refresh: token_result
                .refresh_token()
                .ok_or_else(|| {
                    tracing::error!("missing refresh_token in API response");
                    Error::Token("No refresh token received".into())
                })?
                .secret()
                .clone(),
            refresh_expires_in: chrono::Utc::now()
                .checked_add_signed(super::REFRESH_TOKEN_LIFETIME)
                .ok_or_else(|| Error::Token("Invalid refresh expiration calculation".into()))?,

            access: token_result.access_token().secret().clone(),
            access_expires_in: chrono::Utc::now()
                .checked_add_signed(super::ACCESS_TOKEN_LIFETIME)
                .ok_or_else(|| Error::Token("Invalid access expiration calculation".into()))?,

            type_: token_result.token_type().as_ref().to_string(),
        };

        tracing::info!(
            token_type = %token.type_,
            "token authorization completed successfully"
        );

        Ok(token)
    }

    fn auth_code_url(&self) -> (Url, CsrfToken) {
        let (auth_url, csrf_token) = self
            .oauth2_client
            .authorize_url(CsrfToken::new_random)
            .add_scope(Scope::new("readonly".to_string()))
            .url();
        (auth_url, csrf_token)
    }

    #[instrument(skip(self, auth_code))]
    async fn refresh_token(
        &self,
        auth_code: AuthorizationCode,
    ) -> Result<BasicTokenResponse, RequestTokenError> {
        self.oauth2_client
            .exchange_code(auth_code)
            .request_async(&self.async_client)
            .await
    }

    #[instrument(skip(self, refresh_token))]
    pub(super) async fn access_token(
        &self,
        refresh_token: &str,
    ) -> Result<BasicTokenResponse, RequestTokenError> {
        tracing::debug!("exchanging refresh token for new access token");

        let refresh_token = RefreshToken::new(refresh_token.to_string());
        let result = self
            .oauth2_client
            .exchange_refresh_token(&refresh_token)
            .request_async(&self.async_client)
            .await?;

        tracing::info!("access token refreshed successfully via refresh token");
        Ok(result)
    }

    fn create_auth_context(&self) -> AuthContext {
        let (auth_url, csrf_token) = self.auth_code_url();

        AuthContext {
            auth_url,
            csrf: csrf_token,
            redirect_url: self.redirect_url.clone(),
        }
    }

    #[instrument(skip(self), fields(path = %path.display()))]
    pub(super) async fn save(&self, path: &Path) -> Result<Token, Error> {
        tracing::info!("starting full authorization and token save flow");

        // Propagate the original Error variant directly without flattening it into Error::Token.
        let token = self.authorize().await?;

        token.save(path)?;

        tracing::info!("token authorized and saved successfully");
        Ok(token)
    }
}

#[cfg(test)]
mod tests {
    use oauth2::basic::BasicErrorResponse;
    use pretty_assertions::assert_eq;
    use std::path::PathBuf;
    use std::{borrow::Cow, collections::HashMap};
    use test_log::test;

    use crate::token::channel_messenger::compound_messenger::CompoundMessenger;
    use crate::token::channel_messenger::local_server::LocalServerMessenger;
    use crate::token::channel_messenger::mock::MockMessenger;
    use crate::token::channel_messenger::stdio_messenger::StdioMessenger;

    use super::*;

    fn client_id_static() -> &'static str {
        #[allow(clippy::option_env_unwrap)]
        option_env!("SCHWAB_API_KEY")
            .expect("The environment variable SCHWAB_API_KEY should be set")
    }

    fn secret_static() -> &'static str {
        #[allow(clippy::option_env_unwrap)]
        option_env!("SCHWAB_SECRET").expect("The environment variable SCHWAB_SECRET should be set")
    }

    fn callback_url_static() -> &'static str {
        #[allow(clippy::option_env_unwrap)]
        option_env!("SCHWAB_CALLBACK_URL")
            .expect("The environment variable SCHWAB_CALLBACK_URL should be set")
    }

    #[test(tokio::test)]
    #[ignore = "Testing manually for compound verification. Should be --nocapture"]
    async fn test_auth_compound() {
        let certs_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/certs");
        let messenger = CompoundMessenger::new(
            LocalServerMessenger::new(&certs_dir).await.unwrap(),
            StdioMessenger::new(),
        );

        let auth = Authorizer::new(
            client_id_static().to_string(),
            secret_static().to_string(),
            callback_url_static().to_string(),
            Client::new(),
            messenger,
        )
        .await
        .unwrap();

        let token = auth.authorize().await.unwrap();
        tracing::debug!(?token);

        // test refresh access token
        let access_token = auth.access_token(&token.refresh).await.unwrap();
        tracing::debug!(?access_token);
    }

    #[test(tokio::test)]
    #[ignore = "Testing manually for browser verification. Should be --nocapture"]
    async fn test_auth_local_server() {
        let certs_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/certs");
        let messenger = LocalServerMessenger::new(&certs_dir).await.unwrap();

        let auth = Authorizer::new(
            client_id_static().to_string(),
            secret_static().to_string(),
            callback_url_static().to_string(),
            Client::new(),
            messenger,
        )
        .await
        .unwrap();

        let token = auth.authorize().await.unwrap();
        tracing::debug!(?token);

        // test refresh access token
        let access_token = auth.access_token(&token.refresh).await.unwrap();
        tracing::debug!(?access_token);
    }

    #[test(tokio::test)]
    #[ignore = "Testing manually for stdio verification. Should be --nocapture"]
    async fn test_auth_stdio() {
        let messenger = StdioMessenger::new();

        let auth = Authorizer::new(
            client_id_static().to_string(),
            secret_static().to_string(),
            callback_url_static().to_string(),
            Client::new(),
            messenger,
        )
        .await
        .unwrap();

        let token = auth.authorize().await.unwrap();
        tracing::debug!(?token);

        // test refresh access token
        let access_token = auth.access_token(&token.refresh).await.unwrap();
        tracing::debug!(?access_token);
    }

    const TOKEN_JSON: &str = r#"{"access_token":"ACCESS","token_type":"Bearer","expires_in":1800,"refresh_token":"REFRESH"}"#;

    /// An authorizer whose OAuth endpoints point at a mock server.
    async fn authorizer_for<CM: ChannelMessenger>(
        server_url: &str,
        messenger: CM,
    ) -> Authorizer<CM> {
        Authorizer::with_endpoints(
            "KEY".to_string(),
            "SECRET".to_string(),
            "https://127.0.0.1:8080".to_string(),
            Client::new(),
            messenger,
            AuthUrl::new(format!("{server_url}/authorize")).unwrap(),
            TokenUrl::new(format!("{server_url}/token")).unwrap(),
        )
        .await
        .unwrap()
    }

    /// A URL nothing is listening on.
    fn closed_port_url() -> String {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        format!("http://127.0.0.1:{port}")
    }

    /// Expects exactly one authorization-code exchange with `code`.
    async fn mock_exchange(
        server: &mut mockito::ServerGuard,
        code: &str,
        status: usize,
        body: &str,
    ) -> mockito::Mock {
        server
            .mock("POST", "/token")
            .match_body(mockito::Matcher::UrlEncoded("code".into(), code.into()))
            .with_status(status)
            .with_header("content-type", "application/json")
            .with_body(body)
            .expect(1)
            .create_async()
            .await
    }

    #[test(tokio::test)]
    async fn test_every_authorization_round_uses_a_new_csrf_state() {
        // Both rounds stop at the receive step, so nothing is exchanged. The reachability
        // check gets an HTTP answer (any status will do) from the mock server.
        let server = mockito::Server::new_async().await;
        let messenger = MockMessenger::default();
        messenger.push_receive(Err("stop 1"));
        messenger.push_receive(Err("stop 2"));
        let auth = authorizer_for(&server.url(), messenger).await;

        assert!(auth.authorize().await.is_err());
        assert!(auth.authorize().await.is_err());

        // [0] is the early validation in `new`, [1] and [2] are the two rounds.
        let csrfs = auth.messenger.lock().await.csrfs();
        assert_eq!(csrfs.len(), 3);
        assert!(csrfs.iter().all(|c| !c.is_empty()));
        assert_ne!(csrfs[0], csrfs[1]);
        assert_ne!(csrfs[1], csrfs[2]);
        assert_ne!(csrfs[0], csrfs[2]);
    }

    #[test(tokio::test)]
    async fn test_authorize_exchanges_the_code() {
        let mut server = mockito::Server::new_async().await;
        let exchange = mock_exchange(&mut server, "good", 200, TOKEN_JSON).await;

        let messenger = MockMessenger::default();
        messenger.push_receive(Ok("good"));
        let auth = authorizer_for(&server.url(), messenger).await;

        let token = auth.authorize().await.unwrap();

        assert_eq!(token.access, "ACCESS");
        assert_eq!(token.refresh, "REFRESH");
        exchange.assert_async().await;
    }

    #[test(tokio::test)]
    async fn test_authorize_falls_back_when_the_code_is_rejected() {
        let mut server = mockito::Server::new_async().await;
        let rejected = mock_exchange(&mut server, "bad", 400, r#"{"error":"invalid_grant"}"#).await;
        let accepted = mock_exchange(&mut server, "good", 200, TOKEN_JSON).await;

        let default = MockMessenger::default();
        default.push_receive(Ok("bad"));
        let other = MockMessenger::default();
        other.push_receive(Ok("good"));
        let auth = authorizer_for(&server.url(), CompoundMessenger::new(default, other)).await;

        let token = auth.authorize().await.unwrap();

        assert_eq!(token.access, "ACCESS");
        rejected.assert_async().await;
        accepted.assert_async().await;

        let guard = auth.messenger.lock().await;
        let (default, other) = guard.messengers();
        assert_eq!(default.sends(), 1);
        assert_eq!(
            other.sends(),
            1,
            "the user is shown the manual instructions"
        );
        let notices = other.notices();
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("rejected"), "{notices:?}");

        // The retry uses a new CSRF state as well: initial check, first attempt, retry.
        for csrfs in [default.csrfs(), other.csrfs()] {
            let mut unique = csrfs.clone();
            unique.sort();
            unique.dedup();
            assert_eq!(csrfs.len(), 3);
            assert_eq!(unique.len(), 3, "{csrfs:?}");
        }
    }

    #[test(tokio::test)]
    async fn test_authorize_does_not_fall_back_on_invalid_client() {
        let mut server = mockito::Server::new_async().await;
        let exchange =
            mock_exchange(&mut server, "code", 401, r#"{"error":"invalid_client"}"#).await;

        let default = MockMessenger::default();
        default.push_receive(Ok("code"));
        let auth = authorizer_for(
            &server.url(),
            CompoundMessenger::new(default, MockMessenger::default()),
        )
        .await;

        let err = auth.authorize().await.unwrap_err();

        // Wrong app key or secret: logging in again would not help.
        assert!(matches!(err, Error::Token(_)));
        exchange.assert_async().await;
        let guard = auth.messenger.lock().await;
        let (_, other) = guard.messengers();
        assert_eq!(other.sends(), 0);
        assert_eq!(other.receives(), 0);
    }

    #[test(tokio::test)]
    async fn test_authorize_does_not_start_a_login_when_the_server_is_unreachable() {
        let auth = authorizer_for(&closed_port_url(), MockMessenger::default()).await;

        let err = auth.authorize().await.unwrap_err();

        assert!(
            matches!(&err, Error::Token(m) if m.contains("cannot reach")),
            "{err}"
        );
        let messenger = auth.messenger.lock().await;
        assert_eq!(messenger.sends(), 0, "the user must not be sent to log in");
        assert_eq!(messenger.receives(), 0);
    }

    /// Runs an authorization in which the first code is answered with `status` / `body` and the
    /// second one is accepted. Returns what the user was told about the switch.
    async fn notices_after_rejected_code(status: usize, body: &str) -> Vec<String> {
        let mut server = mockito::Server::new_async().await;
        let rejected = mock_exchange(&mut server, "bad", status, body).await;
        let accepted = mock_exchange(&mut server, "good", 200, TOKEN_JSON).await;

        let default = MockMessenger::default();
        default.push_receive(Ok("bad"));
        let other = MockMessenger::default();
        other.push_receive(Ok("good"));
        let auth = authorizer_for(&server.url(), CompoundMessenger::new(default, other)).await;

        let token = auth.authorize().await.expect("must fall back and succeed");

        assert_eq!(token.access, "ACCESS");
        rejected.assert_async().await;
        accepted.assert_async().await;
        let guard = auth.messenger.lock().await;
        // Each messenger is told how the code it delivered turned out.
        assert_eq!(guard.messengers().0.results(), [false]);
        assert_eq!(guard.messengers().1.results(), [true]);
        guard.messengers().1.notices()
    }

    #[test(tokio::test)]
    async fn test_authorize_falls_back_when_the_error_response_is_not_standard_oauth() {
        // Schwab answers a bad code with something that is not an OAuth error response, which
        // the oauth2 crate reports as a parse error ("Failed to parse server response").
        let notices =
            notices_after_rejected_code(400, "<html>Bad Request from the gateway</html>").await;

        assert_eq!(notices.len(), 1);
        assert!(
            notices[0].contains("Bad Request from the gateway"),
            "the user should see what the server said: {notices:?}"
        );
    }

    #[test(tokio::test)]
    async fn test_authorize_falls_back_when_the_error_response_is_empty() {
        let notices = notices_after_rejected_code(400, "").await;

        assert_eq!(notices.len(), 1);
    }

    #[test(tokio::test)]
    async fn test_a_compressed_error_body_is_not_printed_as_garbage() {
        let gzip: [u8; 71] = [
            0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0xff, 0xab, 0x56, 0x4a, 0x2d,
            0x2a, 0xca, 0x2f, 0x52, 0xb2, 0x52, 0xca, 0xcc, 0x2b, 0x4b, 0xcc, 0xc9, 0x4c, 0x89,
            0x4f, 0x2f, 0x4a, 0xcc, 0x2b, 0x51, 0xd2, 0x81, 0x88, 0xc7, 0xa7, 0xa4, 0x16, 0x27,
            0x17, 0x65, 0x16, 0x94, 0x64, 0xe6, 0xe7, 0x01, 0xd5, 0x24, 0x25, 0xa6, 0x28, 0x24,
            0xe7, 0xa7, 0xa4, 0x2a, 0xd5, 0x02, 0x00, 0x32, 0xba, 0xa3, 0x17, 0x38, 0x00, 0x00,
            0x00,
        ];
        let mut server = mockito::Server::new_async().await;
        let _rejected = server
            .mock("POST", "/token")
            .match_body(mockito::Matcher::UrlEncoded("code".into(), "bad".into()))
            .with_status(400)
            .with_body(gzip)
            .expect(1)
            .create_async()
            .await;
        let _accepted = mock_exchange(&mut server, "good", 200, TOKEN_JSON).await;

        let default = MockMessenger::default();
        default.push_receive(Ok("bad"));
        let other = MockMessenger::default();
        other.push_receive(Ok("good"));
        let auth = authorizer_for(&server.url(), CompoundMessenger::new(default, other)).await;

        auth.authorize().await.expect("must fall back and succeed");

        let notices = auth.messenger.lock().await.messengers().1.notices();
        assert_eq!(notices.len(), 1);
        assert!(
            notices[0]
                .chars()
                .all(|c| !c.is_control() && c != '\u{fffd}'),
            "no garbage: {notices:?}"
        );
        assert!(notices[0].contains("71 bytes"), "{notices:?}");
        assert!(notices[0].contains("gzip"), "{notices:?}");
    }

    #[test(tokio::test)]
    async fn test_a_response_that_may_hold_tokens_is_never_shown() {
        let notices =
            notices_after_rejected_code(400, r#"{"access_token":"SECRET-VALUE","token_type":123}"#)
                .await;

        assert_eq!(notices.len(), 1);
        assert!(!notices[0].contains("SECRET-VALUE"), "{notices:?}");
    }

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
    fn test_is_code_rejected() {
        let server_error = |kind| -> RequestTokenError {
            RequestTokenError::ServerResponse(BasicErrorResponse::new(kind, None, None))
        };

        // The code itself is bad: logging in again can help.
        assert!(is_code_rejected(&server_error(
            BasicErrorResponseType::InvalidGrant
        )));
        assert!(is_code_rejected(&server_error(
            BasicErrorResponseType::UnsupportedGrantType
        )));

        // Wrong app key or secret: logging in again cannot help.
        assert!(!is_code_rejected(&server_error(
            BasicErrorResponseType::InvalidClient
        )));
        assert!(!is_code_rejected(&server_error(
            BasicErrorResponseType::UnauthorizedClient
        )));

        // The server answered with something unexpected (an empty or non-OAuth error body).
        assert!(is_code_rejected(&RequestTokenError::Other(
            "Server returned empty error response".to_string()
        )));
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
            assert!(matches!(bad.into_code(&csrf), Err(Error::Token(_))));
        }
    }

    #[test(tokio::test)]
    async fn test_get_auth_code_url() {
        let clientid: &str = "CLIENTID";
        let secret: &str = "SECRET";
        let redirect_url: &str = "https://127.0.0.1:8080";
        let messenger = StdioMessenger::new();

        let auth = Authorizer::new(
            clientid.to_string(),
            secret.to_string(),
            redirect_url.to_string(),
            Client::new(),
            messenger,
        )
        .await
        .unwrap();

        let (auth_url, csrf_token) = auth.auth_code_url();

        tracing::debug!(?auth_url);
        assert_eq!(auth_url.scheme(), "https");
        assert_eq!(auth_url.host_str().unwrap(), "api.schwabapi.com");
        assert_eq!(auth_url.path(), "/v1/oauth/authorize");
        let pairs: HashMap<_, _> = auth_url.query_pairs().into_iter().collect();
        assert_eq!(pairs.len(), 5);
        assert_eq!(
            pairs.get(&Cow::Borrowed("state")).unwrap(),
            &Cow::Borrowed(csrf_token.secret().as_str())
        );
        assert_eq!(
            pairs.get(&Cow::Borrowed("response_type")).unwrap(),
            &Cow::Borrowed("code")
        );
        assert_eq!(
            pairs.get(&Cow::Borrowed("client_id")).unwrap(),
            &Cow::Borrowed(clientid)
        );
        assert_eq!(
            pairs.get(&Cow::Borrowed("redirect_uri")).unwrap(),
            &Cow::Borrowed(redirect_url)
        );
        assert_eq!(
            pairs.get(&Cow::Borrowed("scope")).unwrap(),
            &Cow::Borrowed("readonly")
        );
        assert_ne!(csrf_token.secret(), "");
    }
}
