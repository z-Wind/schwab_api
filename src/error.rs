//! Represents all possible errors the Client might encounter.

use std::collections::HashMap;

#[derive(thiserror::Error, Debug)]
pub enum Error {
    // ---- Underlying libraries ----
    #[error("I/O error: {0}")]
    Stdio(#[from] std::io::Error),
    #[error("HTTP error: {0}")]
    Reqwest(#[from] reqwest::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    // ---- Configuration ----
    #[error("Config error: {0}")]
    Config(String),

    // ---- Authorization ----
    /// The token: its file, its expiry, a refresh or an exchange that failed, or an
    /// authorization server that cannot be reached.
    #[error("Token error: {0}")]
    Token(String),
    /// The browser came back from the login page with something that is not a usable
    /// authorization code (missing or mismatching `state`, no `code`, an `error`).
    #[error("Invalid callback: {0}")]
    InvalidCallback(String),
    /// The authorization server refused an authorization code.
    #[error("Authorization code rejected: {0}")]
    CodeRejected(String),
    /// A way of taking the user through the login (browser, local server, terminal) failed.
    #[error("Channel messenger error: {0}")]
    ChannelMessenger(String),

    // ---- Requests and responses ----
    #[error("Order request build error: {0}")]
    OrderRequestBuild(crate::model::trader::order_request::OrderRequestBuilderError),
    #[error("Quote error: {0:?}")]
    Quote(crate::model::QuoteError),
    #[error("Partial quote error: {error:?}, successfully retrieved {} quotes", responses.len())]
    PartialQuote {
        error: crate::model::QuoteError,
        responses: HashMap<String, crate::model::QuoteResponse>,
    },
    #[error("Error response: {0}")]
    Response(crate::model::ErrorResponse),
    #[error("Service error: {0}")]
    Service(crate::model::ServiceError),
    #[error("Conversion error: {0}")]
    Conversion(String),
}
