//! Structs and utilities for Authorization.

pub(crate) mod callback;
pub mod channel_messenger;
mod oauth;
mod store;

use reqwest::Client;
use std::fs;
use std::future::Future;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use tokio::sync::Mutex;
use tracing::instrument;

use crate::error::Error;
use channel_messenger::ChannelMessenger;
use channel_messenger::local_server::LocalServerMessenger;
use channel_messenger::stdio_messenger::StdioMessenger;
use oauth::OAuthClient;
use store::Token;

pub trait Tokener {
    fn get_access_token(&self) -> impl Future<Output = Result<String, Error>> + Send;

    fn redo_authorization(&self) -> impl Future<Output = Result<(), Error>> + Send;

    /// Makes Schwab invalidate the refresh token, then forgets the token: the stored file is
    /// deleted and the next use logs in again.
    ///
    /// The access token already handed out stays valid until it expires on its own (about
    /// 25 minutes). If Schwab cannot be reached or does not accept the request, nothing is
    /// changed locally and the error is returned, so it can be tried again.
    fn revoke(&self) -> impl Future<Output = Result<(), Error>> + Send;
}

#[derive(Debug)]
pub struct TokenChecker<CM: ChannelMessenger> {
    path: PathBuf,
    client: OAuthClient,
    channel: CM,
    token: Mutex<Token>,
}

impl<CM: ChannelMessenger> TokenChecker<CM> {
    #[instrument(
        skip(client_id, secret, async_client, messenger),
        fields(path = %path.display(), redirect_url = %redirect_url)
    )]
    pub async fn new_with_messenger(
        path: PathBuf,
        client_id: String,
        secret: String,
        redirect_url: String,
        async_client: Client,
        messenger: CM,
    ) -> Result<Self, Error> {
        tracing::info!("initializing token checker with custom auth messenger");

        let client = OAuthClient::new(client_id, secret, redirect_url, async_client)?;

        tracing::debug!("attempting to load existing token");
        let token = match Token::load(&path) {
            Ok(token) => {
                tracing::info!("existing token loaded successfully");
                token
            }
            Err(e) => {
                tracing::warn!(error = %e, "no existing token found; starting full authorization");
                Self::log_in(&client, &messenger, &path).await?
            }
        };

        let checker = Self {
            path,
            client,
            channel: messenger,
            token: Mutex::new(token),
        };

        tracing::debug!("performing initial token check/update");
        checker.check_or_update().await?;

        tracing::info!("token checker initialized successfully");
        Ok(checker)
    }

    /// Takes the user through a login and stores the token it produced.
    async fn log_in(client: &OAuthClient, channel: &CM, path: &Path) -> Result<Token, Error> {
        // Checked first so that the user is not sent to a login page for nothing.
        client.ensure_reachable().await?;

        let token = channel.login(client).await?;
        token.save(path)?;

        tracing::info!("token authorized and saved successfully");
        Ok(token)
    }

    #[instrument(skip(self))]
    async fn check_or_update(&self) -> Result<(), Error> {
        let mut token = self.token.lock().await;

        if token.is_access_valid() {
            tracing::trace!("access token is still valid; skipping update");
            return Ok(());
        }

        tracing::info!("access token expired; attempting to refresh");

        if token.is_refresh_valid() {
            match self.client.refresh(&token.refresh).await {
                Ok(response) => {
                    token.update_access(&response)?;
                    token.save(&self.path).inspect_err(|e| {
                        tracing::error!(error = %e, "failed to save updated token to disk");
                    })?;

                    tracing::info!("access token refreshed successfully via refresh_token");
                    return Ok(());
                }
                Err(e) if oauth::is_network_error(&e) => {
                    // Logging in again cannot help when the server cannot be reached: the
                    // user would be sent to a login page for nothing. Keep the stored token
                    // and let the caller retry later.
                    tracing::error!(error = %e, "authorization server not reachable");
                    return Err(Error::Token(format!(
                        "cannot reach the authorization server to refresh the access token ({e}); \
                         not starting a new login"
                    )));
                }
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "failed to refresh access token; falling back to full re-authorization"
                    );
                }
            }
        } else {
            tracing::warn!("refresh token is expired or missing; full re-authorization required");
        }

        tracing::info!("starting full authorization flow");
        *token = Self::log_in(&self.client, &self.channel, &self.path)
            .await
            .inspect_err(|e| {
                tracing::error!(error = %e, "full authorization flow failed");
            })?;

        tracing::info!("token updated and saved via full re-authorization");
        Ok(())
    }
}

impl TokenChecker<LocalServerMessenger> {
    #[instrument(
        skip(client_id, secret, async_client),
        fields(
            path = %path.display(),
            redirect_url = %redirect_url,
            certs_dir = %certs_dir.display()
        ),
    )]
    pub async fn new_with_local_server(
        path: PathBuf,
        client_id: String,
        secret: String,
        redirect_url: String,
        certs_dir: PathBuf,
        async_client: Client,
    ) -> Result<Self, Error> {
        tracing::info!("initializing token checker with local server messenger");

        let messenger = LocalServerMessenger::new(&certs_dir).await?;
        Self::new_with_messenger(
            path,
            client_id,
            secret,
            redirect_url,
            async_client,
            messenger,
        )
        .await
    }
}

impl TokenChecker<StdioMessenger> {
    #[instrument(
        skip(client_id, secret, async_client),
        fields(path = %path.display(), redirect_url = %redirect_url)
    )]
    pub async fn new_with_stdio(
        path: PathBuf,
        client_id: String,
        secret: String,
        redirect_url: String,
        async_client: Client,
    ) -> Result<Self, Error> {
        tracing::info!("initializing token checker with stdio messenger");

        let messenger = StdioMessenger::new();
        Self::new_with_messenger(
            path,
            client_id,
            secret,
            redirect_url,
            async_client,
            messenger,
        )
        .await
    }
}

impl<CM: ChannelMessenger> Tokener for TokenChecker<CM> {
    #[instrument(skip(self))]
    async fn get_access_token(&self) -> Result<String, Error> {
        tracing::trace!("retrieving access token");
        self.check_or_update().await?;
        let access_token = self.token.lock().await.access.clone();
        tracing::trace!(token_length = access_token.len(), "access token retrieved");
        Ok(access_token)
    }

    /// must update token in Tokener
    #[instrument(skip(self))]
    async fn redo_authorization(&self) -> Result<(), Error> {
        tracing::warn!("forcing full re-authorization (manual override)");
        let mut token = self.token.lock().await;
        *token = Self::log_in(&self.client, &self.channel, &self.path).await?;
        tracing::info!("full re-authorization completed successfully");
        Ok(())
    }

    #[instrument(skip(self))]
    async fn revoke(&self) -> Result<(), Error> {
        let mut token = self.token.lock().await;

        if token.refresh.is_empty() {
            tracing::info!("no refresh token; nothing to revoke");
            return Ok(());
        }

        // Revoke before forgetting: if this fails the token is still the only way in.
        self.client.revoke(&token.refresh).await?;

        // An empty token is neither valid nor refreshable, so the next use logs in again.
        *token = Token::default();
        match fs::remove_file(&self.path) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                tracing::error!(error = %e, "failed to delete the token file after revoking");
                return Err(Error::Token(format!(
                    "the refresh token was revoked, but the token file {} could not be deleted \
                     ({e}); delete it by hand",
                    self.path.display()
                )));
            }
        }

        tracing::info!("refresh token revoked and the stored token removed");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use chrono::{TimeDelta, Utc};
    use oauth2::{AuthUrl, RevocationUrl, TokenUrl};
    use std::net::TcpListener;
    use std::sync::Arc;
    use test_log::test;

    use channel_messenger::compound_messenger::CompoundMessenger;
    use channel_messenger::mock::MockMessenger;

    use super::*;

    fn client_id_static() -> &'static str {
        #[allow(clippy::option_env_unwrap)]
        option_env!("SCHWAB_API_KEY")
            .expect("The environment variable SCHWAB_API_KEY sholud be set")
    }

    fn secret_static() -> &'static str {
        #[allow(clippy::option_env_unwrap)]
        option_env!("SCHWAB_SECRET").expect("The environment variable SCHWAB_SECRET sholud be set")
    }

    fn callback_url_static() -> &'static str {
        #[allow(clippy::option_env_unwrap)]
        option_env!("SCHWAB_CALLBACK_URL")
            .expect("The environment variable SCHWAB_CALLBACK_URL sholud be set")
    }

    #[test(tokio::test)]
    #[ignore = "Testing manually for verification. Should be --nocapture"]
    async fn test_token_checker_new_with_messenger() {
        let path = dirs::home_dir()
            .expect("home dir")
            .join(".credentials")
            .join("Schwab-rust.json");

        let certs_dir = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/certs"));
        let messenger = CompoundMessenger::new(
            LocalServerMessenger::new(&certs_dir).await.unwrap(),
            StdioMessenger::new(),
        );

        TokenChecker::new_with_messenger(
            path,
            client_id_static().to_string(),
            secret_static().to_string(),
            callback_url_static().to_string(),
            Client::new(),
            messenger,
        )
        .await
        .unwrap();
    }

    #[test(tokio::test)]
    #[ignore = "Testing manually for browser verification. Should be --nocapture"]
    async fn test_token_checker_new_with_local_server() {
        let path = dirs::home_dir()
            .expect("home dir")
            .join(".credentials")
            .join("Schwab-rust.json");

        TokenChecker::new_with_local_server(
            path,
            client_id_static().to_string(),
            secret_static().to_string(),
            callback_url_static().to_string(),
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/certs"),
            Client::new(),
        )
        .await
        .unwrap();
    }

    #[test(tokio::test)]
    #[ignore = "Testing manually for stdio verification. Should be --nocapture"]
    async fn test_token_checker_new_with_stdio() {
        let path = dirs::home_dir()
            .expect("home dir")
            .join(".credentials")
            .join("Schwab-rust.json");

        TokenChecker::new_with_stdio(
            path,
            client_id_static().to_string(),
            secret_static().to_string(),
            callback_url_static().to_string(),
            Client::new(),
        )
        .await
        .unwrap();
    }

    const TOKEN_JSON: &str = r#"{"access_token":"ACCESS","token_type":"Bearer","expires_in":1800,"refresh_token":"REFRESH"}"#;

    /// A token whose access token has expired but whose refresh token is still valid.
    fn expired_access_token() -> Token {
        Token {
            refresh: "OLD_REFRESH".to_string(),
            refresh_expires_in: Utc::now() + TimeDelta::days(1),
            access: "OLD_ACCESS".to_string(),
            access_expires_in: Utc::now() - TimeDelta::days(1),
            type_: "Bearer".to_string(),
        }
    }

    fn checker_for(
        server_url: &str,
        path: PathBuf,
        messenger: MockMessenger,
    ) -> TokenChecker<MockMessenger> {
        checker_revoking_at(server_url, "https://127.0.0.1:1/revoke", path, messenger)
    }

    fn checker_revoking_at(
        server_url: &str,
        revocation_url: &str,
        path: PathBuf,
        messenger: MockMessenger,
    ) -> TokenChecker<MockMessenger> {
        let client = OAuthClient::with_endpoints(
            "KEY".to_string(),
            "SECRET".to_string(),
            "https://127.0.0.1:8080".to_string(),
            // The revocation endpoint is served over TLS with the self-signed test certificate.
            Client::builder()
                .danger_accept_invalid_certs(true)
                .build()
                .unwrap(),
            AuthUrl::new(format!("{server_url}/authorize")).unwrap(),
            TokenUrl::new(format!("{server_url}/token")).unwrap(),
            RevocationUrl::new(revocation_url.to_string()).unwrap(),
        )
        .unwrap();

        TokenChecker {
            path,
            client,
            channel: messenger,
            token: Mutex::new(expired_access_token()),
        }
    }

    #[test(tokio::test)]
    async fn test_unreachable_server_does_not_start_a_new_login() {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token.json");
        let checker = checker_for(
            &format!("http://127.0.0.1:{port}"),
            path.clone(),
            MockMessenger::delivering("unused"),
        );

        let err = checker.get_access_token().await.unwrap_err();

        assert!(
            matches!(&err, Error::Token(m) if m.contains("not starting a new login")),
            "{err}"
        );
        assert_eq!(
            checker.channel.logins(),
            0,
            "the user must not be sent to log in"
        );
        assert!(!path.exists(), "the stored token must not be touched");
        assert_eq!(checker.token.lock().await.refresh, "OLD_REFRESH");
    }

    #[test(tokio::test)]
    async fn test_a_login_is_not_started_when_the_server_cannot_be_reached() {
        // The refresh token is gone, so a login is needed, but nothing can answer.
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let dir = tempfile::tempdir().unwrap();
        let checker = checker_for(
            &format!("http://127.0.0.1:{port}"),
            dir.path().join("token.json"),
            MockMessenger::delivering("unused"),
        );

        let err = TokenChecker::log_in(&checker.client, &checker.channel, &checker.path)
            .await
            .unwrap_err();

        assert!(
            matches!(&err, Error::Token(m) if m.contains("cannot reach")),
            "{err}"
        );
        assert_eq!(checker.channel.logins(), 0);
    }

    #[test(tokio::test)]
    async fn test_rejected_refresh_token_starts_a_new_login() {
        let mut server = mockito::Server::new_async().await;
        let refresh = server
            .mock("POST", "/token")
            .match_body(mockito::Matcher::UrlEncoded(
                "grant_type".into(),
                "refresh_token".into(),
            ))
            .with_status(400)
            .with_header("content-type", "application/json")
            .with_body(r#"{"error":"invalid_grant"}"#)
            .expect(1)
            .create_async()
            .await;
        let exchange = server
            .mock("POST", "/token")
            .match_body(mockito::Matcher::UrlEncoded("code".into(), "good".into()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(TOKEN_JSON)
            .expect(1)
            .create_async()
            .await;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token.json");
        let checker = checker_for(
            &server.url(),
            path.clone(),
            MockMessenger::delivering("good"),
        );

        assert_eq!(checker.get_access_token().await.unwrap(), "ACCESS");

        refresh.assert_async().await;
        exchange.assert_async().await;
        let saved = Token::load(&path).unwrap();
        assert_eq!(saved.access, "ACCESS");
        assert_eq!(saved.refresh, "REFRESH");
        assert_eq!(checker.channel.logins(), 1);
    }

    /// A revocation endpoint served over TLS (`oauth2` refuses to revoke over plain HTTP),
    /// which records the requests it gets.
    struct RevocationServer {
        url: String,
        requests: Arc<std::sync::Mutex<Vec<(http::HeaderMap, String)>>>,
    }

    impl RevocationServer {
        async fn answering(status: u16, body: &'static str) -> Self {
            let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen = requests.clone();
            let app = axum::Router::new().fallback(
                move |headers: http::HeaderMap, request_body: String| {
                    let seen = seen.clone();
                    async move {
                        seen.lock().unwrap().push((headers, request_body));
                        (http::StatusCode::from_u16(status).unwrap(), body)
                    }
                },
            );
            let certs = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/certs");
            let config = axum_server::tls_rustls::RustlsConfig::from_pem_file(
                certs.join("cert.pem"),
                certs.join("key.pem"),
            )
            .await
            .unwrap();
            let handle = axum_server::Handle::<std::net::SocketAddr>::new();
            let server = axum_server::bind_rustls("127.0.0.1:0".parse().unwrap(), config)
                .handle(handle.clone())
                .serve(app.into_make_service());
            tokio::spawn(server);
            let address = handle.listening().await.expect("the server must start");

            Self {
                url: format!("https://{address}/revoke"),
                requests,
            }
        }

        fn requests(&self) -> Vec<(http::HeaderMap, String)> {
            self.requests.lock().unwrap().clone()
        }
    }

    /// A checker holding an expired access token and a still valid refresh token,
    /// stored in `dir`.
    fn stored_checker(
        server_url: &str,
        revocation_url: &str,
        dir: &tempfile::TempDir,
    ) -> (TokenChecker<MockMessenger>, PathBuf) {
        let path = dir.path().join("token.json");
        let checker = checker_revoking_at(
            server_url,
            revocation_url,
            path.clone(),
            MockMessenger::delivering("unused"),
        );
        expired_access_token().save(&path).unwrap();
        (checker, path)
    }

    #[test(tokio::test)]
    async fn test_revoking_forgets_the_token_and_deletes_its_file() {
        let revocation = RevocationServer::answering(200, "").await;
        let dir = tempfile::tempdir().unwrap();
        let (checker, path) = stored_checker("http://unused.invalid", &revocation.url, &dir);

        checker.revoke().await.unwrap();

        let requests = revocation.requests();
        assert_eq!(requests.len(), 1);
        let (headers, body) = &requests[0];
        assert!(
            headers["authorization"]
                .to_str()
                .unwrap()
                .starts_with("Basic "),
            "the client authenticates with Basic auth"
        );
        assert!(body.contains("token=OLD_REFRESH"), "{body}");
        assert!(body.contains("token_type_hint=refresh_token"), "{body}");
        assert!(!path.exists(), "the token file must be deleted");
        let token = checker.token.lock().await;
        assert!(token.refresh.is_empty() && token.access.is_empty());
        assert!(!token.is_refresh_valid() && !token.is_access_valid());
    }

    #[test(tokio::test)]
    async fn test_after_revoking_the_next_use_logs_in_again() {
        let mut server = mockito::Server::new_async().await;
        let exchange = server
            .mock("POST", "/token")
            .match_body(mockito::Matcher::UrlEncoded(
                "grant_type".into(),
                "authorization_code".into(),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(TOKEN_JSON)
            .expect(1)
            .create_async()
            .await;
        let revocation = RevocationServer::answering(200, "").await;
        let dir = tempfile::tempdir().unwrap();
        let (checker, path) = stored_checker(&server.url(), &revocation.url, &dir);

        checker.revoke().await.unwrap();
        let access = checker.get_access_token().await.unwrap();

        exchange.assert_async().await;
        assert_eq!(access, "ACCESS");
        assert_eq!(checker.channel.logins(), 1);
        assert!(path.exists(), "the new login is stored again");
    }

    #[test(tokio::test)]
    async fn test_a_refused_revocation_changes_nothing() {
        let revocation = RevocationServer::answering(400, r#"{"error":"invalid_client"}"#).await;
        let dir = tempfile::tempdir().unwrap();
        let (checker, path) = stored_checker("http://unused.invalid", &revocation.url, &dir);

        let err = checker.revoke().await.unwrap_err();

        assert!(
            matches!(&err, Error::Token(m) if m.contains("invalid_client") && m.contains("may still be valid")),
            "{err}"
        );
        assert!(path.exists(), "the token file must stay");
        assert_eq!(checker.token.lock().await.refresh, "OLD_REFRESH");
    }

    #[test(tokio::test)]
    async fn test_an_unreachable_server_changes_nothing_when_revoking() {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let dir = tempfile::tempdir().unwrap();
        let (checker, path) = stored_checker(
            "http://unused.invalid",
            &format!("https://127.0.0.1:{port}/revoke"),
            &dir,
        );

        let err = checker.revoke().await.unwrap_err();

        assert!(
            matches!(&err, Error::Token(m) if m.contains("was not revoked")),
            "{err}"
        );
        assert!(path.exists());
        assert_eq!(checker.token.lock().await.refresh, "OLD_REFRESH");
    }

    #[test(tokio::test)]
    async fn test_revoking_twice_asks_the_server_once() {
        let revocation = RevocationServer::answering(200, "").await;
        let dir = tempfile::tempdir().unwrap();
        let (checker, _path) = stored_checker("http://unused.invalid", &revocation.url, &dir);

        checker.revoke().await.unwrap();
        checker.revoke().await.unwrap();

        assert_eq!(revocation.requests().len(), 1);
    }

    #[test(tokio::test)]
    async fn test_a_revocation_error_never_shows_a_body_with_tokens() {
        let revocation =
            RevocationServer::answering(500, r#"{"refresh_token":"SECRET_VALUE"}"#).await;
        let dir = tempfile::tempdir().unwrap();
        let (checker, _path) = stored_checker("http://unused.invalid", &revocation.url, &dir);

        let err = checker.revoke().await.unwrap_err().to_string();

        assert!(!err.contains("SECRET_VALUE"), "{err}");
    }
}
