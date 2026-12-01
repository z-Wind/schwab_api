use async_channel::Receiver;
use axum::{
    Router,
    extract::{FromRef, Query, State},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use axum_server::{Handle, tls_rustls::RustlsConfig};
use http::StatusCode;
use oauth2::CsrfToken;
use std::{net::SocketAddr, path::Path, result::Result};
use tokio::time::{Duration, timeout};
use tracing::instrument;
use url::Url;

use super::{AuthContext, ChannelMessenger};
use crate::{error::Error, token::auth::AuthRequest};

/// Maximum duration to wait for the OAuth callback before timing out.
const AUTH_CALLBACK_TIMEOUT: Duration = Duration::from_secs(600);

/// Graceful shutdown period allowing in-flight HTTP responses to finish flushing.
const SERVER_SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_secs(10);

/// RAII guard that ensures the local HTTPS server gracefully shuts down
/// and releases its bound port when dropped (on success, error, or cancellation).
struct ServerShutdownGuard(Handle<SocketAddr>);

impl Drop for ServerShutdownGuard {
    fn drop(&mut self) {
        tracing::debug!("triggering graceful shutdown for local HTTPS server");
        self.0.graceful_shutdown(Some(SERVER_SHUTDOWN_GRACE_PERIOD));
    }
}

#[derive(Debug)]
pub struct LocalServerMessenger {
    config: RustlsConfig,

    addr: Option<SocketAddr>,
    rx: Option<Receiver<String>>,
    app_state: Option<AppState>,
    auth_url: Option<Url>,
}

impl LocalServerMessenger {
    /// # Errors
    ///
    /// Returns an error if:
    /// - `cert.pem` or `key.pem` files are missing
    /// - Certificate files are invalid or corrupted
    /// - Files cannot be read due to permissions
    #[instrument(fields(certs_dir = %certs_dir.display()))]
    pub async fn new(certs_dir: &Path) -> Result<Self, Error> {
        tracing::info!("initializing HTTPS server configuration");

        let cert_path = certs_dir.join("cert.pem");
        let key_path = certs_dir.join("key.pem");

        if !cert_path.exists() {
            tracing::error!(path = %cert_path.display(), "certificate file not found");
            return Err(Error::Config(format!(
                "Certificate file not found: {}",
                cert_path.display()
            )));
        }

        if !key_path.exists() {
            tracing::error!(path = %key_path.display(), "private key file not found");
            return Err(Error::Config(format!(
                "Private key file not found: {}",
                key_path.display()
            )));
        }

        tracing::debug!(
            cert_path = %cert_path.display(),
            key_path = %key_path.display(),
            "loading TLS certificates"
        );

        let config = RustlsConfig::from_pem_file(cert_path, key_path)
            .await
            .map_err(|e| {
                tracing::error!(
                    error = %e,
                    certs_dir = %certs_dir.display(),
                    "failed to load TLS certificates; ensure cert.pem and key.pem exist and are valid"
                );
                Error::Config(format!("Failed to load certificates: {e}"))
            })?;

        tracing::info!("HTTPS server configuration initialized successfully");

        Ok(Self {
            config,
            addr: None,
            rx: None,
            app_state: None,
            auth_url: None,
        })
    }
}

impl ChannelMessenger for LocalServerMessenger {
    #[instrument(skip(self, context), fields(redirect_url = %context.redirect_url))]
    async fn with_context(&mut self, context: AuthContext) -> Result<(), Error> {
        tracing::debug!("configuring local server messenger with auth context");

        // A bounded channel of capacity 1 is sufficient for a single OAuth callback.
        let (tx, rx) = async_channel::bounded(1);
        let csrf = context.csrf;
        let redirect_uri = context.redirect_url;

        self.addr = Some(parse_socket_addr(&redirect_uri).map_err(|e| {
            tracing::error!(error = %e, redirect_url = %redirect_uri, "failed to parse redirect URL as socket address");
            Error::ChannelMessenger(e)
        })?);

        tracing::debug!(addr = ?self.addr, "socket address configured");

        self.app_state = Some(AppState { csrf, tx });
        self.rx = Some(rx);
        self.auth_url = Some(context.auth_url);

        tracing::info!("local server messenger configured successfully");
        Ok(())
    }

    #[instrument(skip(self))]
    async fn send_auth_message(&self) -> Result<(), Error> {
        let auth_url = self
            .auth_url
            .as_ref()
            .ok_or_else(|| {
                tracing::error!("auth URL not configured; with_context must be called first");
                Error::ChannelMessenger("No auth_url configured".to_string())
            })?
            .clone();

        tracing::info!("opening browser for user authorization");

        // Offload blocking browser launch to Tokio's blocking thread pool.
        tokio::task::spawn_blocking(move || open::that(auth_url.as_ref()))
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "browser open task panicked or was cancelled");
                Error::ChannelMessenger(format!("Failed to join browser open task: {e}"))
            })?
            .inspect_err(|e| {
                tracing::error!(error = %e, "failed to open browser");
            })?;

        tracing::debug!("browser opened successfully");
        Ok(())
    }

    #[instrument(skip(self))]
    async fn receive_auth_message(&self) -> Result<String, Error> {
        tracing::info!("starting local HTTPS server to receive authorization callback");

        let app_state = self
            .app_state
            .as_ref()
            .ok_or_else(|| {
                tracing::error!("app state not configured; with_context must be called first");
                Error::ChannelMessenger("No app_state configured".to_string())
            })?
            .clone();

        let addr = *self.addr.as_ref().ok_or_else(|| {
            tracing::error!("socket address not configured; with_context must be called first");
            Error::ChannelMessenger("No SocketAddr configured".to_string())
        })?;

        let rx = self.rx.as_ref().ok_or_else(|| {
            tracing::error!("receiver channel not configured; with_context must be called first");
            Error::ChannelMessenger("No rx channel configured".to_string())
        })?;

        tracing::debug!(addr = %addr, "binding HTTPS server");

        let handle = Handle::new();
        let shutdown_guard = ServerShutdownGuard(handle.clone());

        let service = app(app_state).into_make_service();
        let config = self.config.clone();

        let server_task = tokio::spawn(async move {
            axum_server::bind_rustls(addr, config)
                .handle(handle)
                .serve(service)
                .await
        });
        tokio::pin!(server_task);

        tracing::info!(addr = %addr, "HTTPS server started, waiting for callback");

        // Race the callback receiver against server failures (e.g., port already in use)
        // and an overall timeout so bind/startup errors fail immediately.
        let result = tokio::select! {
            recv_res = timeout(AUTH_CALLBACK_TIMEOUT, rx.recv()) => {
                match recv_res {
                    Ok(Ok(code)) => {
                        tracing::info!("authorization code received from callback");
                        Ok(code)
                    }
                    Ok(Err(e)) => {
                        tracing::error!(error = ?e, "failed to receive authorization code from channel");
                        Err(Error::ChannelMessenger(format!(
                            "Channel receive error: {e:?}"
                        )))
                    }
                    Err(_) => {
                        tracing::error!("timed out waiting for OAuth callback");
                        Err(Error::ChannelMessenger(
                            "Timed out waiting for authorization callback".to_string(),
                        ))
                    }
                }
            }
            server_res = &mut server_task => {
                match server_res {
                    Ok(Ok(())) => {
                        tracing::error!("HTTPS server exited unexpectedly before receiving callback");
                        Err(Error::ChannelMessenger(
                            "Local HTTPS server stopped unexpectedly".to_string(),
                        ))
                    }
                    Ok(Err(io_err)) => {
                        tracing::error!(error = %io_err, addr = %addr, "local HTTPS server failed to bind or serve");
                        Err(Error::ChannelMessenger(format!(
                            "Local HTTPS server error on {addr}: {io_err}"
                        )))
                    }
                    Err(join_err) => {
                        tracing::error!(error = %join_err, "local HTTPS server task panicked");
                        Err(Error::ChannelMessenger(format!(
                            "Local HTTPS server task failed: {join_err}"
                        )))
                    }
                }
            }
        };

        // Explicitly drop the guard to trigger graceful shutdown if the server is still running,
        // and wait for the server task to finish flushing the HTTP response and release the port.
        drop(shutdown_guard);
        if !server_task.is_finished() {
            let _ = server_task.await;
        }

        result
    }
}

fn app(app_state: AppState) -> Router {
    Router::new()
        .route("/", get(get_code))
        .with_state(app_state)
}

#[derive(Debug, Clone, FromRef)]
struct AppState {
    csrf: CsrfToken,
    tx: async_channel::Sender<String>,
}

#[instrument(skip(csrf, tx), fields(csrf_valid = tracing::field::Empty))]
async fn get_code(
    Query(query): Query<AuthRequest>,
    State(csrf): State<CsrfToken>,
    State(tx): State<async_channel::Sender<String>>,
) -> Response {
    tracing::debug!("received OAuth callback request");

    if &query.state != csrf.secret() {
        tracing::warn!("CSRF token validation failed; potential security attack or stale request");
        tracing::Span::current().record("csrf_valid", false);
        return (
            StatusCode::FORBIDDEN,
            Html("<h1>Authentication Failed</h1><p>Security validation failed. Please restart the authentication process.</p>")
        ).into_response();
    }

    tracing::Span::current().record("csrf_valid", true);
    tracing::info!("CSRF token validated successfully");

    tracing::debug!(
        code_length = query.code.len(),
        "received authorization code"
    );

    match timeout(Duration::from_secs(5), tx.send(query.code.clone())).await {
        Ok(Ok(())) => {
            tracing::info!("authorization code sent successfully");
        }
        Ok(Err(e)) => {
            tracing::error!(
                error = %e,
                "failed to send authorization code through channel; receiver may have been dropped"
            );
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html("<h1>Error</h1><p>Failed to process authorization. Please try again.</p>"),
            )
                .into_response();
        }
        Err(_) => {
            tracing::error!("timeout sending authorization code to channel");
            return (
                StatusCode::GATEWAY_TIMEOUT,
                Html("<h1>Error</h1><p>Timeout processing authorization. Please try again.</p>"),
            )
                .into_response();
        }
    }

    Html(
        r"
        <html>
        <head><title>Authorization Successful</title></head>
        <body>
            <h1>✓ Authorization Successful</h1>
            <p>You can now safely close this window.</p>
        </body>
        </html>
        ",
    )
    .into_response()
}

fn parse_socket_addr(url: &Url) -> Result<SocketAddr, String> {
    let Some(hostname) = url.host_str() else {
        tracing::error!(url = %url, "URL does not contain a hostname");
        return Err("No hostname found in URL".to_string());
    };

    let port = url.port().unwrap_or(443); // default to HTTPS port if not specified

    let addr = format!("{hostname}:{port}");
    tracing::debug!(addr = %addr, "parsing socket address");

    match addr.parse::<SocketAddr>() {
        Ok(parsed_addr) => {
            tracing::debug!(socket_addr = ?parsed_addr, "socket address parsed successfully");
            Ok(parsed_addr)
        }
        Err(err) => {
            tracing::error!(addr = %addr, error = %err, "failed to parse socket address");
            Err(format!("Failed to parse socket address: {err}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::{
        body::Body,
        http::{Request, StatusCode, Uri},
    };
    use pretty_assertions::assert_eq;
    use std::path::PathBuf;
    use test_log::test;
    use tower::ServiceExt; // for `oneshot` and `ready`

    use super::*;

    fn config(csrf: CsrfToken, tx: async_channel::Sender<String>) -> AppState {
        AppState { csrf, tx }
    }

    #[test]
    fn test_parse_socket_addr() {
        // Valid URL with specified port
        let expected_addr = SocketAddr::from(([127, 0, 0, 1], 8080));
        let addr = parse_socket_addr(&"https://127.0.0.1:8080".parse().unwrap()).unwrap();
        assert_eq!(addr, expected_addr);

        // Valid URL with default HTTPS port
        let expected_addr = SocketAddr::from(([127, 0, 0, 1], 443));
        let addr = parse_socket_addr(&"https://127.0.0.1".parse().unwrap()).unwrap();
        assert_eq!(addr, expected_addr);

        // URL without hostname
        let err = parse_socket_addr(&"https:///path".parse().unwrap()).unwrap_err();
        assert_eq!(
            err,
            "Failed to parse socket address: invalid socket address syntax"
        );

        // URL with non-standard port
        let expected_addr = SocketAddr::from(([127, 0, 0, 1], 3000));
        let addr = parse_socket_addr(&"https://127.0.0.1:3000".parse().unwrap()).unwrap();
        assert_eq!(addr, expected_addr);

        // URL with IP address and port
        let expected_addr = SocketAddr::from(([192, 168, 1, 1], 8080));
        let addr = parse_socket_addr(&"https://192.168.1.1:8080".parse().unwrap()).unwrap();
        assert_eq!(addr, expected_addr);

        // URL with hostname and port; for now, this is not supported
        let addr = parse_socket_addr(&"http://example.com:80".parse().unwrap()).unwrap_err();
        assert_eq!(
            addr,
            "Failed to parse socket address: invalid socket address syntax"
        );
    }

    #[test(tokio::test)]
    async fn test_router() {
        let (tx, rx) = async_channel::unbounded();
        let csrf = CsrfToken::new_random();

        let uri = Uri::builder()
            .path_and_query(format!("/?code=code&state={}", csrf.secret()))
            .build()
            .unwrap();

        let response = app(config(csrf, tx))
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(bytes.to_vec()).unwrap(),
            r"
        <html>
        <head><title>Authorization Successful</title></head>
        <body>
            <h1>✓ Authorization Successful</h1>
            <p>You can now safely close this window.</p>
        </body>
        </html>
        "
        );
        assert_eq!(rx.recv().await.unwrap(), "code");
    }

    #[test(tokio::test)]
    #[ignore = "Testing manually for browser verification. Should be --nocapture"]
    async fn test_local_server_messenger() {
        let context = AuthContext {
            auth_url: "https://127.0.0.1:8081/?state=CSRF&code=code"
                .parse()
                .unwrap(),
            csrf: CsrfToken::new("CSRF".to_string()),
            redirect_url: "https://127.0.0.1:8081".parse().unwrap(),
        };

        let certs_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/certs");
        let mut messenger = LocalServerMessenger::new(&certs_dir).await.unwrap();

        messenger.with_context(context).await.unwrap();
        messenger.send_auth_message().await.unwrap();

        assert_eq!("code", messenger.receive_auth_message().await.unwrap());
    }
}
