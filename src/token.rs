//! Structs and utilities for Authorization.

pub(crate) mod auth;
pub mod channel_messenger;

use chrono::TimeDelta;
use oauth2::TokenResponse;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::Mutex;
use tracing::instrument;

use crate::error::Error;
use auth::Authorizer;
use channel_messenger::ChannelMessenger;
use channel_messenger::local_server::LocalServerMessenger;
use channel_messenger::stdio_messenger::StdioMessenger;

pub trait Tokener {
    fn get_access_token(&self) -> impl std::future::Future<Output = Result<String, Error>> + Send;

    fn redo_authorization(&self) -> impl std::future::Future<Output = Result<(), Error>> + Send;
}

const ACCESS_TOKEN_LIFETIME: TimeDelta = TimeDelta::minutes(25); // 25 Minutes instead of 30 min
const REFRESH_TOKEN_LIFETIME: TimeDelta = TimeDelta::days(6); // 6 days instead of 7 days

#[derive(Debug)]
pub struct TokenChecker<CM: ChannelMessenger> {
    path: PathBuf,
    authorizer: Authorizer<CM>,
    token: Mutex<Token>,
}

impl<CM: ChannelMessenger> TokenChecker<CM> {
    #[instrument(
        skip(client_id, secret, async_client, messenger),
        fields(path = %path.display(), redirect_url = %redirect_url)
    )]
    pub async fn new_with_custom_auth(
        path: PathBuf,
        client_id: String,
        secret: String,
        redirect_url: String,
        async_client: Client,
        messenger: CM,
    ) -> Result<Self, Error> {
        tracing::info!("initializing token checker with custom auth messenger");

        let authorizer =
            Authorizer::new(client_id, secret, redirect_url, async_client, messenger).await?;

        tracing::debug!("attempting to load existing token");
        let token = match Token::load(&path) {
            Ok(token) => {
                tracing::info!("existing token loaded successfully");
                token
            }
            Err(e) => {
                tracing::warn!(error = %e, "no existing token found; starting full authorization");
                authorizer.save(&path).await?
            }
        };

        let checker = Self {
            path,
            authorizer,
            token: Mutex::new(token),
        };

        tracing::debug!("performing initial token check/update");
        checker.check_or_update().await?;

        tracing::info!("token checker initialized successfully");
        Ok(checker)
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
            match self.authorizer.access_token(&token.refresh).await {
                Ok(rsp) => {
                    token.access.clone_from(rsp.access_token().secret());
                    token.access_expires_in = chrono::Utc::now()
                        .checked_add_signed(ACCESS_TOKEN_LIFETIME)
                        .ok_or_else(|| {
                            tracing::error!("failed to calculate access token expiration");
                            Error::Token("Expiration calculation overflow".into())
                        })?;

                    token.save(&self.path).inspect_err(|e| {
                        tracing::error!(error = %e, "failed to save updated token to disk");
                    })?;

                    tracing::info!("access token refreshed successfully via refresh_token");
                    return Ok(());
                }
                Err(e) if auth::is_network_error(&e) => {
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
        let new_token = self.authorizer.save(&self.path).await.inspect_err(|e| {
            tracing::error!(error = %e, "full authorization flow failed");
        })?;

        *token = new_token;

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

        let authorizer =
            Authorizer::new(client_id, secret, redirect_url, async_client, messenger).await?;

        tracing::debug!("attempting to load existing token");
        let token = match Token::load(&path) {
            Ok(token) => {
                tracing::info!("existing token loaded successfully");
                token
            }
            Err(e) => {
                tracing::warn!(error = %e, "no existing token found; starting full authorization");
                authorizer.save(&path).await?
            }
        };

        let checker = Self {
            path,
            authorizer,
            token: Mutex::new(token),
        };

        tracing::debug!("performing initial token check/update");
        checker.check_or_update().await?;

        tracing::info!("token checker with local server initialized successfully");
        Ok(checker)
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
        Self::new_with_custom_auth(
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
        *token = self.authorizer.save(&self.path).await?;
        tracing::info!("full re-authorization completed successfully");
        Ok(())
    }
}

// Define a struct to hold the OAuth2 token
#[derive(Serialize, Deserialize, Debug, Default)]
struct Token {
    refresh: String,
    refresh_expires_in: chrono::DateTime<chrono::Utc>,
    access: String,
    access_expires_in: chrono::DateTime<chrono::Utc>,
    #[serde(rename = "type")]
    type_: String,
}

impl Token {
    #[instrument(fields(path = %path.display()))]
    fn load(path: &Path) -> std::io::Result<Token> {
        tracing::debug!("loading token from file");

        let mut file = File::open(path).inspect_err(|e| {
            tracing::error!(error = %e, "failed to open token file");
        })?;

        let mut contents = String::new();
        file.read_to_string(&mut contents).inspect_err(|e| {
            tracing::error!(error = %e, "failed to read token file contents");
        })?;

        let token: Token = serde_json::from_str(&contents).inspect_err(|e| {
            tracing::error!(error = %e, "failed to deserialize token JSON");
        })?;

        tracing::info!("token loaded successfully from file");
        Ok(token)
    }

    /// Writes the token atomically and readable by the owner only.
    ///
    /// The token is written to a temporary file next to the target, which is then renamed over
    /// it, so a crash or a concurrent reader never sees a truncated file. The file holds a
    /// refresh token, so on Unix it is created with mode `0600`.
    #[instrument(skip(self), fields(path = %path.display()))]
    fn save(&self, path: &Path) -> std::io::Result<()> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);

        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).inspect_err(|e| {
                tracing::error!(directory = %dir.display(), error = %e, "Failed to create token directory");
            })?;
        }

        let json = serde_json::to_string_pretty(self).inspect_err(|e| {
            tracing::error!(error = %e, "Failed to serialize token to JSON");
        })?;

        // Keep a symlinked token file a symlink: write to what it points to.
        let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let mut tmp_name = target
            .file_name()
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "token path has no file name",
                )
            })?
            .to_os_string();
        tmp_name.push(format!(
            ".{}.{}.tmp",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let tmp_path = target.with_file_name(tmp_name);

        let write = || -> std::io::Result<()> {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }

            let mut file = options.open(&tmp_path)?;
            file.write_all(json.as_bytes())?;
            file.sync_all()?;
            drop(file);

            std::fs::rename(&tmp_path, &target)
        };

        write().inspect_err(|e| {
            tracing::error!(error = %e, "Failed to write token file");
            let _ = std::fs::remove_file(&tmp_path);
        })?;

        tracing::trace!("Token saved successfully");

        Ok(())
    }

    fn is_refresh_valid(&self) -> bool {
        chrono::Utc::now() < self.refresh_expires_in
    }

    fn is_access_valid(&self) -> bool {
        chrono::Utc::now() < self.access_expires_in
    }
}

#[cfg(test)]
mod tests {
    use oauth2::{AuthUrl, TokenUrl};
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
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
    async fn test_token_checker_new_with_custom_auth() {
        let path = dirs::home_dir()
            .expect("home dir")
            .join(".credentials")
            .join("Schwab-rust.json");

        let certs_dir = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/certs"));
        let messenger = CompoundMessenger::new(
            LocalServerMessenger::new(&certs_dir).await.unwrap(),
            StdioMessenger::new(),
        );

        TokenChecker::new_with_custom_auth(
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

    #[test]
    fn test_save_token() {
        // Never write to the tracked fixture: `save` truncates the file first, so a
        // concurrently running `test_load_token` could read it while it is empty.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("token.json");

        let token = Token::default();
        Token::save(&token, &path).unwrap();

        let loaded = Token::load(&path).unwrap();
        assert_eq!(
            serde_json::to_value(&loaded).unwrap(),
            serde_json::to_value(&token).unwrap()
        );
    }

    #[test]
    fn test_load_token() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("schwab")
            .join("token")
            .join("normal.json");

        let token = Token::load(&path).unwrap();

        tracing::debug!(?token, "Token loaded successfully");
    }

    #[test]
    fn test_token_expire_in() {
        let token = Token {
            refresh_expires_in: chrono::Utc::now()
                .checked_sub_days(chrono::Days::new(1))
                .unwrap(),
            access_expires_in: chrono::Utc::now()
                .checked_sub_days(chrono::Days::new(1))
                .unwrap(),
            ..Default::default()
        };

        assert!(!token.is_refresh_valid());
        assert!(!token.is_access_valid());

        let token = Token {
            refresh_expires_in: chrono::Utc::now()
                .checked_add_days(chrono::Days::new(1))
                .unwrap(),
            access_expires_in: chrono::Utc::now()
                .checked_add_days(chrono::Days::new(1))
                .unwrap(),
            ..Default::default()
        };

        assert!(token.is_refresh_valid());
        assert!(token.is_access_valid());
    }

    #[test]
    fn test_readers_never_see_a_partial_token_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token.json");
        Token::default().save(&path).unwrap();

        let writer_path = path.clone();
        let writer = std::thread::spawn(move || {
            for _ in 0..300 {
                Token::default().save(&writer_path).unwrap();
            }
        });

        for _ in 0..300 {
            Token::load(&path).expect("a reader must never see a truncated token file");
        }
        writer.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn test_saved_token_is_private_and_leaves_no_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token.json");

        // A pre-existing, too permissive file must not keep its permissions.
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        Token::default().save(&path).unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(Token::load(&path).is_ok());

        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("token.json")]);
    }

    #[cfg(unix)]
    #[test]
    fn test_save_writes_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.json");
        let link = dir.path().join("link.json");
        std::fs::write(&real, "old").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        Token::default().save(&link).unwrap();

        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the symlink must be kept"
        );
        assert!(Token::load(&real).is_ok(), "the target must be updated");
    }

    const TOKEN_JSON: &str = r#"{"access_token":"ACCESS","token_type":"Bearer","expires_in":1800,"refresh_token":"REFRESH"}"#;

    /// A token whose access token has expired but whose refresh token is still valid.
    fn expired_access_token() -> Token {
        Token {
            refresh: "OLD_REFRESH".to_string(),
            refresh_expires_in: chrono::Utc::now() + TimeDelta::days(1),
            access: "OLD_ACCESS".to_string(),
            access_expires_in: chrono::Utc::now() - TimeDelta::days(1),
            type_: "Bearer".to_string(),
        }
    }

    async fn checker_for(
        server_url: &str,
        path: PathBuf,
        messenger: MockMessenger,
    ) -> TokenChecker<MockMessenger> {
        let authorizer = Authorizer::with_endpoints(
            "KEY".to_string(),
            "SECRET".to_string(),
            "https://127.0.0.1:8080".to_string(),
            Client::new(),
            messenger,
            AuthUrl::new(format!("{server_url}/authorize")).unwrap(),
            TokenUrl::new(format!("{server_url}/token")).unwrap(),
        )
        .await
        .unwrap();

        TokenChecker {
            path,
            authorizer,
            token: Mutex::new(expired_access_token()),
        }
    }

    #[test(tokio::test)]
    async fn test_unreachable_server_does_not_start_a_new_login() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token.json");
        let checker = checker_for(
            &format!("http://127.0.0.1:{port}"),
            path.clone(),
            MockMessenger::default(),
        )
        .await;

        let err = checker.get_access_token().await.unwrap_err();

        assert!(
            matches!(&err, Error::Token(m) if m.contains("not starting a new login")),
            "{err}"
        );
        assert_eq!(
            checker.authorizer.messenger().await.sends(),
            0,
            "the user must not be sent to log in"
        );
        assert!(!path.exists(), "the stored token must not be touched");
        assert_eq!(checker.token.lock().await.refresh, "OLD_REFRESH");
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

        let messenger = MockMessenger::default();
        messenger.push_receive(Ok("good"));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token.json");
        let checker = checker_for(&server.url(), path.clone(), messenger).await;

        assert_eq!(checker.get_access_token().await.unwrap(), "ACCESS");

        refresh.assert_async().await;
        exchange.assert_async().await;
        let saved = Token::load(&path).unwrap();
        assert_eq!(saved.access, "ACCESS");
        assert_eq!(saved.refresh, "REFRESH");
        assert_eq!(checker.authorizer.messenger().await.sends(), 1);
    }
}
