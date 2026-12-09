//! A messenger that receives the OAuth callback on a local HTTPS server.
//!
//! One login is one function call: bind the callback port, open the browser, wait for the
//! redirect, exchange the code, answer the browser with how that went, and release the port.
//! Nothing is kept between logins.

use async_channel::Sender;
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
    future::Future,
    io,
    net::{SocketAddr, TcpListener},
    path::Path,
    result::Result,
};
use tokio::{
    sync::oneshot,
    time::{Duration, timeout},
};
use tracing::instrument;
use url::Url;

use super::{Authorization, ChannelMessenger};
use crate::{error::Error, token::callback::AuthRequest};

/// Default duration to wait for the OAuth callback before timing out.
///
/// Logging in may involve two-factor authentication, so this is deliberately generous,
/// but short enough that a fallback does not leave the user waiting for ages.
/// Use [`LocalServerMessenger::with_callback_timeout`] to change it.
const DEFAULT_CALLBACK_TIMEOUT: Duration = Duration::from_mins(5);

/// Graceful shutdown period allowing in-flight HTTP responses to finish flushing.
const SERVER_SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_secs(10);

/// What the callback handler reports to the login that is waiting for it.
enum Callback {
    /// The browser came back with something that is not a usable authorization code.
    Invalid(Error),
    /// The browser came back with a code. The browser is kept waiting for `exchange_result`,
    /// which says whether the code was exchanged for a token (`true`) or not (`false`).
    Code {
        code: String,
        exchange_result: oneshot::Sender<bool>,
    },
}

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
        })
    }

    /// Sets how long a login waits for the browser to be redirected to the local server.
    #[must_use]
    pub fn with_callback_timeout(mut self, callback_timeout: Duration) -> Self {
        self.callback_timeout = callback_timeout;
        self
    }

    /// One login. `open_browser` sends the user to the login page; it is a parameter so that
    /// the tests can play the browser.
    async fn login_via<A, B, Fut>(&self, auth: &A, open_browser: B) -> Result<A::Output, Error>
    where
        A: Authorization,
        B: FnOnce(Url) -> Fut + Send,
        Fut: Future<Output = Result<(), Error>> + Send,
    {
        let context = auth.new_context();
        let addr = parse_socket_addr(&context.redirect_url).map_err(Error::ChannelMessenger)?;

        // Bind first: if the callback port is unusable there is no point in opening a browser.
        let listener = bind_listener(addr)?;
        open_browser(context.auth_url).await?;

        let server = axum_server::from_tcp_rustls(listener, self.config.clone()).map_err(|e| {
            tracing::error!(error = %e, addr = %addr, "failed to start local HTTPS server");
            Error::ChannelMessenger(format!("Failed to start local HTTPS server on {addr}: {e}"))
        })?;
        let (callback_sender, callback_receiver) = async_channel::bounded(1);
        let router = app(AppState {
            csrf: context.csrf,
            callback_sender,
        });

        let handle = Handle::new();
        let shutdown_guard = ServerShutdownGuard(handle.clone());
        let mut server_task = tokio::spawn(async move {
            server
                .handle(handle)
                .serve(router.into_make_service())
                .await
        });
        tracing::info!(addr = %addr, "HTTPS server started, waiting for callback");

        // Race the callback against server failures and an overall timeout.
        let callback = tokio::select! {
            received = timeout(self.callback_timeout, callback_receiver.recv()) => match received {
                Ok(Ok(callback)) => Ok(callback),
                Ok(Err(e)) => Err(Error::ChannelMessenger(format!("Channel receive error: {e:?}"))),
                Err(_) => {
                    tracing::error!("timed out waiting for OAuth callback");
                    Err(Error::ChannelMessenger(format!(
                        "Timed out after {}s waiting for the authorization callback",
                        self.callback_timeout.as_secs()
                    )))
                }
            },
            stopped = &mut server_task => Err(server_stopped(stopped)),
        };

        let result = match callback {
            Ok(Callback::Code {
                code,
                exchange_result,
            }) => {
                tracing::info!("authorization code received from callback");
                let exchanged = auth.exchange(code).await;
                // The browser has been waiting for this.
                let _ = exchange_result.send(exchanged.is_ok());
                exchanged.map_err(Error::from)
            }
            Ok(Callback::Invalid(e)) => {
                tracing::warn!(error = %e, "callback was invalid");
                Err(Error::ChannelMessenger(format!("Invalid callback: {e}")))
            }
            Err(e) => Err(e),
        };

        // Trigger graceful shutdown, and wait for the server task to finish flushing the
        // browser's answer and release the port.
        drop(shutdown_guard);
        if !server_task.is_finished() {
            let _ = server_task.await;
        }

        result
    }
}

impl ChannelMessenger for LocalServerMessenger {
    #[instrument(skip_all)]
    async fn login<A: Authorization>(&self, auth: &A) -> Result<A::Output, Error> {
        self.login_via(auth, |auth_url| async move {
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

            tracing::info!("opening browser for user authorization");

            // Offload blocking browser launch to Tokio's blocking thread pool.
            tokio::task::spawn_blocking(move || open::that(auth_url.as_ref()))
                .await
                .map_err(|e| {
                    tracing::error!(error = %e, "browser open task panicked or was cancelled");
                    Error::ChannelMessenger(format!("Failed to join browser open task: {e}"))
                })?
                .map_err(|e| {
                    tracing::error!(error = %e, "failed to open browser");
                    Error::ChannelMessenger(format!("Failed to open browser: {e}"))
                })
        })
        .await
    }
}

/// Why the server task ended before a callback arrived.
fn server_stopped(stopped: Result<io::Result<()>, tokio::task::JoinError>) -> Error {
    match stopped {
        Ok(Ok(())) => Error::ChannelMessenger("Local HTTPS server stopped unexpectedly".into()),
        Ok(Err(e)) => Error::ChannelMessenger(format!("Local HTTPS server error: {e}")),
        Err(e) => Error::ChannelMessenger(format!("Local HTTPS server task failed: {e}")),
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
    callback_sender: Sender<Callback>,
}

#[instrument(skip_all)]
async fn get_code(
    Query(query): Query<AuthRequest>,
    State(csrf): State<CsrfToken>,
    State(callback_sender): State<Sender<Callback>>,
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
            // Report it right away so the login can end instead of waiting for the timeout.
            tracing::warn!(error = %e, "invalid OAuth callback");
            let _ = callback_sender.try_send(Callback::Invalid(e));
            return (
                StatusCode::BAD_REQUEST,
                Html(
                    "<h1>Authentication Failed</h1><p>The callback was not valid. \
                     Please go back to the application for further instructions.</p>",
                ),
            )
                .into_response();
        }
    };

    tracing::debug!(code_length = code.len(), "received authorization code");

    // The code is only the first half of the login. Hold the browser until the token exchange
    // has finished, so the page can say how it really went.
    let (exchange_result, exchange_result_receiver) = oneshot::channel();
    if callback_sender
        .try_send(Callback::Code {
            code,
            exchange_result,
        })
        .is_err()
    {
        tracing::warn!("a login is already in progress or has ended");
        return (
            StatusCode::CONFLICT,
            Html("<h1>Login already in progress</h1>"),
        )
            .into_response();
    }

    // No answer (the login ended without one) gets a neutral page.
    result_page(exchange_result_receiver.await.ok()).into_response()
}

fn result_page(success: Option<bool>) -> Html<&'static str> {
    Html(match success {
        Some(true) => {
            "<html><head><title>Login Successful</title></head><body>\
             <h1>✓ Login Successful</h1><p>You can now safely close this window.</p>\
             </body></html>"
        }
        Some(false) => {
            "<html><head><title>Login Failed</title></head><body>\
             <h1>Login Failed</h1><p>The authorization code was not accepted. \
             Please go back to the application and follow its instructions.</p>\
             </body></html>"
        }
        None => {
            "<html><head><title>Authorization Code Received</title></head><body>\
             <h1>Authorization Code Received</h1><p>You can close this window.</p>\
             </body></html>"
        }
    })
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
        http::{Request, Uri},
    };
    use pretty_assertions::assert_eq;
    use std::path::PathBuf;
    use test_log::test;
    use tower::ServiceExt; // for `oneshot` and `ready`

    use super::*;
    use crate::token::channel_messenger::mock::{Answer, MockAuth};

    const CSRF: &str = "CSRF";

    fn free_port() -> u16 {
        TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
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

    // ---- the handler, without a network ------------------------------------------------

    /// Sends `/?{query}` to the router and returns what the login side would receive.
    async fn request_callback(query: &str) -> (StatusCode, async_channel::Receiver<Callback>) {
        let (callback_sender, callback_receiver) = async_channel::unbounded();
        let uri = Uri::builder()
            .path_and_query(format!("/?{query}"))
            .build()
            .unwrap();

        let state = AppState {
            csrf: CsrfToken::new("expected".to_string()),
            callback_sender,
        };
        let response = app(state)
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();

        (response.status(), callback_receiver)
    }

    #[test(tokio::test)]
    async fn test_router_reports_abnormal_callbacks_immediately() {
        for query in [
            "code=code&state=wrong",              // CSRF mismatch
            "code=code",                          // missing state
            "state=expected",                     // missing code
            "code=&state=expected",               // empty code
            "error=access_denied&state=expected", // user pressed "Deny"
        ] {
            let (status, callback_receiver) = request_callback(query).await;

            assert_eq!(status, StatusCode::BAD_REQUEST, "query: {query:?}");
            assert!(
                matches!(
                    callback_receiver.try_recv(),
                    Ok(Callback::Invalid(Error::InvalidCallback(_)))
                ),
                "query: {query:?}"
            );
        }
    }

    #[test(tokio::test)]
    async fn test_router_ignores_requests_that_are_not_callbacks() {
        for query in ["", "foo=bar", "favicon=1"] {
            let (status, callback_receiver) = request_callback(query).await;

            assert_eq!(status, StatusCode::BAD_REQUEST, "query: {query:?}");
            assert!(
                callback_receiver.try_recv().is_err(),
                "nothing may be reported: {query:?}"
            );
        }
    }

    /// Plays a good callback and answers the waiting browser as if the exchange
    /// had `exchange_accepted` (`None`: nobody answers).
    async fn page_for(exchange_accepted: Option<bool>) -> String {
        let (callback_sender, callback_receiver) = async_channel::unbounded();
        let state = AppState {
            csrf: CsrfToken::new("expected".to_string()),
            callback_sender,
        };
        let request = app(state).oneshot(
            Request::builder()
                .uri("/?code=code&state=expected")
                .body(Body::empty())
                .unwrap(),
        );

        let login_side = async {
            let Callback::Code {
                code,
                exchange_result,
            } = callback_receiver.recv().await.unwrap()
            else {
                panic!("expected a code");
            };
            assert_eq!(code, "code");
            if let Some(accepted) = exchange_accepted {
                exchange_result.send(accepted).unwrap();
            } // otherwise the sender is dropped without an answer
        };

        let (response, ()) = tokio::join!(request, login_side);
        let response = response.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[test(tokio::test)]
    async fn test_the_page_shows_how_the_login_really_went() {
        let success = page_for(Some(true)).await;
        assert!(success.contains("Login Successful"), "{success}");

        let failure = page_for(Some(false)).await;
        assert!(failure.contains("Login Failed"), "{failure}");
        assert!(!failure.contains("Successful"), "{failure}");

        let unknown = page_for(None).await;
        assert!(unknown.contains("Authorization Code Received"), "{unknown}");
        assert!(!unknown.contains("Successful") && !unknown.contains("Failed"));
    }

    // ---- a whole login over real TLS ---------------------------------------------------

    /// Requests `/?{query}` over real TLS, retrying while the server is still starting up.
    async fn https_get(port: u16, query: &str) -> (StatusCode, String) {
        let client = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .build()
            .unwrap();
        let url = format!("https://127.0.0.1:{port}/?{query}");

        for _ in 0..100 {
            match client.get(&url).send().await {
                Ok(response) => {
                    let status = response.status();
                    return (status, response.text().await.unwrap());
                }
                Err(e) if e.is_connect() => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(e) => panic!("request failed: {e}"),
            }
        }
        panic!("the local server never came up");
    }

    async fn messenger() -> LocalServerMessenger {
        let certs_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/certs");
        LocalServerMessenger::new(&certs_dir).await.unwrap()
    }

    fn auth_for(port: u16) -> MockAuth {
        MockAuth::with_fixed_csrf(CSRF).with_redirect_url(&format!("https://127.0.0.1:{port}"))
    }

    /// Runs a whole login in which the "browser" requests each of `queries` in turn.
    /// Returns the login result and what the browser was answered.
    async fn login_with_browser(
        messenger: &LocalServerMessenger,
        auth: &MockAuth,
        port: u16,
        queries: &'static [&'static str],
    ) -> (Result<String, Error>, Vec<(StatusCode, String)>) {
        let (browser_answers_sender, browser_answers_receiver) = async_channel::unbounded();
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            messenger.login_via(auth, move |_url| async move {
                tokio::spawn(async move {
                    for query in queries {
                        browser_answers_sender
                            .send(https_get(port, query).await)
                            .await
                            .unwrap();
                    }
                });
                Ok(())
            }),
        )
        .await
        .expect("the login must not hang");

        // The login only ends once the browser has been answered.
        let mut answers = Vec::new();
        while let Ok(answer) = browser_answers_receiver.try_recv() {
            answers.push(answer);
        }
        (result, answers)
    }

    fn port_is_free(port: u16) -> bool {
        bind_listener(SocketAddr::from(([127, 0, 0, 1], port))).is_ok()
    }

    #[test(tokio::test)]
    async fn test_login_succeeds_and_tells_the_browser_so() {
        let port = free_port();
        let auth = auth_for(port);

        // A stray request first: it is answered but must not end the wait.
        let (result, answers) = login_with_browser(
            &messenger().await,
            &auth,
            port,
            &["", "code=abc&state=CSRF"],
        )
        .await;

        assert_eq!(result.unwrap(), "abc");
        assert_eq!(answers[0].0, StatusCode::BAD_REQUEST);
        assert_eq!(answers[1].0, StatusCode::OK);
        assert!(answers[1].1.contains("Login Successful"), "{answers:?}");
        assert!(port_is_free(port), "the port must be released");
    }

    #[test(tokio::test)]
    async fn test_login_tells_the_browser_when_the_code_is_rejected() {
        let port = free_port();
        let auth = auth_for(port);
        auth.answer(Answer::Reject("expired"));

        let (result, answers) =
            login_with_browser(&messenger().await, &auth, port, &["code=abc&state=CSRF"]).await;

        let err = result.unwrap_err();
        assert!(
            matches!(&err, Error::CodeRejected(_)) && err.to_string().contains("expired"),
            "{err}"
        );
        assert!(answers[0].1.contains("Login Failed"), "{answers:?}");
        assert!(!answers[0].1.contains("Successful"), "{answers:?}");
        assert!(port_is_free(port));
    }

    #[test(tokio::test)]
    async fn test_login_is_fatal_when_logging_in_again_cannot_help() {
        let port = free_port();
        let auth = auth_for(port);
        auth.answer(Answer::Fail("invalid client"));

        let (result, answers) =
            login_with_browser(&messenger().await, &auth, port, &["code=abc&state=CSRF"]).await;

        assert!(
            matches!(&result, Err(e) if !e.is_channel_failure()),
            "{result:?}"
        );
        assert!(answers[0].1.contains("Login Failed"), "{answers:?}");
    }

    #[test(tokio::test)]
    async fn test_login_reports_an_abnormal_callback_without_waiting() {
        let port = free_port();
        let auth = auth_for(port);

        let (result, answers) = login_with_browser(
            &messenger().await,
            &auth,
            port,
            &["error=access_denied&state=CSRF"],
        )
        .await;

        let err = result.unwrap_err();
        assert!(
            err.is_channel_failure() && err.to_string().contains("access_denied"),
            "{err}"
        );
        assert_eq!(answers[0].0, StatusCode::BAD_REQUEST);
        assert!(auth.exchanged().is_empty(), "no code may be exchanged");
        assert!(
            port_is_free(port),
            "the port must be released after a failure too"
        );
    }

    #[test(tokio::test)]
    async fn test_login_times_out_when_the_browser_never_comes_back() {
        let port = free_port();
        let messenger = messenger()
            .await
            .with_callback_timeout(Duration::from_millis(200));

        let (result, _) = login_with_browser(&messenger, &auth_for(port), port, &[]).await;

        let err = result.unwrap_err();
        assert!(
            err.is_channel_failure() && err.to_string().contains("Timed out"),
            "{err}"
        );
        assert!(port_is_free(port));
    }

    #[test(tokio::test)]
    async fn test_login_gives_the_port_back_when_the_browser_cannot_be_opened() {
        let port = free_port();

        let result = messenger()
            .await
            .login_via(&auth_for(port), |_url| async {
                Err(Error::ChannelMessenger("no browser".into()))
            })
            .await;

        assert!(matches!(&result, Err(e) if e.is_channel_failure()));
        assert!(port_is_free(port));
    }

    #[test(tokio::test)]
    async fn test_login_does_not_open_a_browser_when_the_port_is_taken() {
        let occupied = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = occupied.local_addr().unwrap().port();

        let result = messenger()
            .await
            .login_via(&auth_for(port), |_url| async {
                panic!("the user must not be sent to a login page");
                #[allow(unreachable_code)]
                Ok(())
            })
            .await;

        let err = result.unwrap_err();
        assert!(err.to_string().contains("Failed to bind"), "{err}");
    }

    #[test(tokio::test)]
    #[ignore = "Testing manually for browser verification. Should be --nocapture"]
    async fn test_local_server_messenger() {
        let auth = MockAuth::with_fixed_csrf(CSRF).with_redirect_url("https://127.0.0.1:8081");

        // The real browser is opened at a fake login page; request
        // https://127.0.0.1:8081/?state=CSRF&code=code yourself.
        assert_eq!("code", messenger().await.login(&auth).await.unwrap());
    }
}
