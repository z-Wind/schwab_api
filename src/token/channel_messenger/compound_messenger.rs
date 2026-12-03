//! A composite messenger that falls back to a secondary messenger if the primary one fails.
//!
//! The fallback is strictly sequential: the secondary messenger is only started once the
//! default one has failed (the browser cannot be opened, the callback port cannot be bound,
//! the callback is abnormal, the wait times out, ...) or the authorization code it produced
//! was rejected by the authorization server.

use std::sync::atomic::{AtomicU8, Ordering};
use tracing::instrument;

use super::{AuthContext, ChannelMessenger};
use crate::error::Error;

/// Represents the active messenger state in the fallback chain.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveMessenger {
    Primary = 0,
    Secondary = 1,
    Exhausted = 2,
}

impl ActiveMessenger {
    /// Defines explicit state transitions without relying on sequential integer arithmetic.
    const fn next(self) -> Self {
        match self {
            Self::Primary => Self::Secondary,
            Self::Secondary | Self::Exhausted => Self::Exhausted,
        }
    }

    const fn from_u8(val: u8) -> Self {
        const PRIMARY: u8 = ActiveMessenger::Primary as u8;
        const SECONDARY: u8 = ActiveMessenger::Secondary as u8;

        match val {
            PRIMARY => Self::Primary,
            SECONDARY => Self::Secondary,
            _ => Self::Exhausted,
        }
    }
}

#[derive(Debug)]
pub struct CompoundMessenger<CM0: ChannelMessenger, CM1: ChannelMessenger> {
    select: AtomicU8,
    default: CM0,
    other: CM1,
}

impl<CM0: ChannelMessenger, CM1: ChannelMessenger> CompoundMessenger<CM0, CM1> {
    pub fn new(default: CM0, other: CM1) -> Self {
        Self {
            select: AtomicU8::new(ActiveMessenger::Primary as u8),
            default,
            other,
        }
    }

    #[cfg(test)]
    pub(crate) fn messengers(&self) -> (&CM0, &CM1) {
        (&self.default, &self.other)
    }

    fn current(&self) -> ActiveMessenger {
        ActiveMessenger::from_u8(self.select.load(Ordering::Acquire))
    }

    /// Safely transitions to the next messenger state using CAS to prevent race conditions
    /// when multiple concurrent tasks fail simultaneously.
    fn advance(&self, expected: ActiveMessenger) -> ActiveMessenger {
        let next = expected.next();
        match self.select.compare_exchange(
            expected as u8,
            next as u8,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => next,
            Err(actual) => ActiveMessenger::from_u8(actual),
        }
    }
}

impl<CM0: ChannelMessenger, CM1: ChannelMessenger> ChannelMessenger
    for CompoundMessenger<CM0, CM1>
{
    #[instrument(skip(self, context), fields(redirect_url = %context.redirect_url))]
    async fn with_context(&mut self, context: AuthContext) -> Result<(), Error> {
        tracing::debug!("configuring compound messenger with auth context");

        // Every authorization attempt starts again with the default messenger.
        self.select
            .store(ActiveMessenger::Primary as u8, Ordering::Release);

        let default_result = self.default.with_context(context.clone()).await;
        let other_result = self.other.with_context(context).await;

        match (default_result, other_result) {
            (Ok(()), Ok(())) => {}
            (Ok(()), Err(e)) => {
                // Only needed if the default messenger fails later on.
                tracing::warn!(error = %e, "failed to configure secondary messenger");
            }
            (Err(e), Ok(())) => {
                // E.g. the redirect URL is not a local address: no local server is possible,
                // but the secondary messenger can still do the job.
                tracing::warn!(
                    error = %e,
                    "failed to configure default messenger; using secondary messenger"
                );
                self.select
                    .store(ActiveMessenger::Secondary as u8, Ordering::Release);
                self.other
                    .notify_fallback(&format!("the default login channel cannot be used ({e})"));
            }
            (Err(default_err), Err(other_err)) => {
                tracing::error!(
                    default_error = %default_err,
                    secondary_error = %other_err,
                    "no messenger could be configured"
                );
                return Err(Error::ChannelMessenger(format!(
                    "No messenger could be configured: {default_err}; {other_err}"
                )));
            }
        }

        tracing::info!("compound messenger configured successfully");
        Ok(())
    }

    #[instrument(skip(self))]
    async fn send_auth_message(&self) -> Result<(), Error> {
        let mut last_error = None;

        loop {
            let current = self.current();

            let result = match current {
                ActiveMessenger::Primary => {
                    tracing::debug!("attempting authentication via default messenger");
                    self.default.send_auth_message().await
                }
                ActiveMessenger::Secondary => {
                    tracing::debug!("attempting authentication via secondary messenger");
                    self.other.send_auth_message().await
                }
                ActiveMessenger::Exhausted => {
                    tracing::error!(state = ?current, "no messengers available for authentication");
                    return Err(last_error.unwrap_or_else(|| {
                        Error::ChannelMessenger("No messengers available to send".to_string())
                    }));
                }
            };

            match result {
                Ok(()) => {
                    tracing::info!(state = ?current, "authentication message sent successfully");
                    return Ok(());
                }
                Err(e) => {
                    let next = self.advance(current);
                    tracing::warn!(
                        state = ?current,
                        error = %e,
                        next_state = ?next,
                        "messenger send failed; switching to next provider"
                    );

                    if current == ActiveMessenger::Primary && next == ActiveMessenger::Secondary {
                        self.other.notify_fallback(&e.to_string());
                    }
                    last_error = Some(e);
                }
            }
        }
    }

    #[instrument(skip(self))]
    async fn receive_auth_message(&self) -> Result<String, Error> {
        loop {
            let current = self.current();
            tracing::debug!(state = ?current, "receiving auth message from selected messenger");

            match current {
                ActiveMessenger::Primary => match self.default.receive_auth_message().await {
                    Ok(code) => return Ok(code),
                    Err(e) => {
                        let next = self.advance(ActiveMessenger::Primary);
                        tracing::warn!(
                            error = %e,
                            next_state = ?next,
                            "default messenger failed during receive; falling back to secondary messenger"
                        );

                        if next == ActiveMessenger::Secondary {
                            self.other.notify_fallback(&e.to_string());

                            // Show the secondary messenger's instructions before looping into
                            // Secondary, whose `receive_auth_message` prints the prompt last.
                            if let Err(send_err) = self.other.send_auth_message().await {
                                self.advance(ActiveMessenger::Secondary);
                                return Err(send_err);
                            }
                        }
                    }
                },
                ActiveMessenger::Secondary => match self.other.receive_auth_message().await {
                    Ok(code) => return Ok(code),
                    Err(e) => {
                        self.advance(ActiveMessenger::Secondary);
                        return Err(e);
                    }
                },
                ActiveMessenger::Exhausted => {
                    tracing::error!(state = ?current, "all messengers exhausted");
                    return Err(Error::ChannelMessenger(
                        "No active messenger to receive from".to_string(),
                    ));
                }
            }
        }
    }

    #[instrument(skip(self, context), fields(redirect_url = %context.redirect_url))]
    async fn fallback(&mut self, context: AuthContext) -> Result<bool, Error> {
        let current = self.current();
        let next = self.advance(current);

        if next == ActiveMessenger::Exhausted {
            tracing::warn!(state = ?current, "no messenger left to fall back to");
            return Ok(false);
        }

        tracing::warn!(state = ?current, next_state = ?next, "falling back to the next messenger");

        // A retry is a new attempt: give both messengers the fresh context (new CSRF state)
        // without resetting the selection.
        if let Err(e) = self.default.with_context(context.clone()).await {
            tracing::warn!(error = %e, "failed to refresh the default messenger's context");
        }
        self.other.with_context(context).await?;

        Ok(true)
    }

    fn notify_fallback(&self, reason: &str) {
        // Only the secondary messenger is ever a fallback target.
        self.other.notify_fallback(reason);
    }

    fn notify_result(&self, success: bool) {
        // The code came from whichever messenger is active, and only that one can show it.
        match self.current() {
            ActiveMessenger::Primary => self.default.notify_result(success),
            ActiveMessenger::Secondary => self.other.notify_result(success),
            ActiveMessenger::Exhausted => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use oauth2::CsrfToken;
    use std::path::PathBuf;
    use test_log::test;

    use crate::token::channel_messenger::{
        local_server::LocalServerMessenger, mock::MockMessenger, stdio_messenger::StdioMessenger,
    };

    use super::*;

    fn context(csrf: &str) -> AuthContext {
        AuthContext {
            auth_url: "https://127.0.0.1:8081/auth".parse().unwrap(),
            csrf: CsrfToken::new(csrf.to_string()),
            redirect_url: "https://127.0.0.1:8081".parse().unwrap(),
        }
    }

    fn compound() -> CompoundMessenger<MockMessenger, MockMessenger> {
        CompoundMessenger::new(MockMessenger::default(), MockMessenger::default())
    }

    #[test(tokio::test)]
    async fn test_send_falls_back_when_default_fails() {
        let mut messenger = compound();
        messenger.default.push_send(Some("cannot open a browser"));
        messenger.with_context(context("c1")).await.unwrap();

        messenger.send_auth_message().await.unwrap();

        assert_eq!(messenger.default.sends(), 1);
        assert_eq!(messenger.other.sends(), 1);
        assert_eq!(messenger.current(), ActiveMessenger::Secondary);
        assert_eq!(
            messenger.other.notices(),
            vec!["ChannelMessenger error: cannot open a browser".to_string()]
        );
    }

    #[test(tokio::test)]
    async fn test_receive_falls_back_when_default_fails() {
        let mut messenger = compound();
        messenger.default.push_receive(Err("callback was invalid"));
        messenger.other.push_receive(Ok("code"));
        messenger.with_context(context("c1")).await.unwrap();

        messenger.send_auth_message().await.unwrap();
        let code = messenger.receive_auth_message().await.unwrap();

        assert_eq!(code, "code");
        // The secondary messenger's instructions were shown exactly once, before its receive.
        assert_eq!(messenger.other.sends(), 1);
        assert_eq!(messenger.other.receives(), 1);
        assert_eq!(messenger.other.notices().len(), 1);
    }

    #[test(tokio::test)]
    async fn test_no_fallback_when_default_succeeds() {
        let mut messenger = compound();
        messenger.default.push_receive(Ok("code"));
        messenger.with_context(context("c1")).await.unwrap();

        messenger.send_auth_message().await.unwrap();
        assert_eq!(messenger.receive_auth_message().await.unwrap(), "code");

        assert_eq!(messenger.other.sends(), 0);
        assert_eq!(messenger.other.receives(), 0);
        assert!(messenger.other.notices().is_empty());
    }

    #[test(tokio::test)]
    async fn test_default_with_context_failure_uses_secondary() {
        let mut messenger = compound();
        messenger.default.fail_with_context = true;
        messenger.other.push_receive(Ok("code"));

        messenger.with_context(context("c1")).await.unwrap();
        messenger.send_auth_message().await.unwrap();
        let code = messenger.receive_auth_message().await.unwrap();

        assert_eq!(code, "code");
        assert_eq!(messenger.default.sends(), 0);
        assert_eq!(messenger.other.sends(), 1);
        assert_eq!(messenger.other.notices().len(), 1);
    }

    #[test(tokio::test)]
    async fn test_with_context_fails_only_if_every_messenger_fails() {
        let mut messenger = compound();
        messenger.default.fail_with_context = true;
        messenger.other.fail_with_context = true;

        assert!(messenger.with_context(context("c1")).await.is_err());
    }

    #[test(tokio::test)]
    async fn test_state_is_reset_for_every_attempt() {
        let mut messenger = compound();

        // Round 1: the default messenger fails, and the user mistypes in the secondary one.
        messenger.default.push_send(Some("cannot open a browser"));
        messenger.other.push_receive(Err("typo"));
        messenger.with_context(context("c1")).await.unwrap();
        messenger.send_auth_message().await.unwrap();
        assert!(messenger.receive_auth_message().await.is_err());
        assert_eq!(messenger.current(), ActiveMessenger::Exhausted);

        // Round 2 starts from scratch instead of staying exhausted forever.
        messenger.default.push_receive(Ok("code"));
        messenger.with_context(context("c2")).await.unwrap();
        assert_eq!(messenger.current(), ActiveMessenger::Primary);
        messenger.send_auth_message().await.unwrap();
        assert_eq!(messenger.receive_auth_message().await.unwrap(), "code");
        assert_eq!(messenger.default.sends(), 2);
    }

    #[test(tokio::test)]
    async fn test_send_reports_the_last_error_when_exhausted() {
        let mut messenger = compound();
        messenger.default.push_send(Some("first"));
        messenger.other.push_send(Some("second"));
        messenger.with_context(context("c1")).await.unwrap();

        let err = messenger.send_auth_message().await.unwrap_err();

        assert!(matches!(err, Error::ChannelMessenger(m) if m == "second"));
    }

    #[test(tokio::test)]
    async fn test_fallback_switches_once_with_a_fresh_context() {
        let mut messenger = compound();
        messenger.other.push_receive(Ok("code"));
        messenger.with_context(context("c1")).await.unwrap();

        assert!(messenger.fallback(context("c2")).await.unwrap());
        assert_eq!(messenger.current(), ActiveMessenger::Secondary);
        // Both messengers see the new CSRF state.
        assert_eq!(messenger.default.csrfs(), vec!["c1", "c2"]);
        assert_eq!(messenger.other.csrfs(), vec!["c1", "c2"]);

        messenger.send_auth_message().await.unwrap();
        assert_eq!(messenger.receive_auth_message().await.unwrap(), "code");
        assert_eq!(messenger.default.sends(), 0);

        // Nothing left to fall back to.
        assert!(!messenger.fallback(context("c3")).await.unwrap());
        assert_eq!(messenger.current(), ActiveMessenger::Exhausted);
    }

    #[test(tokio::test)]
    #[ignore = "Testing manually for compound verification. Should be --nocapture"]
    async fn test_compound_messenger() {
        let context = AuthContext {
            auth_url: "https://127.0.0.1:8081/?state=CSRF&code=code"
                .parse()
                .unwrap(),
            csrf: CsrfToken::new("CSRF".to_string()),
            redirect_url: "https://127.0.0.1:8081".parse().unwrap(),
        };

        let certs_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/certs");
        let mut messenger = CompoundMessenger::new(
            LocalServerMessenger::new(&certs_dir).await.unwrap(),
            StdioMessenger::new(),
        );

        messenger.with_context(context).await.unwrap();
        messenger.send_auth_message().await.unwrap();

        // If falling back to stdio, input: https://127.0.0.1:8081/?state=CSRF&code=code
        assert_eq!("code", messenger.receive_auth_message().await.unwrap());
    }
}
