//! Qobuz's links: the `open.qobuz.com` and `play.qobuz.com` pages its apps share, as in
//! `https://open.qobuz.com/album/0060254728812`, and the store's pages, which put a language and
//! a slug of the title before the id, as in
//! `https://www.qobuz.com/gb-en/album/random-access-memories-daft-punk/0060254728812`.

use music::link::{self, Linked};

const PLAYER_HOSTS: [&str; 2] = ["open.qobuz.com", "play.qobuz.com"];
const STORE_HOST: &str = "qobuz.com";

/// What a Qobuz link points at.
pub(super) fn read(text: &str) -> Option<Linked> {
    let url = link::address(text)?;
    if !matches!(url.scheme(), "https" | "http") {
        return None;
    }
    let host = link::host(&url)?;
    let segments = link::segments(&url);
    let (kind, id) = if PLAYER_HOSTS.contains(&host) {
        let kind = segments.first()?;
        (*kind, *segments.get(1)?)
    } else if host == STORE_HOST {
        // the store's id is the last part, after the language and the slug
        let at = segments
            .iter()
            .position(|part| matches!(*part, "album" | "interpreter" | "playlists" | "track"))?;
        let kind = match segments[at] {
            "interpreter" => "artist",
            "playlists" => "playlist",
            kind => kind,
        };
        (kind, *segments.last().filter(|_| segments.len() > at + 1)?)
    } else {
        return None;
    };
    if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return None;
    }
    let id = id.to_owned();
    let numeric = id.bytes().all(|byte| byte.is_ascii_digit());
    match kind {
        "album" => Some(Linked::Album(id)),
        "track" if numeric => Some(Linked::Track(id)),
        "artist" if numeric => Some(Linked::Artist(id)),
        "playlist" if numeric => Some(Linked::Playlist(id)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_links_qobuz_shares() {
        assert_eq!(
            read("https://open.qobuz.com/album/0060254728812"),
            Some(Linked::Album("0060254728812".into()))
        );
        assert_eq!(
            read("https://play.qobuz.com/track/19657078"),
            Some(Linked::Track("19657078".into()))
        );
        assert_eq!(
            read("https://open.qobuz.com/playlist/1234567"),
            Some(Linked::Playlist("1234567".into()))
        );
        assert_eq!(
            read(
                "https://www.qobuz.com/gb-en/album/random-access-memories-daft-punk/hzu2l7xpqp7wa"
            ),
            Some(Linked::Album("hzu2l7xpqp7wa".into()))
        );
        assert_eq!(
            read("https://www.qobuz.com/fr-fr/interpreter/daft-punk/36819"),
            Some(Linked::Artist("36819".into()))
        );
    }

    #[test]
    fn ignores_what_is_not_a_qobuz_item() {
        assert_eq!(read("https://www.qobuz.com/gb-en/discover"), None);
        assert_eq!(read("https://open.qobuz.com/track/not-a-number"), None);
        assert_eq!(read("https://example.com/album/0060254728812"), None);
        assert_eq!(read("https://www.qobuz.com/gb-en/album"), None);
    }
}
