//! Qobuz: sign-in on Qobuz's own page in the listener's browser, catalog and library over the
//! `api.json/0.2` Qobuz's own players use, and playback of a subscriber's catalog at the best
//! quality the plan holds, up to 24-bit FLAC at 192 kHz.
//!
//! A stream is one FLAC or MP3 file, decoded by Sonora's own engine, so the equalizer,
//! normalisation and the gapless join apply to Qobuz as to any other provider. Qobuz only
//! streams full tracks to an account whose plan includes them; anything else is reported as
//! such and never stands in for the track. Played tracks are kept and can be downloaded, sealed in
//! [`music::vault`].

mod api;
mod app;
mod auth;
mod browser;
mod client;
mod discover;
mod links;
mod playback;
mod wire;

use std::sync::Arc;

use anyhow::{Context as _, Result, ensure};
use async_trait::async_trait;
use music::features::{
    ArtistBios, CollectionRadio, Downloads, EditorsPicks, IsrcLookup, Keeps, NewReleases,
    PlaylistOrder, PlaylistVisibility, PublicService, Qualities, Radio, ServiceIds, ShelfPages,
};
use music::{
    Features, InputSource, MusicProvider, PlaybackFactory, PromptSink, ProviderSession, Shape,
    SignIn, SignInFailure, SignInProblem, SignInPrompt,
};

use crate::api::{Api, Expired};
use crate::auth::{App, Credentials};
use crate::browser::Callback;
use crate::client::QobuzClient;

/// Qobuz as the app sees it before an account is chosen: how to sign in, and the session a
/// sign-in or a stored one opens.
pub struct QobuzProvider {
    /// What the browser says once a sign-in has gone through.
    browser_confirmation: fn() -> String,
}

impl QobuzProvider {
    pub fn new() -> Self {
        Self {
            browser_confirmation: String::new,
        }
    }

    /// Sets the message the browser shows once a sign-in has gone through.
    pub fn with_browser_confirmation(mut self, message: fn() -> String) -> Self {
        self.browser_confirmation = message;
        self
    }

    /// A smaller copy of a Qobuz cover that still covers `edge` physical pixels, for the
    /// artwork cache. `None` for a url Qobuz's image server did not hand out.
    pub fn thumbnail_at(cover: &str, edge: u32) -> Option<String> {
        wire::thumbnail_at(cover, edge)
    }

    /// Opens the stored sign-in. When Qobuz refuses the token, the stored sign-in is forgotten
    /// and the refusal returned, so the listener is told once and the app stops trying it. Any
    /// other failure keeps it, and the app tries again once the network answers.
    async fn restore_stored() -> Result<Option<ProviderSession>> {
        let Some(stored) = auth::load() else {
            return Ok(None);
        };
        let token = stored.token.clone();
        let client = QobuzClient::new(
            Api::new(api::http()?, stored, true),
            music::UserProfile::default(),
        );
        match client.connect().await {
            Ok(profile) => Ok(Some(session(client, profile))),
            Err(error) if error.is::<Expired>() => {
                log::warn!("qobuz: the stored sign-in is no longer usable: {error:#}");
                auth::forget_if(&token);
                Err(error.context(SignInFailure(SignInProblem::Credentials)))
            }
            Err(error) => Err(explained(error)),
        }
    }

    /// Opens Qobuz's sign-in page, waits for the browser to come back with a code and trades it
    /// for a session. The browser is told how that went with `message`.
    async fn sign_in_with(prompt: &PromptSink, message: String) -> Result<ProviderSession> {
        let (app, key) = app::for_sign_in(&music::tls::client(), app::PLAYER)
            .await
            .context("cannot start a qobuz sign-in")?;
        let callback = Callback::listen().await?;
        let page = callback.page(&app.id)?;
        prompt(SignInPrompt::Url(page.clone()));
        open::that_in_background(page);
        let visitor = callback
            .visitor()
            .await
            .context(SignInFailure(SignInProblem::Cancelled))?;
        log::debug!("qobuz: the browser came back with a code");
        let signed_in = redeem(api::BASE, app, &visitor.code, &key, auth::store).await;
        // A finished sign-in is already stored, so it must not wait on the browser, where it
        // could still be cancelled.
        let message = signed_in.is_ok().then_some(message);
        tokio::spawn(async move { visitor.answer(message.as_deref()).await });
        signed_in
    }
}

impl Default for QobuzProvider {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl MusicProvider for QobuzProvider {
    fn name(&self) -> &'static str {
        "Qobuz"
    }

    fn slug(&self) -> &'static str {
        "qobuz"
    }

    fn link(&self, link: &str) -> Option<music::link::Linked> {
        links::read(link)
    }

    fn reach(&self) -> Option<String> {
        Some("www.qobuz.com".to_owned())
    }

    fn sign_in_options(&self) -> Vec<SignIn> {
        vec![SignIn::Default]
    }

    fn stored(&self) -> bool {
        auth::load().is_some()
    }

    fn public_art(&self) -> bool {
        // covers live on static.qobuz.com, open to anyone with the url
        true
    }

    fn offline_playback(&self) -> Option<Arc<dyn PlaybackFactory>> {
        let stored = auth::load()?;
        let http = api::http()
            .inspect_err(|error| log::warn!("qobuz: cannot build an offline client: {error:#}"))
            .ok()?;
        let api = Api::new(http, stored, true);
        Some(playback::factory(QobuzClient::new(
            api,
            music::UserProfile::default(),
        )))
    }

    async fn restore(&self) -> Result<Option<ProviderSession>> {
        Self::restore_stored().await
    }

    async fn sign_in(
        &self,
        method: SignIn,
        prompt: PromptSink,
        mut input: InputSource,
    ) -> Result<ProviderSession> {
        match method {
            SignIn::Default => {
                let message = (self.browser_confirmation)();
                // The app cancels by closing `input`, which nothing is ever sent on.
                tokio::select! {
                    biased;
                    () = closed(&mut input) => Err(SignInFailure(SignInProblem::Cancelled))
                        .context("the qobuz sign-in was cancelled"),
                    signed_in = Self::sign_in_with(&prompt, message) => signed_in.map_err(explained),
                }
            }
            SignIn::Secret | SignIn::Anonymous | SignIn::Path(_) | SignIn::Credentials { .. } => {
                Err(anyhow::anyhow!("qobuz only signs in through the browser"))
            }
        }
    }

    fn sign_out(&self) {
        auth::forget();
    }
}

fn session(client: QobuzClient, profile: music::UserProfile) -> ProviderSession {
    let api = Arc::new(client.clone());
    ProviderSession {
        profile,
        playback: playback::factory(client),
        shape: Shape::Saved,
        authenticated: true,
        features: Features::default()
            .fact(ArtistBios)
            .with::<dyn Radio>(api.clone())
            .with::<dyn CollectionRadio>(api.clone())
            .with::<dyn NewReleases>(api.clone())
            .with::<dyn EditorsPicks>(api.clone())
            .with::<dyn ShelfPages>(api.clone())
            .with::<dyn IsrcLookup>(api.clone())
            .with::<dyn PlaylistOrder>(api.clone())
            .with::<dyn PlaylistVisibility>(api.clone())
            .fact(Keeps)
            .fact(Downloads)
            .fact(Qualities(client::QUALITIES))
            .fact(PublicService {
                domain: "qobuz.com",
                ids: ServiceIds::Page,
            }),
        api,
    }
}

/// Trades `code` for a session and hands the sign-in to `keep` once Qobuz has confirmed whose it
/// is, so nothing is stored of one that failed or was cancelled on the way.
async fn redeem(
    base: &str,
    app: App,
    code: &str,
    key: &str,
    keep: impl FnOnce(&Credentials) -> Result<()>,
) -> Result<ProviderSession> {
    let http = api::http()?;
    let credentials = api::exchange(&http, base, app, code, key)
        .await
        .map_err(|error| match unreachable(&error) {
            true => error,
            // a code Qobuz does not take has run out or was never approved
            false => error.context(SignInFailure(SignInProblem::Cancelled)),
        })?;
    let client = QobuzClient::new(
        Api::at(base, http, credentials.clone(), true),
        music::UserProfile::default(),
    );
    let profile = client.connect().await?;
    ensure!(
        profile.id == credentials.user_id,
        "qobuz signed in one account and answered for another"
    );
    // the application pair may have been read again on the way
    keep(&client.credentials())?;
    Ok(session(client, profile))
}

/// Marks a failure that is Qobuz out of reach, which the app has words of its own for.
fn explained(error: anyhow::Error) -> anyhow::Error {
    match unreachable(&error) {
        true => error.context(SignInFailure(SignInProblem::Network)),
        false => error,
    }
}

/// Whether a failure is Qobuz out of reach or down, rather than anything it refused.
fn unreachable(error: &anyhow::Error) -> bool {
    error.is::<api::Down>() || music::trouble::offline(&format!("{error:#}"))
}

/// Waits until the app closes the sign-in's input, which is how it says the listener cancelled.
async fn closed(input: &mut InputSource) {
    while input.recv().await.is_some() {}
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::api::tests::{Server, credentials, crypto};

    /// Redeems a code against `server` and answers whether that worked and what was stored.
    async fn redeemed(server: &Server) -> (Result<ProviderSession>, Option<Credentials>) {
        crypto();
        let mut kept = None;
        let app = credentials().app;
        let signed_in = redeem(&server.base, app, "code", "key", |credentials| {
            kept = Some(credentials.clone());
            Ok(())
        })
        .await;
        (signed_in, kept)
    }

    #[tokio::test]
    async fn a_confirmed_account_is_stored() {
        let server = Server::start(vec![
            (200, json!({"user_id": 57, "token": "session"})),
            (200, json!({"id": 57, "display_name": "Me"})),
        ]);
        let (signed_in, kept) = redeemed(&server).await;
        assert_eq!(signed_in.unwrap().profile.display_name, "Me");
        assert_eq!(kept.unwrap().token, "session");
    }

    #[tokio::test]
    async fn an_account_other_than_the_one_signed_in_stores_nothing() {
        let server = Server::start(vec![
            (200, json!({"user_id": 57, "token": "session"})),
            (200, json!({"id": 58, "display_name": "Someone else"})),
        ]);
        let (signed_in, kept) = redeemed(&server).await;
        assert!(signed_in.is_err());
        assert!(kept.is_none());
    }

    #[tokio::test]
    async fn a_refused_code_stores_nothing() {
        let server = Server::start(vec![(400, json!({"status": "error", "code": 400}))]);
        let (signed_in, kept) = redeemed(&server).await;
        let error = explained(signed_in.err().unwrap());
        assert_eq!(
            error
                .downcast_ref::<SignInFailure>()
                .map(|failure| failure.0),
            Some(SignInProblem::Cancelled)
        );
        assert!(kept.is_none());
    }

    /// Cancelling drops the sign-in wherever it is, here while Qobuz still has to answer.
    #[tokio::test]
    async fn a_cancelled_sign_in_stores_nothing() {
        crypto();
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/", silent.local_addr().unwrap());
        let mut kept = false;
        let signing_in = redeem(&base, credentials().app, "code", "key", |_| {
            kept = true;
            Ok(())
        });
        let cancelled = tokio::time::timeout(std::time::Duration::from_millis(50), signing_in);
        assert!(cancelled.await.is_err());
        assert!(!kept);
    }

    #[test]
    fn qobuz_being_down_is_told_apart_from_a_refusal() {
        let problem = |error| {
            explained(error)
                .downcast_ref::<SignInFailure>()
                .map(|failure| failure.0)
        };
        assert_eq!(
            problem(anyhow::anyhow!(api::Down)),
            Some(SignInProblem::Network)
        );
        assert_eq!(problem(anyhow::anyhow!("no application id")), None);
    }
}
