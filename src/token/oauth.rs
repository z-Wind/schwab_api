//! Talking to the Schwab `OAuth2` server: starting a login, exchanging codes, refreshing tokens.

use oauth2::{
    AuthUrl, AuthorizationCode, ClientId, ClientSecret, CsrfToken, EndpointNotSet, EndpointSet,
    HttpClientError, RedirectUrl, RefreshToken, Scope, TokenUrl,
    basic::{BasicClient, BasicErrorResponseType, BasicRequestTokenError, BasicTokenResponse},
};
use oauth2_reqwest::ReqwestClient;
use reqwest::Client;
use std::time::Duration;
use tracing::instrument;
use url::Url;

use super::callback::sanitize;
use super::channel_messenger::{AuthContext, Authorization, Rejection};
use super::store::Token;
use crate::error::Error;

const SCHWAB_AUTH_URL: &str = "https://api.schwabapi.com/v1/oauth/authorize";
const SCHWAB_TOKEN_URL: &str = "https://api.schwabapi.com/v1/oauth/token";

/// How long to wait when checking that the authorization server can be reached.
const REACHABILITY_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) type RequestTokenError = BasicRequestTokenError<HttpClientError<reqwest::Error>>;

/// The authorization server answered, but refused the code (expired, already used,
/// malformed), so logging in again can help.
///
/// Every answer from the server counts, whatever its kind. Schwab does not keep to the OAuth
/// error codes: it also uses `invalid_client` for tokens that are merely invalid or expired
/// (see the schwab-py documentation), and a bad code can come back as a body that is not an
/// OAuth error at all (`Parse`) or as an empty one (`Other`). Telling a bad code from bad
/// credentials by the error kind would be a guess, and a wrong guess would leave the user
/// without the manual login. Only "no answer at all" (a network failure) is not a rejected
/// code, because logging in again cannot help there.
fn is_code_rejected(err: &RequestTokenError) -> bool {
    !matches!(err, oauth2::RequestTokenError::Request(_))
}

/// A readable description of a failed token request.
///
/// "Failed to parse server response" alone says nothing, so when the server answered with
/// something that is not a standard OAuth error, a short sanitized piece of its answer is
/// added. It is left out when it could hold credentials.
fn describe(err: &RequestTokenError) -> String {
    if let oauth2::RequestTokenError::ServerResponse(response) = err
        && *response.error() == BasicErrorResponseType::InvalidClient
    {
        // Schwab's `invalid_client` is ambiguous: a bad or expired code, or bad credentials.
        return format!(
            "{err}; if this keeps happening, check the app key, the secret and the callback URL"
        );
    }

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

#[derive(Debug)]
pub(super) struct OAuthClient {
    oauth2_client:
        BasicClient<EndpointSet, EndpointNotSet, EndpointNotSet, EndpointNotSet, EndpointSet>,
    async_client: ReqwestClient,
    /// Used for the reachability check before a login is started.
    http: Client,
    token_endpoint: Url,
    redirect_url: Url,
}

impl OAuthClient {
    /// A client for the Schwab `OAuth2` server.
    pub(super) fn new(
        app_key: String,
        secret: String,
        redirect_url: String,
        http: Client,
    ) -> Result<Self, Error> {
        let auth_url = AuthUrl::new(SCHWAB_AUTH_URL.to_string()).expect("Invalid SCHWAB_AUTH_URL");
        let token_url =
            TokenUrl::new(SCHWAB_TOKEN_URL.to_string()).expect("Invalid SCHWAB_TOKEN_URL");

        Self::with_endpoints(app_key, secret, redirect_url, http, auth_url, token_url)
    }

    /// Like [`new`](Self::new), with explicit OAuth endpoints (the tests point them at a mock
    /// server).
    pub(super) fn with_endpoints(
        app_key: String,
        secret: String,
        redirect_url: String,
        http: Client,
        auth_url: AuthUrl,
        token_url: TokenUrl,
    ) -> Result<Self, Error> {
        let redirect_url = RedirectUrl::new(redirect_url).map_err(|e| {
            tracing::error!(error = %e, "invalid redirect URL provided");
            Error::Config(format!("Invalid redirect URL: {e}"))
        })?;

        let token_endpoint = token_url.url().clone();
        let redirect = redirect_url.url().clone();
        let oauth2_client = BasicClient::new(ClientId::new(app_key))
            .set_client_secret(ClientSecret::new(secret))
            .set_auth_uri(auth_url)
            .set_token_uri(token_url)
            .set_redirect_uri(redirect_url);

        Ok(Self {
            oauth2_client,
            async_client: ReqwestClient::from(http.clone()),
            http,
            token_endpoint,
            redirect_url: redirect,
        })
    }

    /// Fails early, before the user is sent to a login page, when this machine cannot reach
    /// the authorization server: they could log in, but the code could never be exchanged.
    ///
    /// Any HTTP response proves the server is reachable, whatever its status.
    pub(super) async fn ensure_reachable(&self) -> Result<(), Error> {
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

    /// Exchanges a refresh token for a new access token.
    #[instrument(skip_all)]
    pub(super) async fn refresh(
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

    fn auth_code_url(&self) -> (Url, CsrfToken) {
        self.oauth2_client
            .authorize_url(CsrfToken::new_random)
            .add_scope(Scope::new("readonly".to_string()))
            .url()
    }
}

impl Authorization for OAuthClient {
    type Output = Token;

    fn new_context(&self) -> AuthContext {
        let (auth_url, csrf) = self.auth_code_url();

        AuthContext {
            auth_url,
            csrf,
            redirect_url: self.redirect_url.clone(),
            notice: None,
        }
    }

    #[instrument(skip_all)]
    async fn exchange(&self, code: String) -> Result<Token, Rejection> {
        tracing::info!("exchanging authorization code for tokens");

        let response = self
            .oauth2_client
            .exchange_code(AuthorizationCode::new(code))
            .request_async(&self.async_client)
            .await
            .map_err(|e| {
                let reason = describe(&e);
                if is_code_rejected(&e) {
                    tracing::warn!(error = %reason, "authorization code was rejected");
                    Rejection::Rejected(reason)
                } else {
                    tracing::error!(error = %reason, "token exchange failed");
                    Rejection::Failed(Error::Token(reason))
                }
            })?;

        let token = Token::from_login(&response).map_err(Rejection::Failed)?;
        tracing::info!(token_type = %token.type_, "token authorization completed successfully");
        Ok(token)
    }
}

#[cfg(test)]
mod tests {
    use oauth2::basic::BasicErrorResponse;
    use pretty_assertions::assert_eq;
    use std::{borrow::Cow, collections::HashMap};
    use test_log::test;

    use super::*;
    use crate::token::channel_messenger::{ChannelMessenger, StdioMessenger};

    const TOKEN_JSON: &str = r#"{"access_token":"ACCESS","token_type":"Bearer","expires_in":1800,"refresh_token":"REFRESH"}"#;

    fn client_for(server_url: &str) -> OAuthClient {
        OAuthClient::with_endpoints(
            "KEY".to_string(),
            "SECRET".to_string(),
            "https://127.0.0.1:8080".to_string(),
            Client::new(),
            AuthUrl::new(format!("{server_url}/authorize")).unwrap(),
            TokenUrl::new(format!("{server_url}/token")).unwrap(),
        )
        .unwrap()
    }

    /// What the server answers to the code exchange.
    async fn exchange_answered_with(
        status: usize,
        body: impl AsRef<[u8]>,
    ) -> Result<Token, Rejection> {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/token")
            .match_body(mockito::Matcher::UrlEncoded(
                "code".into(),
                "the-code".into(),
            ))
            .with_status(status)
            .with_header("content-type", "application/json")
            .with_body(body)
            .expect(1)
            .create_async()
            .await;

        let result = client_for(&server.url())
            .exchange("the-code".to_string())
            .await;

        mock.assert_async().await;
        result
    }

    fn rejection_reason(result: Result<Token, Rejection>) -> String {
        match result {
            Err(Rejection::Rejected(reason)) => reason,
            other => panic!("expected a rejected code, got {other:?}"),
        }
    }

    #[test(tokio::test)]
    async fn test_exchange_returns_the_token() {
        let token = exchange_answered_with(200, TOKEN_JSON).await.unwrap();

        assert_eq!(token.access, "ACCESS");
        assert_eq!(token.refresh, "REFRESH");
        assert_eq!(token.type_, "bearer");
        assert!(token.is_access_valid() && token.is_refresh_valid());
    }

    #[test(tokio::test)]
    async fn test_exchange_without_a_refresh_token_fails() {
        let result = exchange_answered_with(
            200,
            r#"{"access_token":"ACCESS","token_type":"Bearer","expires_in":1800}"#,
        )
        .await;

        assert!(matches!(result, Err(Rejection::Failed(Error::Token(m))) if m.contains("refresh")));
    }

    #[test(tokio::test)]
    async fn test_a_refused_code_is_rejected() {
        let reason =
            rejection_reason(exchange_answered_with(400, r#"{"error":"invalid_grant"}"#).await);
        assert!(reason.contains("invalid_grant"), "{reason}");
    }

    #[test(tokio::test)]
    async fn test_invalid_client_is_a_rejected_code_with_a_hint() {
        // Schwab uses `invalid_client` for a bad code as well as for bad credentials.
        let reason =
            rejection_reason(exchange_answered_with(401, r#"{"error":"invalid_client"}"#).await);

        assert!(reason.contains("invalid_client"), "{reason}");
        assert!(reason.contains("app key"), "{reason}");
    }

    #[test(tokio::test)]
    async fn test_a_server_that_cannot_be_reached_is_not_a_rejected_code() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();

        let result = client_for(&format!("http://127.0.0.1:{port}"))
            .exchange("code".to_string())
            .await;

        assert!(matches!(result, Err(Rejection::Failed(_))), "{result:?}");
    }

    #[test(tokio::test)]
    async fn test_a_non_standard_error_response_is_a_rejected_code() {
        // Schwab answers a bad code with something that is not an OAuth error response, which
        // the oauth2 crate reports as a parse error ("Failed to parse server response").
        let reason = rejection_reason(
            exchange_answered_with(400, "<html>Bad Request from the gateway</html>").await,
        );

        assert!(reason.contains("Bad Request from the gateway"), "{reason}");
    }

    #[test(tokio::test)]
    async fn test_an_empty_error_response_is_a_rejected_code() {
        rejection_reason(exchange_answered_with(400, "").await);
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

        let reason = rejection_reason(exchange_answered_with(400, gzip).await);

        assert!(
            reason.chars().all(|c| !c.is_control() && c != '\u{fffd}'),
            "no garbage: {reason:?}"
        );
        assert!(reason.contains("71 bytes"), "{reason}");
        assert!(reason.contains("gzip"), "{reason}");
    }

    #[test(tokio::test)]
    async fn test_a_gzip_compressed_error_response_is_decoded() {
        // Schwab compresses its error responses. With the header, the HTTP client decodes the
        // body, so it is an ordinary OAuth error again.
        let gzip: [u8; 71] = [
            0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0xff, 0xab, 0x56, 0x4a, 0x2d,
            0x2a, 0xca, 0x2f, 0x52, 0xb2, 0x52, 0xca, 0xcc, 0x2b, 0x4b, 0xcc, 0xc9, 0x4c, 0x89,
            0x4f, 0x2f, 0x4a, 0xcc, 0x2b, 0x51, 0xd2, 0x81, 0x88, 0xc7, 0xa7, 0xa4, 0x16, 0x27,
            0x17, 0x65, 0x16, 0x94, 0x64, 0xe6, 0xe7, 0x01, 0xd5, 0x24, 0x25, 0xa6, 0x28, 0x24,
            0xe7, 0xa7, 0xa4, 0x2a, 0xd5, 0x02, 0x00, 0x32, 0xba, 0xa3, 0x17, 0x38, 0x00, 0x00,
            0x00,
        ];
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/token")
            .with_status(400)
            .with_header("content-type", "application/json")
            .with_header("content-encoding", "gzip")
            .with_body(gzip)
            .expect(1)
            .create_async()
            .await;

        let result = client_for(&server.url()).exchange("code".to_string()).await;

        mock.assert_async().await;
        let reason = rejection_reason(result);
        assert!(
            reason.contains("invalid_grant") && reason.contains("bad code"),
            "{reason}"
        );
    }

    #[test(tokio::test)]
    async fn test_a_response_that_may_hold_tokens_is_never_shown() {
        let reason = rejection_reason(
            exchange_answered_with(400, r#"{"access_token":"SECRET-VALUE","token_type":123}"#)
                .await,
        );

        assert!(!reason.contains("SECRET-VALUE"), "{reason}");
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

        // Schwab answers `invalid_client` for invalid tokens too, so it cannot mean "bad
        // credentials" with any certainty.
        assert!(is_code_rejected(&server_error(
            BasicErrorResponseType::InvalidClient
        )));
        assert!(is_code_rejected(&server_error(
            BasicErrorResponseType::UnauthorizedClient
        )));

        // The server answered with something unexpected (an empty or non-OAuth error body).
        assert!(is_code_rejected(&RequestTokenError::Other(
            "Server returned empty error response".to_string()
        )));
    }

    #[test(tokio::test)]
    async fn test_an_unreachable_server_is_reported_before_a_login_is_started() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();

        let err = client_for(&format!("http://127.0.0.1:{port}"))
            .ensure_reachable()
            .await
            .unwrap_err();

        assert!(
            matches!(&err, Error::Token(m) if m.contains("cannot reach")),
            "{err}"
        );
    }

    #[test(tokio::test)]
    async fn test_any_http_answer_proves_the_server_is_reachable() {
        let server = mockito::Server::new_async().await;

        client_for(&server.url()).ensure_reachable().await.unwrap();
    }

    #[test]
    fn test_every_login_attempt_gets_a_new_csrf_state() {
        let client = client_for("http://127.0.0.1:1");

        let first = client.new_context();
        let second = client.new_context();

        assert!(!first.csrf.secret().is_empty());
        assert_ne!(first.csrf.secret(), second.csrf.secret());
        assert_ne!(first.auth_url, second.auth_url);
        assert_eq!(first.notice, None);
    }

    #[test]
    fn test_get_auth_code_url() {
        let clientid: &str = "CLIENTID";
        let secret: &str = "SECRET";
        let redirect_url: &str = "https://127.0.0.1:8080";

        let auth = OAuthClient::new(
            clientid.to_string(),
            secret.to_string(),
            redirect_url.to_string(),
            Client::new(),
        )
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

    #[test]
    fn test_an_invalid_redirect_url_is_a_config_error() {
        let err = OAuthClient::new("K".into(), "S".into(), "not a url".into(), Client::new())
            .unwrap_err();

        assert!(matches!(err, Error::Config(_)));
    }

    #[test(tokio::test)]
    #[ignore = "Testing manually against the real server. Should be --nocapture"]
    async fn test_login_with_the_real_server() {
        #[allow(clippy::option_env_unwrap)]
        let client = OAuthClient::new(
            option_env!("SCHWAB_API_KEY")
                .expect("SCHWAB_API_KEY should be set")
                .to_string(),
            option_env!("SCHWAB_SECRET")
                .expect("SCHWAB_SECRET should be set")
                .to_string(),
            option_env!("SCHWAB_CALLBACK_URL")
                .expect("SCHWAB_CALLBACK_URL should be set")
                .to_string(),
            Client::new(),
        )
        .unwrap();

        let token = StdioMessenger::new().login(&client).await.unwrap();
        tracing::debug!(?token);

        // test refresh access token
        let access_token = client.refresh(&token.refresh).await.unwrap();
        tracing::debug!(?access_token);
    }
}
