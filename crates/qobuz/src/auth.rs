//! The Qobuz sign-in kept between launches: the account's token and the web player's
//! application id and signing key it was issued under. The password typed at sign-in is hashed
//! for the one login request and never kept.

use std::fmt;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};

use anyhow::{Context as _, Result};
use music::credentials;
use serde::{Deserialize, Serialize};

/// The application a token was issued to and the key that signs its stream requests. Qobuz
/// hands every client one, and Sonora reads the web player's out of its public bundle.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct App {
    pub id: String,
    pub secret: String,
}

/// What a sign-in leaves on disk. It carries no `Debug`, so neither the token nor the signing
/// key can reach a log by way of a `{:?}`.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Credentials {
    pub app: App,
    pub token: String,
    pub user_id: String,
}

impl fmt::Debug for App {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("App")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl Credentials {
    /// Whether every part a session needs is there, so a file cut short or edited by hand
    /// reads as no sign-in rather than as one that fails on its first request.
    fn complete(&self) -> bool {
        [&self.app.id, &self.app.secret, &self.token, &self.user_id]
            .iter()
            .all(|part| !part.trim().is_empty())
    }
}

fn path() -> PathBuf {
    credentials::dir("qobuz").join(credentials::FILE)
}

pub(crate) fn load() -> Option<Credentials> {
    let _file = lock();
    read_file()
}

pub(crate) fn store(credentials: &Credentials) -> Result<()> {
    let _file = lock();
    write_file(credentials)
}

pub(crate) fn forget() {
    let _file = lock();
    credentials::remove(&path());
}

/// Writes `credentials` over the stored sign-in only while that is still the one holding
/// `token`, so a session that was signed out of or replaced writes nothing back. The check and
/// the write happen under one lock, so a sign-out or sign-in cannot land between them.
pub(crate) fn replace(token: &str, credentials: &Credentials) -> Result<()> {
    let _file = lock();
    match read_file().is_some_and(|stored| stored.token == token) {
        true => write_file(credentials),
        false => Ok(()),
    }
}

/// Forgets the stored sign-in only while it is still the one holding `token`, so a late
/// refusal of an old token never removes a sign-in made since.
pub(crate) fn forget_if(token: &str) {
    let _file = lock();
    if read_file().is_some_and(|stored| stored.token == token) {
        credentials::remove(&path());
    }
}

/// Every read and write of the file goes through this, so the check-then-write of [`replace`]
/// and [`forget_if`] is one step for every other caller.
fn lock() -> MutexGuard<'static, ()> {
    static FILE: Mutex<()> = Mutex::new(());
    FILE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn read_file() -> Option<Credentials> {
    read(&std::fs::read(path()).ok()?)
}

fn write_file(credentials: &Credentials) -> Result<()> {
    let bytes =
        serde_json::to_vec_pretty(credentials).context("cannot serialize qobuz credentials")?;
    credentials::write(&path(), &bytes).context("cannot store qobuz credentials")
}

/// Reads stored credentials, refusing a file that lacks any part of them.
fn read(bytes: &[u8]) -> Option<Credentials> {
    let credentials: Credentials = serde_json::from_slice(bytes).ok()?;
    credentials.complete().then_some(credentials)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_incomplete_file_is_no_sign_in() {
        let whole = br#"{"app":{"id":"1","secret":"s"},"token":"t","user_id":"7"}"#;
        assert!(read(whole).is_some());
        let blank = br#"{"app":{"id":"1","secret":""},"token":"t","user_id":"7"}"#;
        assert!(read(blank).is_none());
        assert!(read(br#"{"token":"t"}"#).is_none());
    }

    #[test]
    fn nothing_secret_is_printed() {
        let app = App {
            id: "123".into(),
            secret: "very-secret".into(),
        };
        let shown = format!("{app:?}");
        assert!(shown.contains("123"));
        assert!(!shown.contains("very-secret"));
    }
}
