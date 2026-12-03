pub mod compound_messenger;
pub mod local_server;
pub mod stdio_messenger;

use oauth2::CsrfToken;
use url::Url;

pub use compound_messenger::CompoundMessenger;
pub use local_server::LocalServerMessenger;
pub use stdio_messenger::StdioMessenger;

use crate::Error;

/// Everything a messenger needs for one authorization attempt.
///
/// A new context (with a new CSRF `state`) is generated for **every** attempt.
#[derive(Debug, Clone)]
pub struct AuthContext {
    pub auth_url: Url,
    pub csrf: CsrfToken,
    pub redirect_url: Url,
}

/// A trait for sending and receiving messages through a channel.
///
/// Implementors of this trait provide a way to send messages to a recipient
/// and receive responses.
pub trait ChannelMessenger: Sync + Send {
    /// Installs a fresh [`AuthContext`]. Called at the start of every authorization attempt.
    fn with_context(
        &mut self,
        context: AuthContext,
    ) -> impl std::future::Future<Output = Result<(), Error>> + Send;

    /// Transmits a message through the `tx` channel.
    ///
    /// # Arguments
    ///
    /// * `message`: The message to be sent.
    fn send_auth_message(&self) -> impl std::future::Future<Output = Result<(), Error>> + Send;

    /// Receives a message from the `rx` channel.
    ///
    /// # Returns
    ///
    /// The received message as a `String`.
    fn receive_auth_message(
        &self,
    ) -> impl std::future::Future<Output = Result<String, Error>> + Send;

    /// Called when the authorization code obtained through the current channel was
    /// rejected by the authorization server.
    ///
    /// Implementations that can retry through another channel should switch to it,
    /// install `context` (a fresh context with a new CSRF `state`) and return `Ok(true)`.
    /// The default implementation has nothing to fall back to and returns `Ok(false)`.
    fn fallback(
        &mut self,
        context: AuthContext,
    ) -> impl std::future::Future<Output = Result<bool, Error>> + Send {
        let _ = context;
        async { Ok(false) }
    }

    /// Tells a messenger why it is being used as a fallback, so it can show the reason
    /// to the user. The default implementation ignores it.
    fn notify_fallback(&self, reason: &str) {
        let _ = reason;
    }

    /// Tells a messenger how the authorization code it delivered turned out: `true` if it was
    /// exchanged for a token, `false` if the exchange failed.
    ///
    /// A messenger that talks to the user through a browser can use this to show the real
    /// outcome instead of guessing. Called once per delivered code. The default
    /// implementation ignores it.
    fn notify_result(&self, success: bool) {
        let _ = success;
    }
}

#[cfg(test)]
pub(crate) mod mock {
    //! A scriptable messenger shared by the unit tests.

    use std::collections::VecDeque;
    use std::sync::Mutex;

    use super::{AuthContext, ChannelMessenger};
    use crate::Error;

    #[derive(Debug, Default)]
    pub(crate) struct MockMessenger {
        pub(crate) fail_with_context: bool,
        /// `None` => `Ok(())`, `Some(msg)` => `Err`. Empty queue => `Ok(())`.
        pub(crate) send_script: Mutex<VecDeque<Option<String>>>,
        /// Empty queue => `Err("script exhausted")`.
        pub(crate) receive_script: Mutex<VecDeque<Result<String, String>>>,
        pub(crate) csrfs: Mutex<Vec<String>>,
        pub(crate) sends: Mutex<usize>,
        pub(crate) receives: Mutex<usize>,
        pub(crate) notices: Mutex<Vec<String>>,
        pub(crate) results: Mutex<Vec<bool>>,
    }

    impl MockMessenger {
        pub(crate) fn push_send(&self, r: Option<&str>) {
            self.send_script
                .lock()
                .unwrap()
                .push_back(r.map(str::to_owned));
        }

        pub(crate) fn push_receive(&self, r: Result<&str, &str>) {
            self.receive_script
                .lock()
                .unwrap()
                .push_back(r.map(str::to_owned).map_err(str::to_owned));
        }

        pub(crate) fn csrfs(&self) -> Vec<String> {
            self.csrfs.lock().unwrap().clone()
        }

        pub(crate) fn sends(&self) -> usize {
            *self.sends.lock().unwrap()
        }

        pub(crate) fn receives(&self) -> usize {
            *self.receives.lock().unwrap()
        }

        pub(crate) fn notices(&self) -> Vec<String> {
            self.notices.lock().unwrap().clone()
        }

        pub(crate) fn results(&self) -> Vec<bool> {
            self.results.lock().unwrap().clone()
        }
    }

    impl ChannelMessenger for MockMessenger {
        async fn with_context(&mut self, context: AuthContext) -> Result<(), Error> {
            if self.fail_with_context {
                return Err(Error::ChannelMessenger("mock with_context failure".into()));
            }
            self.csrfs
                .lock()
                .unwrap()
                .push(context.csrf.secret().clone());
            Ok(())
        }

        async fn send_auth_message(&self) -> Result<(), Error> {
            *self.sends.lock().unwrap() += 1;
            match self.send_script.lock().unwrap().pop_front().flatten() {
                None => Ok(()),
                Some(msg) => Err(Error::ChannelMessenger(msg)),
            }
        }

        async fn receive_auth_message(&self) -> Result<String, Error> {
            *self.receives.lock().unwrap() += 1;
            match self.receive_script.lock().unwrap().pop_front() {
                Some(Ok(code)) => Ok(code),
                Some(Err(msg)) => Err(Error::ChannelMessenger(msg)),
                None => Err(Error::ChannelMessenger("script exhausted".into())),
            }
        }

        fn notify_fallback(&self, reason: &str) {
            self.notices.lock().unwrap().push(reason.to_owned());
        }

        fn notify_result(&self, success: bool) {
            self.results.lock().unwrap().push(success);
        }
    }
}
