//! How the user is taken through the browser login.
//!
//! A [`ChannelMessenger`] has one job: [`login`](ChannelMessenger::login). It gets the user
//! to the Schwab login page, collects the authorization code that comes back, and hands it to
//! the [`Authorization`] it was given. Everything else (state, ports, prompts) lives inside
//! that one call, so a messenger has no protocol to follow and nothing to reset between logins.

pub mod compound_messenger;
pub mod local_server;
pub mod stdio_messenger;

use oauth2::CsrfToken;
use std::future::Future;
use url::Url;

pub use compound_messenger::CompoundMessenger;
pub use local_server::LocalServerMessenger;
pub use stdio_messenger::StdioMessenger;

use crate::Error;

/// Everything a messenger needs for one login attempt.
///
/// Every attempt gets its own context, with its own CSRF `state` and authorization URL.
#[derive(Debug, Clone)]
pub struct AuthContext {
    pub auth_url: Url,
    pub csrf: CsrfToken,
    pub redirect_url: Url,
    /// Why this attempt is a fallback after another channel failed, if it is. A messenger
    /// that talks to the user should show it.
    pub notice: Option<String>,
}

/// Why the authorization server did not accept an authorization code.
#[derive(Debug)]
pub enum Rejection {
    /// The server answered and refused the code (expired, used, malformed, or an error whose
    /// kind cannot be trusted to tell that apart from bad credentials). Logging in again can
    /// help.
    Rejected(String),
    /// The exchange failed in a way that logging in again cannot fix: the server cannot be
    /// reached.
    Failed(Error),
}

/// Why a login did not complete.
#[derive(thiserror::Error, Debug)]
pub enum LoginError {
    /// This channel could not complete the login. Another channel may still succeed.
    #[error("{0}")]
    Channel(Error),
    /// Another channel would not help either.
    #[error("{0}")]
    Fatal(Error),
}

impl LoginError {
    #[must_use]
    pub fn into_error(self) -> Error {
        match self {
            Self::Channel(e) | Self::Fatal(e) => e,
        }
    }
}

impl From<Error> for LoginError {
    fn from(e: Error) -> Self {
        Self::Channel(e)
    }
}

impl From<Rejection> for LoginError {
    fn from(rejection: Rejection) -> Self {
        match rejection {
            Rejection::Rejected(reason) => Self::Channel(Error::Token(format!(
                "the authorization server rejected the authorization code ({reason})"
            ))),
            Rejection::Failed(e) => Self::Fatal(e),
        }
    }
}

/// The party that knows how to start a login and what to do with the code it produces.
pub trait Authorization: Sync {
    /// What a successful exchange produces.
    type Output: Send;

    /// A fresh context (new CSRF `state`, new authorization URL) for one login attempt.
    fn new_context(&self) -> AuthContext;

    /// Exchanges the authorization code for the result of the login.
    fn exchange(
        &self,
        code: String,
    ) -> impl Future<Output = Result<Self::Output, Rejection>> + Send;
}

/// A way of taking the user through the login.
pub trait ChannelMessenger: Sync + Send {
    /// Runs one login: gets a context from `auth`, sends the user to the login page, collects
    /// the authorization code, and returns what `auth` made of it.
    ///
    /// A messenger may try again with a new context when the code is rejected, if the user
    /// can do something about it. Otherwise it fails with [`LoginError::Channel`] (so another
    /// channel can take over) or, if `auth` said logging in again is pointless,
    /// [`LoginError::Fatal`].
    fn login<A: Authorization>(
        &self,
        auth: &A,
    ) -> impl Future<Output = Result<A::Output, LoginError>> + Send;
}

#[cfg(test)]
pub(crate) mod mock {
    //! Scriptable stand-ins shared by the unit tests.

    use std::collections::VecDeque;
    use std::sync::Mutex;

    use oauth2::CsrfToken;

    use super::{AuthContext, Authorization, ChannelMessenger, LoginError, Rejection};
    use crate::Error;

    /// What a [`MockAuth`] answers to the next code (it accepts when nothing is scripted).
    #[derive(Debug)]
    pub(crate) enum Answer {
        Reject(&'static str),
        Fail(&'static str),
    }

    /// An [`Authorization`] that accepts, rejects or fails codes as scripted.
    /// Its output is the accepted code.
    #[derive(Debug, Default)]
    pub(crate) struct MockAuth {
        pub(crate) fixed_csrf: Option<String>,
        pub(crate) redirect_url: Option<String>,
        answers: Mutex<VecDeque<Answer>>,
        contexts: Mutex<Vec<AuthContext>>,
        exchanged: Mutex<Vec<String>>,
    }

    impl MockAuth {
        pub(crate) fn with_fixed_csrf(csrf: &str) -> Self {
            Self {
                fixed_csrf: Some(csrf.to_owned()),
                ..Self::default()
            }
        }

        pub(crate) fn with_redirect_url(mut self, url: &str) -> Self {
            self.redirect_url = Some(url.to_owned());
            self
        }

        pub(crate) fn answer(&self, answer: Answer) {
            self.answers.lock().unwrap().push_back(answer);
        }

        pub(crate) fn contexts(&self) -> Vec<AuthContext> {
            self.contexts.lock().unwrap().clone()
        }

        pub(crate) fn csrfs(&self) -> Vec<String> {
            self.contexts()
                .iter()
                .map(|c| c.csrf.secret().clone())
                .collect()
        }

        pub(crate) fn exchanged(&self) -> Vec<String> {
            self.exchanged.lock().unwrap().clone()
        }
    }

    impl Authorization for MockAuth {
        type Output = String;

        fn new_context(&self) -> AuthContext {
            let context = AuthContext {
                auth_url: "https://auth.example/login".parse().unwrap(),
                csrf: self
                    .fixed_csrf
                    .clone()
                    .map_or_else(CsrfToken::new_random, CsrfToken::new),
                redirect_url: self
                    .redirect_url
                    .as_deref()
                    .unwrap_or("https://127.0.0.1:8080")
                    .parse()
                    .unwrap(),
                notice: None,
            };
            self.contexts.lock().unwrap().push(context.clone());
            context
        }

        async fn exchange(&self, code: String) -> Result<String, Rejection> {
            self.exchanged.lock().unwrap().push(code.clone());
            match self.answers.lock().unwrap().pop_front() {
                None => Ok(code),
                Some(Answer::Reject(reason)) => Err(Rejection::Rejected(reason.to_owned())),
                Some(Answer::Fail(reason)) => Err(Rejection::Failed(Error::Token(reason.into()))),
            }
        }
    }

    /// What a [`MockMessenger`] does on its next login.
    #[derive(Debug)]
    pub(crate) enum Step {
        /// The user comes back with this code, which is handed to the authorization.
        Deliver(&'static str),
        /// The channel cannot be used.
        Unavailable(&'static str),
    }

    /// A [`ChannelMessenger`] that follows a script. With nothing left to do it is unavailable.
    #[derive(Debug, Default)]
    pub(crate) struct MockMessenger {
        script: Mutex<VecDeque<Step>>,
        /// The `notice` of the context of every login.
        notices: Mutex<Vec<Option<String>>>,
    }

    impl MockMessenger {
        pub(crate) fn delivering(code: &'static str) -> Self {
            let messenger = Self::default();
            messenger.push(Step::Deliver(code));
            messenger
        }

        pub(crate) fn unavailable(reason: &'static str) -> Self {
            let messenger = Self::default();
            messenger.push(Step::Unavailable(reason));
            messenger
        }

        pub(crate) fn push(&self, step: Step) {
            self.script.lock().unwrap().push_back(step);
        }

        pub(crate) fn logins(&self) -> usize {
            self.notices.lock().unwrap().len()
        }

        pub(crate) fn notices(&self) -> Vec<Option<String>> {
            self.notices.lock().unwrap().clone()
        }
    }

    impl ChannelMessenger for MockMessenger {
        async fn login<A: Authorization>(&self, auth: &A) -> Result<A::Output, LoginError> {
            let context = auth.new_context();
            self.notices.lock().unwrap().push(context.notice);

            let step = self.script.lock().unwrap().pop_front();
            match step {
                Some(Step::Deliver(code)) => Ok(auth.exchange(code.to_owned()).await?),
                Some(Step::Unavailable(reason)) => {
                    Err(Error::ChannelMessenger(reason.to_owned()).into())
                }
                None => Err(Error::ChannelMessenger("script exhausted".into()).into()),
            }
        }
    }
}
