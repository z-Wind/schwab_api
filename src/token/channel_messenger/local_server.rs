use async_channel::{Receiver, Sender};
use axum::{
    Router,
    extract::{FromRef, Query, State},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use axum_server::{Handle, tls_rustls::RustlsConfig};
use http::StatusCode;
use oauth2::CsrfToken;
use std::{
    net::{SocketAddr, TcpListener},
    path::Path,
    result::Result,
    sync::{Mutex, PoisonError},
};
use tokio::time::{Duration, timeout};
use tracing::instrument;
use url::Url;

use super::{AuthContext, ChannelMessenger};
use crate::{error::Error, token::auth::AuthRequest};

/// Default duration to wait for the OAuth callback before timing out.
///
/// Logging in may involve two-factor authentication, so this is deliberately generous,
/// but short enough that a fallback does not leave the user waiting for ages.
/// Use [`LocalServerMessenger::with_callback_timeout`] to change it.
const DEFAULT_CALLBACK_TIMEOUT: Duration = Duration::from_mins(5);

/// Graceful shutdown period allowing in-flight HTTP responses to finish flushing.
const SERVER_SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_secs(10);

/// What the callback handler reports to the waiting messenger.
type CallbackResult = Result<String, Error>;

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
    callback_timeout: Duration,

    addr: Option<SocketAddr>,
    rx: Option<Receiver<CallbackResult>>,
    app_state: Option<AppState>,
    auth_url: Option<Url>,

    /// Bound by `send_auth_message` *before* the browser is opened, so that a port that
    /// cannot be bound is reported before the user is sent to a login page.
    listener: Mutex<Option<TcpListener>>,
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
            callback_timeout: DEFAULT_CALLBACK_TIMEOUT,
            addr: None,
            rx: None,
            app_state: None,
            auth_url: None,
            listener: Mutex::new(None),
        })
    }

    /// Sets how long [`receive_auth_message`](ChannelMessenger::receive_auth_message)
    /// waits for the browser to be redirected to the local server.
    #[must_use]
    pub fn with_callback_timeout(mut self, callback_timeout: Duration) -> Self {
        self.callback_timeout = callback_timeout;
        self
    }

    fn release_listener(&self) {
        self.listener
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }
}

impl ChannelMessenger for LocalServerMessenger {
    #[instrument(skip(self, context), fields(redirect_url = %context.redirect_url))]
    async fn with_context(&mut self, context: AuthContext) -> Result<(), Error> {
        tracing::debug!("configuring local server messenger with auth context");

        // A port left bound by an aborted round must not outlive it.
        self.release_listener();

        // A bounded channel of capacity 1 is sufficient for a single OAuth callback.
        // A fresh channel per attempt also drops anything left over from an earlier one.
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

        let addr = self.addr.ok_or_else(|| {
            tracing::error!("socket address not configured; with_context must be called first");
            Error::ChannelMessenger("No SocketAddr configured".to_string())
        })?;

        // Headless machines often "open" a browser successfully without anything appearing.
        if let Some(reason) =
            unavailable_browser_reason(cfg!(all(unix, not(target_os = "macos"))), |name| {
                std::env::var_os(name).is_some_and(|v| !v.is_empty())
            })
        {
            tracing::warn!(reason, "browser is not available");
            return Err(Error::ChannelMessenger(format!(
                "Cannot open a browser: {reason}"
            )));
        }

        // Bind first: if the callback port is unusable there is no point in opening a browser.
        let listener = bind_listener(addr)?;
        *self.listener.lock().unwrap_or_else(PoisonError::into_inner) = Some(listener);

        tracing::info!("opening browser for user authorization");

        // Offload blocking browser launch to Tokio's blocking thread pool.
        let opened = tokio::task::spawn_blocking(move || open::that(auth_url.as_ref()))
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "browser open task panicked or was cancelled");
                Error::ChannelMessenger(format!("Failed to join browser open task: {e}"))
            })?;

        if let Err(e) = opened {
            tracing::error!(error = %e, "failed to open browser");
            self.release_listener();
            return Err(Error::ChannelMessenger(format!(
                "Failed to open browser: {e}"
            )));
        }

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

        // Use the listener bound by `send_auth_message`, or bind now if it was not called.
        let listener = self
            .listener
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let listener = match listener {
            Some(listener) => listener,
            None => bind_listener(addr)?,
        };

        let server = axum_server::from_tcp_rustls(listener, self.config.clone()).map_err(|e| {
            tracing::error!(error = %e, addr = %addr, "failed to start local HTTPS server");
            Error::ChannelMessenger(format!("Failed to start local HTTPS server on {addr}: {e}"))
        })?;

        let handle = Handle::new();
        let shutdown_guard = ServerShutdownGuard(handle.clone());

        let service = app(app_state).into_make_service();

        let server_task = tokio::spawn(async move { server.handle(handle).serve(service).await });
        tokio::pin!(server_task);

        tracing::info!(addr = %addr, "HTTPS server started, waiting for callback");

        // Race the callback receiver against server failures and an overall timeout.
        let result = tokio::select! {
            recv_res = timeout(self.callback_timeout, rx.recv()) => {
                match recv_res {
                    Ok(Ok(Ok(code))) => {
                        tracing::info!("authorization code received from callback");
                        Ok(code)
                    }
                    Ok(Ok(Err(e))) => {
                        tracing::warn!(error = %e, "callback was invalid");
                        Err(e)
                    }
                    Ok(Err(e)) => {
                        tracing::error!(error = ?e, "failed to receive authorization code from channel");
                        Err(Error::ChannelMessenger(format!(
                            "Channel receive error: {e:?}"
                        )))
                    }
                    Err(_) => {
                        tracing::error!("timed out waiting for OAuth callback");
                        Err(Error::ChannelMessenger(format!(
                            "Timed out after {}s waiting for the authorization callback",
                            self.callback_timeout.as_secs()
                        )))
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
                        tracing::error!(error = %io_err, addr = %addr, "local HTTPS server failed to serve");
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

/// Binds the callback port. The listener is non-blocking, as `axum_server` requires.
fn bind_listener(addr: SocketAddr) -> Result<TcpListener, Error> {
    let listener = TcpListener::bind(addr).map_err(|e| {
        tracing::error!(error = %e, addr = %addr, "failed to bind callback port");
        Error::ChannelMessenger(format!("Failed to bind {addr}: {e}"))
    })?;

    listener.set_nonblocking(true).map_err(|e| {
        tracing::error!(error = %e, addr = %addr, "failed to make listener non-blocking");
        Error::ChannelMessenger(format!("Failed to configure listener on {addr}: {e}"))
    })?;

    Ok(listener)
}

/// Why a browser cannot be opened on this machine, if that can be told up front.
///
/// On Linux and the BSDs a browser needs a display (or an explicit `BROWSER`); without
/// one `xdg-open` may still exit successfully while nothing ever appears. WSL can open
/// the Windows browser without `DISPLAY`.
fn unavailable_browser_reason(
    needs_display: bool,
    env_is_set: impl Fn(&str) -> bool,
) -> Option<&'static str> {
    const DISPLAY_HINTS: [&str; 4] = ["DISPLAY", "WAYLAND_DISPLAY", "WSL_DISTRO_NAME", "BROWSER"];

    if needs_display && !DISPLAY_HINTS.iter().any(|name| env_is_set(name)) {
        return Some("no graphical display found (DISPLAY and WAYLAND_DISPLAY are not set)");
    }

    None
}

fn app(app_state: AppState) -> Router {
    Router::new()
        .route("/", get(get_code))
        .with_state(app_state)
}

#[derive(Debug, Clone, FromRef)]
struct AppState {
    csrf: CsrfToken,
    tx: Sender<CallbackResult>,
}

#[instrument(skip_all)]
async fn get_code(
    Query(query): Query<AuthRequest>,
    State(csrf): State<CsrfToken>,
    State(tx): State<Sender<CallbackResult>>,
) -> Response {
    tracing::debug!("received OAuth callback request");

    // Not an OAuth callback at all (port scanner, health check, other local program):
    // answer it, but keep waiting for the real callback.
    if !query.is_callback() {
        tracing::debug!("ignoring a request that is not an OAuth callback");
        return (
            StatusCode::BAD_REQUEST,
            Html("<h1>Not an authorization callback</h1>"),
        )
            .into_response();
    }

    let code = match query.into_code(&csrf) {
        Ok(code) => code,
        Err(e) => {
            // Report it right away so the caller can fall back instead of waiting for the timeout.
            tracing::warn!(error = %e, "invalid OAuth callback");
            let _ = tx.try_send(Err(e));
            return (
                StatusCode::BAD_REQUEST,
                Html(
                    "<h1>Authentication Failed</h1><p>The callback was not valid. \
                     Please go back to the terminal for further instructions.</p>",
                ),
            )
                .into_response();
        }
    };

    tracing::debug!(code_length = code.len(), "received authorization code");

    match timeout(Duration::from_secs(5), tx.send(Ok(code))).await {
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

    fn config(csrf: CsrfToken, tx: Sender<CallbackResult>) -> AppState {
        AppState { csrf, tx }
    }

    fn free_port() -> u16 {
        TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    async fn callback(query: &str, csrf: CsrfToken) -> (StatusCode, Receiver<CallbackResult>) {
        let (tx, rx) = async_channel::unbounded();

        let uri = Uri::builder()
            .path_and_query(format!("/?{query}"))
            .build()
            .unwrap();

        let response = app(config(csrf, tx))
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();

        (response.status(), rx)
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

    #[test]
    fn test_unavailable_browser_reason() {
        let none_set = |_: &str| false;
        let only = |wanted: &'static str| move |name: &str| name == wanted;

        // No display on a platform that needs one.
        assert!(unavailable_browser_reason(true, none_set).is_some());

        // Any of the hints is enough.
        for hint in ["DISPLAY", "WAYLAND_DISPLAY", "WSL_DISTRO_NAME", "BROWSER"] {
            assert_eq!(unavailable_browser_reason(true, only(hint)), None);
        }

        // macOS and Windows never need a display.
        assert_eq!(unavailable_browser_reason(false, none_set), None);
    }

    #[test]
    fn test_bind_listener_reports_port_in_use() {
        let occupied = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = occupied.local_addr().unwrap();

        let err = bind_listener(addr).unwrap_err();
        assert!(matches!(err, Error::ChannelMessenger(m) if m.contains("Failed to bind")));

        // A free port binds fine.
        drop(occupied);
        assert!(bind_listener(addr).is_ok());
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
        assert_eq!(rx.recv().await.unwrap().unwrap(), "code");
    }

    #[test(tokio::test)]
    async fn test_router_reports_abnormal_callbacks_immediately() {
        let csrf = CsrfToken::new("expected".to_string());

        for query in [
            "code=code&state=wrong",              // CSRF mismatch
            "code=code",                          // missing state
            "state=expected",                     // missing code
            "code=&state=expected",               // empty code
            "error=access_denied&state=expected", // user pressed "Deny"
        ] {
            let (status, rx) = callback(query, csrf.clone()).await;

            assert_eq!(status, StatusCode::BAD_REQUEST, "query: {query:?}");
            assert!(
                matches!(rx.try_recv(), Ok(Err(Error::Token(_)))),
                "query: {query:?}"
            );
        }
    }

    #[test(tokio::test)]
    async fn test_receive_returns_abnormal_callback_without_waiting() {
        let certs_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/certs");
        let mut messenger = LocalServerMessenger::new(&certs_dir).await.unwrap();

        messenger
            .with_context(AuthContext {
                auth_url: "https://127.0.0.1:8081".parse().unwrap(),
                csrf: CsrfToken::new("CSRF".to_string()),
                redirect_url: format!("https://127.0.0.1:{}", free_port())
                    .parse()
                    .unwrap(),
            })
            .await
            .unwrap();

        messenger
            .app_state
            .as_ref()
            .unwrap()
            .tx
            .try_send(Err(Error::Token("access_denied".to_string())))
            .unwrap();

        let err = timeout(Duration::from_secs(5), messenger.receive_auth_message())
            .await
            .expect("must not wait for the callback timeout")
            .unwrap_err();
        assert!(matches!(err, Error::Token(m) if m == "access_denied"));
    }

    #[test(tokio::test)]
    async fn test_receive_times_out() {
        let certs_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/certs");
        let mut messenger = LocalServerMessenger::new(&certs_dir)
            .await
            .unwrap()
            .with_callback_timeout(Duration::from_millis(200));

        messenger
            .with_context(AuthContext {
                auth_url: "https://127.0.0.1:8081".parse().unwrap(),
                csrf: CsrfToken::new("CSRF".to_string()),
                redirect_url: format!("https://127.0.0.1:{}", free_port())
                    .parse()
                    .unwrap(),
            })
            .await
            .unwrap();

        let err = messenger.receive_auth_message().await.unwrap_err();
        assert!(matches!(err, Error::ChannelMessenger(m) if m.contains("Timed out")));
    }

    #[test(tokio::test)]
    async fn test_with_context_releases_a_leftover_listener() {
        let certs_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/certs");
        let mut messenger = LocalServerMessenger::new(&certs_dir).await.unwrap();

        let listener = bind_listener(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let addr = listener.local_addr().unwrap();
        *messenger.listener.lock().unwrap() = Some(listener);

        messenger
            .with_context(AuthContext {
                auth_url: "https://127.0.0.1:8081".parse().unwrap(),
                csrf: CsrfToken::new("CSRF".to_string()),
                redirect_url: format!("https://127.0.0.1:{}", addr.port())
                    .parse()
                    .unwrap(),
            })
            .await
            .unwrap();

        assert!(messenger.listener.lock().unwrap().is_none());
        assert!(bind_listener(addr).is_ok(), "the port must be free again");
    }

    #[test(tokio::test)]
    async fn test_router_ignores_requests_that_are_not_callbacks() {
        let csrf = CsrfToken::new("expected".to_string());

        for query in ["", "foo=bar", "favicon=1"] {
            let (status, rx) = callback(query, csrf.clone()).await;

            assert_eq!(status, StatusCode::BAD_REQUEST, "query: {query:?}");
            assert!(rx.try_recv().is_err(), "nothing may be reported: {query:?}");
        }
    }

    /// Requests `/?{query}` over real TLS, retrying while the server is still starting up.
    async fn https_get(port: u16, query: &str) -> StatusCode {
        let client = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .build()
            .unwrap();
        let url = format!("https://127.0.0.1:{port}/?{query}");

        for _ in 0..100 {
            match client.get(&url).send().await {
                Ok(response) => return response.status(),
                Err(e) if e.is_connect() => tokio::time::sleep(Duration::from_millis(50)).await,
                Err(e) => panic!("request failed: {e}"),
            }
        }
        panic!("the local server never came up");
    }

    async fn messenger_for(port: u16) -> LocalServerMessenger {
        let certs_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/certs");
        let mut messenger = LocalServerMessenger::new(&certs_dir).await.unwrap();

        messenger
            .with_context(AuthContext {
                auth_url: "https://127.0.0.1:8081".parse().unwrap(),
                csrf: CsrfToken::new("CSRF".to_string()),
                redirect_url: format!("https://127.0.0.1:{port}").parse().unwrap(),
            })
            .await
            .unwrap();

        messenger
    }

    #[test(tokio::test)]
    async fn test_receive_over_real_https() {
        let port = free_port();
        let messenger = messenger_for(port).await;

        let client_side = async {
            // A stray request first: it is answered but must not end the wait.
            let probe = https_get(port, "").await;
            let callback = https_get(port, "code=abc&state=CSRF").await;
            (probe, callback)
        };
        let (received, (probe, callback)) = tokio::join!(
            timeout(Duration::from_secs(30), messenger.receive_auth_message()),
            client_side
        );

        assert_eq!(probe, StatusCode::BAD_REQUEST);
        assert_eq!(callback, StatusCode::OK);
        assert_eq!(received.expect("timed out").unwrap(), "abc");
        assert!(
            bind_listener(SocketAddr::from(([127, 0, 0, 1], port))).is_ok(),
            "the port must be released once the code was received"
        );
    }

    #[test(tokio::test)]
    async fn test_receive_over_real_https_reports_an_abnormal_callback() {
        let port = free_port();
        let messenger = messenger_for(port).await;

        let (received, status) = tokio::join!(
            timeout(Duration::from_secs(30), messenger.receive_auth_message()),
            https_get(port, "error=access_denied&state=CSRF")
        );

        assert_eq!(status, StatusCode::BAD_REQUEST);
        let err = received
            .expect("must not wait for the timeout")
            .unwrap_err();
        assert!(matches!(err, Error::Token(m) if m.contains("access_denied")));
        assert!(
            bind_listener(SocketAddr::from(([127, 0, 0, 1], port))).is_ok(),
            "the port must be released after a failure too"
        );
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
