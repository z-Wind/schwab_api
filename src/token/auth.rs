use oauth2::{
    AuthUrl, AuthorizationCode, ClientId, ClientSecret, CsrfToken, EndpointNotSet, EndpointSet,
    HttpClientError, RedirectUrl, RefreshToken, Scope, TokenResponse, TokenUrl,
    basic::{BasicClient, BasicErrorResponseType, BasicRequestTokenError, BasicTokenResponse},
};
use oauth2_reqwest::ReqwestClient;
use reqwest::Client;
use serde::Deserialize;
use std::{path::Path, sync::LazyLock};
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

impl AuthRequest {
    /// Validates the callback and returns the authorization code.
    ///
    /// The code itself is never written to the error message or to the logs.
    pub(super) fn into_code(self, csrf: &CsrfToken) -> Result<String, Error> {
        if let Some(error) = self.error {
            let description = self.error_description.unwrap_or_default();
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

/// The authorization server refused the code itself (expired, already used, malformed),
/// so logging in again can help. Bad client credentials or network failures cannot be
/// fixed by logging in again and must not trigger a fallback.
fn is_code_rejected(err: &RequestTokenError) -> bool {
    match err {
        oauth2::RequestTokenError::ServerResponse(resp) => !matches!(
            resp.error(),
            BasicErrorResponseType::InvalidClient | BasicErrorResponseType::UnauthorizedClient
        ),
        _ => false,
    }
}

#[derive(Debug)]
pub(super) struct Authorizer<CM: ChannelMessenger> {
    oauth2_client:
        BasicClient<EndpointSet, EndpointNotSet, EndpointNotSet, EndpointNotSet, EndpointSet>,
    async_client: ReqwestClient,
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

        let redirect_url = RedirectUrl::new(redirect_url).map_err(|e| {
            tracing::error!(error = %e, "invalid redirect URL provided");
            Error::Config(format!("Invalid redirect URL: {e}"))
        })?;

        let redirect_url_raw = redirect_url.url().clone();

        let oauth2_client = BasicClient::new(ClientId::new(app_key))
            .set_client_secret(ClientSecret::new(secret))
            .set_auth_uri(AUTH_URL.clone())
            .set_token_uri(TOKEN_URL.clone())
            .set_redirect_uri(redirect_url);

        let async_client = ReqwestClient::from(async_client);
        let mut auth = Authorizer {
            oauth2_client,
            async_client,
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

    #[instrument(skip(self))]
    async fn authorize(&self) -> Result<Token, Error> {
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
                Ok(token_result) => break token_result,
                Err(e) if is_code_rejected(&e) => {
                    tracing::warn!(error = %e, "authorization code was rejected");
                    if messenger.fallback(self.create_auth_context()).await? {
                        messenger.notify_fallback(&format!(
                            "the authorization server rejected the authorization code ({e})"
                        ));
                        continue;
                    }
                    return Err(Error::Token(e.to_string()));
                }
                Err(e) => {
                    tracing::error!(error = %e, "token exchange failed");
                    return Err(Error::Token(e.to_string()));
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

    #[test(tokio::test)]
    async fn test_every_authorization_round_uses_a_new_csrf_state() {
        let messenger = MockMessenger::default();
        // Both rounds stop at the receive step, so no network access is needed.
        messenger.push_receive(Err("stop 1"));
        messenger.push_receive(Err("stop 2"));

        let auth = Authorizer::new(
            "CLIENTID".to_string(),
            "SECRET".to_string(),
            "https://127.0.0.1:8080".to_string(),
            Client::new(),
            messenger,
        )
        .await
        .unwrap();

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

        // Not a response from the server at all (network failures, ...).
        assert!(!is_code_rejected(&RequestTokenError::Other(
            "boom".to_string()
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
