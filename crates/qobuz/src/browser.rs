//! Interactive sign-in through the web player's authorization page.

use anyhow::{Context as _, Result};
use base64::Engine as _;
use music::{ProviderSession, SignInFailure, SignInProblem, challenge};

use crate::{QobuzClient, api, app, auth, session};

/// On the player's own return page, take the one-time code out of the URL before
/// the player tries to redeem it too. The isolated window closes on the next poll.
const CALLBACK: &str = r#"
(() => {
    if (window.top !== window || location.origin !== 'https://play.qobuz.com') return;
    const url = new URL(location.href);
    const code = url.searchParams.get('code_autorisation');
    if (!code) return;
    url.searchParams.delete('code_autorisation');
    history.replaceState(null, '', url.href);
    document.cookie = '__Host-sonora-code=' + btoa(code) + '; Secure; Path=/; SameSite=Strict; Max-Age=30';
})();
"#;

/// Only the browser sees the password. Verify the returned account before saving it.
pub(super) async fn sign_in() -> Result<ProviderSession> {
    log::debug!("qobuz: starting browser sign-in");
    let (app, key) = app::browser_app(&music::tls::client()).await?;
    let header = challenge::pass(authorize())
        .await
        .ok_or(SignInFailure(SignInProblem::Cancelled))?;
    let code = header
        .split(';')
        .find_map(|part| part.trim().strip_prefix("__Host-sonora-code="))
        .context("missing qobuz authorization code")?;
    let code = String::from_utf8(base64::engine::general_purpose::STANDARD.decode(code)?)?;
    let http = api::http()?;
    log::debug!("qobuz: exchanging browser authorization code");
    let credentials = api::exchange(&http, api::BASE, app, &code, &key).await?;
    let client = QobuzClient::new(
        api::Api::new(http, credentials.clone(), true),
        music::UserProfile::default(),
    );
    log::debug!("qobuz: verifying browser account");
    let profile = client.connect().await?;
    anyhow::ensure!(
        profile.id == credentials.user_id,
        "qobuz returned a different account"
    );
    auth::store(&credentials)?;
    log::debug!("qobuz: browser sign-in complete");
    Ok(session(client, profile))
}

/// WebKit constructs the cookie URL from a bare host, even when the login page has a path.
fn authorize() -> challenge::Challenge {
    challenge::Challenge {
        url: format!("{}/login", app::PLAYER),
        landing: "play.qobuz.com".into(),
        domain: "play.qobuz.com".into(),
        proof: "__Host-sonora-code".into(),
        script: Some(CALLBACK.into()),
        agent: None,
        provider: "Qobuz",
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn webkit_polls_the_player_origin_for_the_host_only_callback() {
        let target = super::authorize();
        let page = reqwest::Url::parse(&target.url).unwrap();
        assert_eq!(
            format!("https://{}/", target.landing),
            page.join("/").unwrap().as_str()
        );
        assert_eq!(target.domain, target.landing);
    }
}
