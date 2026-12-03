//! A composite messenger that falls back to a secondary messenger if the primary one fails.
//!
//! The fallback is strictly sequential: the secondary messenger is only started once the
//! default one has failed (the browser cannot be opened, the callback port cannot be bound,
//! the callback is abnormal, the wait times out, ...) or the authorization code it produced
//! was rejected by the authorization server.

use tracing::instrument;

use super::{AuthContext, Authorization, ChannelMessenger, LoginError, Rejection};
use crate::error::Error;

#[derive(Debug)]
pub struct CompoundMessenger<CM0: ChannelMessenger, CM1: ChannelMessenger> {
    default: CM0,
    other: CM1,
}

impl<CM0: ChannelMessenger, CM1: ChannelMessenger> CompoundMessenger<CM0, CM1> {
    pub fn new(default: CM0, other: CM1) -> Self {
        Self { default, other }
    }
}

/// An [`Authorization`] whose contexts tell the user why this is a fallback.
struct WithNotice<'a, A> {
    inner: &'a A,
    notice: String,
}

impl<A: Authorization> Authorization for WithNotice<'_, A> {
    type Output = A::Output;

    fn new_context(&self) -> AuthContext {
        AuthContext {
            notice: Some(self.notice.clone()),
            ..self.inner.new_context()
        }
    }

    async fn exchange(&self, code: String) -> Result<Self::Output, Rejection> {
        self.inner.exchange(code).await
    }
}

impl<CM0: ChannelMessenger, CM1: ChannelMessenger> ChannelMessenger
    for CompoundMessenger<CM0, CM1>
{
    #[instrument(skip_all)]
    async fn login<A: Authorization>(&self, auth: &A) -> Result<A::Output, LoginError> {
        let default_error = match self.default.login(auth).await {
            Ok(output) => return Ok(output),
            // Another channel would not help either.
            Err(e @ LoginError::Fatal(_)) => return Err(e),
            Err(LoginError::Channel(e)) => e,
        };

        tracing::warn!(error = %default_error, "default messenger failed; falling back to the secondary messenger");

        let fallback = WithNotice {
            inner: auth,
            notice: default_error.to_string(),
        };
        match self.other.login(&fallback).await {
            Ok(output) => Ok(output),
            Err(e @ LoginError::Fatal(_)) => Err(e),
            Err(LoginError::Channel(other_error)) => {
                tracing::error!(error = %other_error, "secondary messenger failed too");
                Err(LoginError::Channel(Error::ChannelMessenger(format!(
                    "No messenger could complete the login: {default_error}; {other_error}"
                ))))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use test_log::test;

    use crate::token::channel_messenger::{
        local_server::LocalServerMessenger,
        mock::{Answer, MockAuth, MockMessenger},
        stdio_messenger::StdioMessenger,
    };

    use super::*;

    #[test(tokio::test)]
    async fn test_no_fallback_when_default_succeeds() {
        let messenger = CompoundMessenger::new(
            MockMessenger::delivering("code"),
            MockMessenger::delivering("unused"),
        );
        let auth = MockAuth::default();

        assert_eq!(messenger.login(&auth).await.unwrap(), "code");

        assert_eq!(messenger.other.logins(), 0);
    }

    #[test(tokio::test)]
    async fn test_falls_back_and_tells_the_secondary_why() {
        let messenger = CompoundMessenger::new(
            MockMessenger::unavailable("cannot open a browser"),
            MockMessenger::delivering("code"),
        );
        let auth = MockAuth::default();

        assert_eq!(messenger.login(&auth).await.unwrap(), "code");

        assert_eq!(messenger.default.notices(), vec![None]);
        let notices = messenger.other.notices();
        assert_eq!(notices.len(), 1);
        assert!(
            notices[0]
                .as_deref()
                .is_some_and(|n| n.contains("cannot open a browser")),
            "{notices:?}"
        );
    }

    #[test(tokio::test)]
    async fn test_falls_back_when_the_code_is_rejected_and_uses_a_new_csrf_state() {
        let messenger = CompoundMessenger::new(
            MockMessenger::delivering("bad"),
            MockMessenger::delivering("good"),
        );
        let auth = MockAuth::default();
        auth.answer(Answer::Reject("expired"));

        assert_eq!(messenger.login(&auth).await.unwrap(), "good");

        assert_eq!(auth.exchanged(), ["bad", "good"]);
        let csrfs = auth.csrfs();
        assert_eq!(csrfs.len(), 2);
        assert_ne!(csrfs[0], csrfs[1], "every attempt needs its own CSRF state");
        let notice = messenger.other.notices()[0].clone().unwrap();
        assert!(
            notice.contains("rejected") && notice.contains("expired"),
            "{notice}"
        );
    }

    #[test(tokio::test)]
    async fn test_does_not_fall_back_when_logging_in_again_cannot_help() {
        let messenger = CompoundMessenger::new(
            MockMessenger::delivering("code"),
            MockMessenger::delivering("unused"),
        );
        let auth = MockAuth::default();
        auth.answer(Answer::Fail("invalid client"));

        let err = messenger.login(&auth).await.unwrap_err();

        assert!(matches!(err, LoginError::Fatal(_)), "{err}");
        assert_eq!(messenger.other.logins(), 0);
    }

    #[test(tokio::test)]
    async fn test_reports_both_errors_when_nothing_works() {
        let messenger = CompoundMessenger::new(
            MockMessenger::unavailable("first"),
            MockMessenger::unavailable("second"),
        );

        let err = messenger.login(&MockAuth::default()).await.unwrap_err();

        let message = err.to_string();
        assert!(
            matches!(err, LoginError::Channel(_))
                && message.contains("first")
                && message.contains("second"),
            "{message}"
        );
    }

    #[test(tokio::test)]
    async fn test_every_login_starts_with_the_default_messenger_again() {
        let messenger = CompoundMessenger::new(
            MockMessenger::unavailable("browser gone"),
            MockMessenger::delivering("first"),
        );
        let auth = MockAuth::default();
        assert_eq!(messenger.login(&auth).await.unwrap(), "first");

        // The next login is not stuck on the secondary messenger.
        messenger
            .default
            .push(crate::token::channel_messenger::mock::Step::Deliver(
                "second",
            ));
        assert_eq!(messenger.login(&auth).await.unwrap(), "second");
        assert_eq!(messenger.default.logins(), 2);
        assert_eq!(messenger.other.logins(), 1);
    }

    #[test(tokio::test)]
    #[ignore = "Testing manually for compound verification. Should be --nocapture"]
    async fn test_compound_messenger() {
        let certs_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/certs");
        let messenger = CompoundMessenger::new(
            LocalServerMessenger::new(&certs_dir).await.unwrap(),
            StdioMessenger::new(),
        );
        let auth = MockAuth::with_fixed_csrf("CSRF").with_redirect_url("https://127.0.0.1:8081");

        // If falling back to stdio, input: https://127.0.0.1:8081/?state=CSRF&code=code
        assert_eq!("code", messenger.login(&auth).await.unwrap());
    }
}
