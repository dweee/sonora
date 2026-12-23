//! Qobuz: browser sign-in, catalog and library over the
//! `api.json/0.2` Qobuz's own players use, and playback of a subscriber's catalog at the best
//! quality the plan holds, up to 24-bit FLAC at 192 kHz.
//!
//! A stream is one FLAC or MP3 file, decoded by Sonora's own engine, so the equalizer,
//! normalisation and the gapless join apply to Qobuz as to any other provider. Qobuz only
//! streams full tracks to an account whose plan includes them; anything else is reported as
//! such and never stands in for the track. Nothing of a stream is kept on disk.

mod api;
mod app;
mod auth;
mod browser;
mod client;
mod links;
mod playback;
mod wire;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context as _, Result, bail};
use async_trait::async_trait;
use music::features::{ArtistBios, IsrcLookup, PublicService, Qualities, ServiceIds};
use music::{
    Features, InputSource, MusicProvider, PromptSink, ProviderSession, Shape, SignIn,
    SignInFailure, SignInProblem,
};

use crate::api::{Api, Expired, WrongPassword};
use crate::auth::Credentials;
pub use client::QobuzClient;

/// The address the sign-in form names. Qobuz is one service, so the form asks only for the
/// account.
const SERVICE: &str = "https://www.qobuz.com";

/// Whether the app can open a browser window for the sign-in, which the app sets at start-up.
static BROWSER: AtomicBool = AtomicBool::new(false);

/// Tells Qobuz whether the app can show a browser window for a sign-in. Without one the form asks
/// for the email and password instead.
pub fn allow_browser_sign_in(allowed: bool) {
    BROWSER.store(allowed, Ordering::Relaxed);
}

/// Qobuz as the app sees it before an account is chosen: how to sign in, and the session a
/// sign-in or a stored one opens.
pub struct QobuzProvider;

impl QobuzProvider {
    pub fn new() -> Self {
        Self
    }

    /// A smaller copy of a Qobuz cover that still covers `edge` physical pixels, for the
    /// artwork cache. `None` for a url Qobuz's image server did not hand out.
    pub fn thumbnail_at(cover: &str, edge: u32) -> Option<String> {
        wire::thumbnail_at(cover, edge)
    }

    /// Opens the stored sign-in. When Qobuz refuses the token, the stored sign-in is forgotten
    /// and the refusal returned, so the listener is told once and the app stops trying it. A
    /// lost connection is an error the app can try again from.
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
            // The app keeps a session it only could not reach, and tries again once the
            // network answers, which is the right answer for Qobuz being down too.
            Err(error) if unreachable(&error) => {
                Err(error.context(SignInFailure(SignInProblem::Network)))
            }
            Err(error) => Err(error),
        }
    }

    /// Reads the web player's application pair, logs in and stores the token. Nothing is
    /// stored until all of it has worked, and the password is dropped once it has been sent.
    async fn sign_in_with(username: &str, password: &str) -> Result<ProviderSession> {
        let http = api::http()?;
        let app = match app::discover(&http, app::PLAYER).await {
            Ok(app) => app,
            Err(error) if unreachable(&error) => {
                return Err(error.context(SignInFailure(SignInProblem::Network)));
            }
            Err(error) => return Err(error.context("cannot start a qobuz sign-in")),
        };
        log::debug!("qobuz: starting direct sign-in");
        let (token, user) = match api::login(&http, api::BASE, &app, username, password).await {
            Ok(signed_in) => signed_in,
            Err(error) if error.is::<WrongPassword>() => {
                return Err(error.context(SignInFailure(SignInProblem::Password)));
            }
            Err(error) if unreachable(&error) => {
                return Err(error.context(SignInFailure(SignInProblem::Network)));
            }
            Err(error) => return Err(error),
        };
        let profile = wire::profile(&user).context("qobuz signed in without an account")?;
        let credentials = Credentials {
            app,
            token,
            user_id: profile.id.clone(),
        };
        auth::store(&credentials)?;
        log::debug!("qobuz: direct sign-in complete");
        let client = QobuzClient::new(Api::new(http, credentials, true), profile.clone());
        Ok(session(client, profile))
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

    /// The form names Qobuz's own address, so it asks for the email and password alone.
    fn sign_in_options(&self) -> Vec<SignIn> {
        if BROWSER.load(Ordering::Relaxed) {
            return vec![SignIn::Default];
        }
        vec![SignIn::Credentials {
            server: SERVICE.to_owned(),
            username: String::new(),
            password: String::new(),
            name: None,
        }]
    }

    fn stored(&self) -> bool {
        auth::load().is_some()
    }

    fn public_art(&self) -> bool {
        // covers live on static.qobuz.com, open to anyone with the url
        true
    }

    async fn restore(&self) -> Result<Option<ProviderSession>> {
        Self::restore_stored().await
    }

    async fn sign_in(
        &self,
        method: SignIn,
        _prompt: PromptSink,
        mut input: InputSource,
    ) -> Result<ProviderSession> {
        if matches!(method, SignIn::Default) {
            return tokio::select! {
                biased;
                () = closed(&mut input) => Err(SignInFailure(SignInProblem::Cancelled).into()),
                result = browser::sign_in() => result,
            };
        }
        let SignIn::Credentials {
            username, password, ..
        } = method
        else {
            bail!("qobuz signs in with an email and password");
        };
        if username.trim().is_empty() || password.is_empty() {
            return Err(SignInFailure(SignInProblem::Password))
                .context("the qobuz email or password is empty");
        }
        // The app cancels by closing `input`, which nothing is ever sent on.
        tokio::select! {
            biased;
            () = closed(&mut input) => Err(SignInFailure(SignInProblem::Cancelled))
                .context("the qobuz sign-in was cancelled"),
            signed_in = Self::sign_in_with(username.trim(), &password) => signed_in,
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
            .with::<dyn IsrcLookup>(api.clone())
            .fact(Qualities(client::QUALITIES))
            .fact(PublicService {
                domain: "qobuz.com",
                ids: ServiceIds::Page,
            }),
        api,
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
