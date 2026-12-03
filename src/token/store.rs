//! The token as it is stored on disk.

use chrono::{DateTime, TimeDelta, Utc};
use oauth2::{TokenResponse, basic::BasicTokenResponse};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use tracing::instrument;

use crate::error::Error;

const ACCESS_TOKEN_LIFETIME: TimeDelta = TimeDelta::minutes(25); // 25 Minutes instead of 30 min
const REFRESH_TOKEN_LIFETIME: TimeDelta = TimeDelta::days(6); // 6 days instead of 7 days

#[derive(Serialize, Deserialize, Debug, Default)]
pub(crate) struct Token {
    pub(crate) refresh: String,
    pub(crate) refresh_expires_in: DateTime<Utc>,
    pub(crate) access: String,
    pub(crate) access_expires_in: DateTime<Utc>,
    #[serde(rename = "type")]
    pub(crate) type_: String,
}

impl Token {
    /// The token a successful login produced.
    pub(crate) fn from_login(response: &BasicTokenResponse) -> Result<Self, Error> {
        let refresh = response.refresh_token().ok_or_else(|| {
            tracing::error!("missing refresh_token in API response");
            Error::Token("No refresh token received".into())
        })?;

        Ok(Self {
            refresh: refresh.secret().clone(),
            refresh_expires_in: Self::expiry(REFRESH_TOKEN_LIFETIME)?,
            access: response.access_token().secret().clone(),
            access_expires_in: Self::expiry(ACCESS_TOKEN_LIFETIME)?,
            type_: response.token_type().as_ref().to_string(),
        })
    }

    /// Takes the new access token of a refresh. The refresh token stays as it is.
    pub(crate) fn update_access(&mut self, response: &BasicTokenResponse) -> Result<(), Error> {
        self.access.clone_from(response.access_token().secret());
        self.access_expires_in = Self::expiry(ACCESS_TOKEN_LIFETIME)?;
        Ok(())
    }

    fn expiry(lifetime: TimeDelta) -> Result<DateTime<Utc>, Error> {
        Utc::now().checked_add_signed(lifetime).ok_or_else(|| {
            tracing::error!("failed to calculate token expiration");
            Error::Token("Expiration calculation overflow".into())
        })
    }

    #[instrument(fields(path = %path.display()))]
    pub(crate) fn load(path: &Path) -> std::io::Result<Token> {
        tracing::debug!("loading token from file");

        let mut file = File::open(path).inspect_err(|e| {
            tracing::error!(error = %e, "failed to open token file");
        })?;

        let mut contents = String::new();
        file.read_to_string(&mut contents).inspect_err(|e| {
            tracing::error!(error = %e, "failed to read token file contents");
        })?;

        let token: Token = serde_json::from_str(&contents).inspect_err(|e| {
            tracing::error!(error = %e, "failed to deserialize token JSON");
        })?;

        tracing::info!("token loaded successfully from file");
        Ok(token)
    }

    /// Writes the token atomically and readable by the owner only.
    ///
    /// The token is written to a temporary file next to the target, which is then renamed over
    /// it, so a crash or a concurrent reader never sees a truncated file. The file holds a
    /// refresh token, so on Unix it is created with mode `0600`.
    #[instrument(skip(self), fields(path = %path.display()))]
    pub(crate) fn save(&self, path: &Path) -> std::io::Result<()> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);

        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).inspect_err(|e| {
                tracing::error!(directory = %dir.display(), error = %e, "Failed to create token directory");
            })?;
        }

        let json = serde_json::to_string_pretty(self).inspect_err(|e| {
            tracing::error!(error = %e, "Failed to serialize token to JSON");
        })?;

        // Keep a symlinked token file a symlink: write to what it points to.
        let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let mut tmp_name = target
            .file_name()
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "token path has no file name",
                )
            })?
            .to_os_string();
        tmp_name.push(format!(
            ".{}.{}.tmp",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let tmp_path = target.with_file_name(tmp_name);

        let write = || -> std::io::Result<()> {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }

            let mut file = options.open(&tmp_path)?;
            file.write_all(json.as_bytes())?;
            file.sync_all()?;
            drop(file);

            std::fs::rename(&tmp_path, &target)
        };

        write().inspect_err(|e| {
            tracing::error!(error = %e, "Failed to write token file");
            let _ = std::fs::remove_file(&tmp_path);
        })?;

        tracing::trace!("Token saved successfully");

        Ok(())
    }

    pub(crate) fn is_refresh_valid(&self) -> bool {
        chrono::Utc::now() < self.refresh_expires_in
    }

    pub(crate) fn is_access_valid(&self) -> bool {
        chrono::Utc::now() < self.access_expires_in
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use test_log::test;

    use super::*;

    #[test]
    fn test_save_token() {
        // Never write to the tracked fixture: `save` truncates the file first, so a
        // concurrently running `test_load_token` could read it while it is empty.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("token.json");

        let token = Token::default();
        Token::save(&token, &path).unwrap();

        let loaded = Token::load(&path).unwrap();
        assert_eq!(
            serde_json::to_value(&loaded).unwrap(),
            serde_json::to_value(&token).unwrap()
        );
    }

    #[test]
    fn test_load_token() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("schwab")
            .join("token")
            .join("normal.json");

        let token = Token::load(&path).unwrap();

        tracing::debug!(?token, "Token loaded successfully");
    }

    #[test]
    fn test_token_expire_in() {
        let token = Token {
            refresh_expires_in: chrono::Utc::now()
                .checked_sub_days(chrono::Days::new(1))
                .unwrap(),
            access_expires_in: chrono::Utc::now()
                .checked_sub_days(chrono::Days::new(1))
                .unwrap(),
            ..Default::default()
        };

        assert!(!token.is_refresh_valid());
        assert!(!token.is_access_valid());

        let token = Token {
            refresh_expires_in: chrono::Utc::now()
                .checked_add_days(chrono::Days::new(1))
                .unwrap(),
            access_expires_in: chrono::Utc::now()
                .checked_add_days(chrono::Days::new(1))
                .unwrap(),
            ..Default::default()
        };

        assert!(token.is_refresh_valid());
        assert!(token.is_access_valid());
    }

    #[test]
    fn test_readers_never_see_a_partial_token_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token.json");
        Token::default().save(&path).unwrap();

        let writer_path = path.clone();
        let writer = std::thread::spawn(move || {
            for _ in 0..300 {
                Token::default().save(&writer_path).unwrap();
            }
        });

        for _ in 0..300 {
            Token::load(&path).expect("a reader must never see a truncated token file");
        }
        writer.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn test_saved_token_is_private_and_leaves_no_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token.json");

        // A pre-existing, too permissive file must not keep its permissions.
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        Token::default().save(&path).unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(Token::load(&path).is_ok());

        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("token.json")]);
    }

    #[cfg(unix)]
    #[test]
    fn test_save_writes_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.json");
        let link = dir.path().join("link.json");
        std::fs::write(&real, "old").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        Token::default().save(&link).unwrap();

        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the symlink must be kept"
        );
        assert!(Token::load(&real).is_ok(), "the target must be updated");
    }
}
