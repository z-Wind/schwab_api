//! A composite messenger that falls back to a secondary messenger if the primary one fails.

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

        // Reset selection state whenever a new authorization context is configured.
        self.select
            .store(ActiveMessenger::Primary as u8, Ordering::Release);

        self.default
            .with_context(context.clone())
            .await
            .inspect_err(|e| {
                tracing::error!(error = %e, "failed to configure default messenger");
            })?;

        self.other.with_context(context).await.inspect_err(|e| {
            tracing::error!(error = %e, "failed to configure secondary messenger");
        })?;

        tracing::info!("compound messenger configured successfully");
        Ok(())
    }

    #[instrument(skip(self))]
    async fn send_auth_message(&self) -> Result<(), Error> {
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
                    return Err(Error::ChannelMessenger(
                        "No messengers available to send".to_string(),
                    ));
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

                        // Trigger the secondary messenger's prompt before looping into Secondary.
                        self.other.send_auth_message().await?;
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
}

#[cfg(test)]
mod tests {
    use oauth2::CsrfToken;
    use std::path::PathBuf;
    use test_log::test;

    use crate::token::channel_messenger::{
        local_server::LocalServerMessenger, stdio_messenger::StdioMessenger,
    };

    use super::*;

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
