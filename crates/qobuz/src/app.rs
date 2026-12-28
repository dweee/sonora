//! The application id and signing key Qobuz's own web player runs with, read out of the
//! player's public script. Qobuz signs every stream request with a key tied to the client
//! asking, and offers third-party players no key of their own, so Sonora asks as the web player.
//!
//! Nothing here is stored in the source: the pair is read again whenever Qobuz stops accepting
//! the one a session holds.

use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use base64::Engine as _;

use crate::api::LARGEST_BODY;
use crate::auth::App;

/// The web player, whose sign-in page names the script the pair is read from.
pub(crate) const PLAYER: &str = "https://play.qobuz.com";

/// How long the player's page or script may take to arrive before the read is given up on.
const TIMEOUT: Duration = Duration::from_secs(20);

/// How many trailing characters of the joined seed are padding rather than key.
const PADDING: usize = 44;

/// Fetches the current application id and signing key of the web player at `player`. `http`
/// carries no credentials, since the player is public.
pub(crate) async fn discover(http: &reqwest::Client, player: &str) -> Result<App> {
    let player = player.trim_end_matches('/');
    read_bundle(&bundle(http, player).await?)
}

/// The pair with the key the player redeems its sign-in's one-time code with, all read from one
/// release of the script. That key is only needed while signing in, so it is never stored.
pub(crate) async fn for_sign_in(http: &reqwest::Client, player: &str) -> Result<(App, String)> {
    let bundle = bundle(http, player.trim_end_matches('/')).await?;
    let key = callback_key(&bundle).context("no callback key in the qobuz web player")?;
    Ok((read_bundle(&bundle)?, key.to_owned()))
}

/// The player's whole script, found through its sign-in page.
async fn bundle(http: &reqwest::Client, player: &str) -> Result<String> {
    let page = fetch(http, &format!("{player}/login"))
        .await
        .context("cannot load the qobuz web player")?;
    let script = script_path(&page).context("the qobuz web player names no script")?;
    fetch(http, &format!("{player}{script}"))
        .await
        .context("cannot load the qobuz web player's script")
}

async fn fetch(http: &reqwest::Client, url: &str) -> Result<String> {
    let mut response = http
        .get(url)
        .timeout(TIMEOUT)
        .send()
        .await
        .map_err(reqwest::Error::without_url)?
        .error_for_status()
        .map_err(reqwest::Error::without_url)?;
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        if body.len() + chunk.len() > LARGEST_BODY {
            bail!("the qobuz web player response is too large");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// The path of the player's main script, `/resources/<version>/bundle.js`, out of its page.
fn script_path(page: &str) -> Option<&str> {
    page.match_indices("/resources/").find_map(|(at, _)| {
        let rest = &page[at..];
        let end = rest.find(['"', '\''])?;
        let path = &rest[..end];
        path.ends_with("/bundle.js").then_some(path)
    })
}

/// The key the player passes to its own sign-in callback.
fn callback_key(bundle: &str) -> Option<&str> {
    between(bundle, ".authenticate({privateKey:\"", "\"").filter(|key| !key.is_empty())
}

/// The application id of the production configuration and the signing key the player builds
/// at start-up from a seed and the time zone table it names. Anything that does not read as a
/// numeric id and a 32 character hex key is refused, since a changed script would otherwise
/// hand back a pair that only fails later.
fn read_bundle(bundle: &str) -> Result<App> {
    let production = after(bundle, "production:{api:{").context("no production configuration")?;
    let id = between(production, "appId:\"", "\"")
        .filter(|id| (6..=12).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit()))
        .context("no application id in the production configuration")?;
    let start = after(bundle, ".initialization=function(){").context("no initialization")?;
    let start = start.split('}').next().unwrap_or_default();
    let call = start
        .rsplit_once("initialSeed(\"")
        .context("no seed in the initialization")?
        .1;
    let seed = call.split('"').next().unwrap_or_default();
    let zone = between(call, "window.utimezone.", ")").context("the seed names no zone")?;
    let (info, extras) = zone_parts(bundle, zone).context("the seed's zone is not in the table")?;
    let joined = format!("{seed}{info}{extras}");
    let encoded = joined
        .get(..joined.len().saturating_sub(PADDING))
        .filter(|encoded| !encoded.is_empty())
        .context("the seed is too short")?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .context("the seed is not base64")?;
    let secret = String::from_utf8(decoded).context("the key is not text")?;
    if secret.len() != 32 || !secret.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("the key the seed makes does not look like one");
    }
    Ok(App {
        id: id.to_owned(),
        secret,
    })
}

/// The `info` and `extras` of the time zone entry `zone` names. The table is a list of entries
/// beside an object that maps each zone to its place in the list. An older script named each
/// entry after its city instead, which is looked for when there is no map.
fn zone_parts<'a>(bundle: &'a str, zone: &str) -> Option<(&'a str, &'a str)> {
    let table = bundle.find("timezones:[{")?;
    let entries = &bundle[table + "timezones:[".len()..];
    let entries = entries.split_once("]}").map_or(entries, |(list, _)| list);
    let head = &bundle[bundle[..table].rfind('{')? + 1..table];
    let entry = match key_number(head, zone) {
        Some(index) => entries.split("},{").nth(index)?,
        None => {
            let city = capitalised(zone);
            entries.split("},{").find(|entry| {
                between(entry, "name:\"", "\"")
                    .is_some_and(|name| name.ends_with(&format!("/{city}")))
            })?
        }
    };
    Some((
        between(entry, "info:\"", "\"")?,
        between(entry, "extras:\"", "\"")?,
    ))
}

/// The number `key` maps to in a run of `key:number,` pairs, matching the whole key only.
fn key_number(pairs: &str, key: &str) -> Option<usize> {
    pairs.split(',').find_map(|pair| {
        let (name, value) = pair.split_once(':')?;
        (name.trim() == key).then(|| value.trim().parse().ok())?
    })
}

fn capitalised(word: &str) -> String {
    let mut chars = word.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

fn after<'a>(text: &'a str, marker: &str) -> Option<&'a str> {
    text.split_once(marker).map(|(_, rest)| rest)
}

fn between<'a>(text: &'a str, start: &str, end: &str) -> Option<&'a str> {
    after(text, start)?
        .split_once(end)
        .map(|(inside, _)| inside)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A made-up key, so the test carries no real one.
    const KEY: &str = "0123456789abcdef0123456789abcdef";

    fn encoded() -> String {
        base64::engine::general_purpose::STANDARD.encode(KEY)
    }

    #[test]
    fn finds_the_script_on_the_sign_in_page() {
        let page = r#"<link href="/resources/8.1.0-b001/app.css"><script src="/resources/8.1.0-b001/bundle.js"></script>"#;
        assert_eq!(script_path(page), Some("/resources/8.1.0-b001/bundle.js"));
        assert_eq!(script_path("<html></html>"), None);
    }

    #[test]
    fn reads_the_key_the_callback_is_redeemed_with() {
        let bundle =
            r#"a.authenticate=function(){};b=n.authenticate({privateKey:"fixture",code:t})"#;
        assert_eq!(callback_key(bundle), Some("fixture"));
        assert_eq!(callback_key(r#"n.authenticate({privateKey:""})"#), None);
        assert_eq!(callback_key("n.authenticate(t)"), None);
    }

    #[test]
    fn builds_the_key_from_the_seed_and_the_mapped_zone() {
        let encoded = encoded();
        let bundle = format!(
            r#"x={{production:{{api:{{appId:"123456789",appSecret:"not-it"}}}}}};c.initialization=function(){{a.initialSeed("old",window.utimezone.paris);a.initialSeed("{}",window.utimezone.london)}};z={{newlondon:0,london:1,timezones:[{{offset:"GMT+1",name:"Europe/Paris",info:"x",extras:"y"}},{{offset:"GMT",name:"Europe/London",info:"{}",extras:"{}"}}]}}"#,
            &encoded[..6],
            &encoded[6..],
            "A".repeat(PADDING),
        );
        let app = read_bundle(&bundle).unwrap();
        assert_eq!(app.id, "123456789");
        assert_eq!(app.secret, KEY);
    }

    #[test]
    fn falls_back_to_the_city_name_without_a_zone_map() {
        let encoded = encoded();
        let bundle = format!(
            r#"production:{{api:{{appId:"987654321"}}}};b.initialization=function(){{a.initialSeed("{}",window.utimezone.berlin)}};{{timezones:[{{offset:"GMT",name:"Europe/London",info:"x",extras:"y"}},{{offset:"GMT+1",name:"Europe/Berlin",info:"{}",extras:"{}"}}]}}"#,
            &encoded[..4],
            &encoded[4..],
            "B".repeat(PADDING),
        );
        assert_eq!(read_bundle(&bundle).unwrap().secret, KEY);
    }

    #[test]
    fn refuses_a_changed_script() {
        assert!(read_bundle("var nothing = 1;").is_err());
        // a seed that decodes to something other than a key
        let bundle = format!(
            r#"production:{{api:{{appId:"123456789"}}}};b.initialization=function(){{a.initialSeed("aGVsbG8=",window.utimezone.london)}};{{london:0,timezones:[{{offset:"GMT",name:"Europe/London",info:"",extras:"{}"}}]}}"#,
            "A".repeat(PADDING),
        );
        assert!(read_bundle(&bundle).is_err());
    }
}
