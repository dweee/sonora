//! What Qobuz puts forward: the shelves of its discover page, whole or for one genre, its radios
//! and what the artists a listener follows put out.

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use futures::{StreamExt as _, stream};
use jiff::civil::Date;
use music::features::{CollectionRadio, NewReleases, Radio};
use music::{Album, ArtistCatalogue, Genre, GenreItem, GenreSection, RadioSeed, Track};
use serde_json::Value;

use crate::client::QobuzClient;
use crate::wire;

/// The shelves of the discover page by the name Qobuz answers them under, in the order they are
/// shown, with the Fluent key each is titled with.
const SHELVES: [(&str, &str); 7] = [
    ("new_releases", "home-newest-releases"),
    ("playlists", "nav-playlists"),
    ("most_streamed", "home-top-albums"),
    ("album_of_the_week", "home-albums-of-the-week"),
    ("press_awards", "home-awarded-albums"),
    ("qobuzissims", "home-qobuzissime"),
    ("ideal_discography", "home-essential-albums"),
];
/// How many of an artist's releases are read at a time while looking for new ones.
const RELEASES_PAGE: usize = 20;
/// How many followed artists are asked about at once.
const RELEASES_AT_ONCE: usize = 4;

impl QobuzClient {
    /// The shelves of Qobuz's discover page, of every genre or of `genre` alone.
    pub(crate) async fn discover(&self, genre: Option<&str>) -> Result<Vec<GenreSection>> {
        let query: Vec<_> = genre
            .map(|id| ("genre_ids", id.to_owned()))
            .into_iter()
            .collect();
        let answer = self
            .api()
            .get("discover/index", &query)
            .await
            .context("cannot load what qobuz suggests")?;
        Ok(shelves(&answer, self.user_id()))
    }

    pub(crate) async fn genre_list(&self) -> Result<Vec<Genre>> {
        let answer = self
            .api()
            .get("genre/list", &[])
            .await
            .context("cannot load the qobuz genres")?;
        let (rows, _) = wire::page(&answer, "genres");
        Ok(rows.iter().filter_map(wire::genre).collect())
    }

    /// The cover of the newest release of a genre, since Qobuz has no pictures of its genres.
    pub(crate) async fn newest_cover(&self, genre: &str) -> Result<Option<String>> {
        let query = [("genre_ids", genre.to_owned()), ("limit", "1".to_owned())];
        let answer = self.api().get("discover/newReleases", &query).await?;
        let newest = answer["items"].get(0).and_then(wire::album);
        Ok(newest.and_then(|album| album.cover))
    }

    /// The tracks of one radio. Qobuz mixes a new one on every call, so there is nothing to
    /// continue.
    async fn radio(&self, kind: &str, field: &str, id: &str) -> Result<Vec<Track>> {
        let answer = self
            .api()
            .get(&format!("radio/{kind}"), &[(field, id.to_owned())])
            .await
            .with_context(|| format!("cannot load the qobuz radio of the {kind} {id}"))?;
        let (rows, _) = wire::page(&answer, "tracks");
        Ok(rows
            .iter()
            .filter_map(|row| wire::track(row, None))
            .filter(|track| track.playable)
            .collect())
    }

    /// What an artist put out from `since` onwards, and whether there are older releases. Qobuz
    /// lists the newest first, their appearances among them.
    async fn releases_of(
        &self,
        artist_id: &str,
        since: Date,
        appearances: bool,
    ) -> Result<(ArtistCatalogue, bool)> {
        let mut found = ArtistCatalogue::default();
        for offset in (0..).step_by(RELEASES_PAGE) {
            let query = [
                ("artist_id", artist_id.to_owned()),
                ("sort", "release_date".to_owned()),
                ("limit", RELEASES_PAGE.to_string()),
                ("offset", offset.to_string()),
            ];
            let answer = self
                .api()
                .get("artist/getReleasesList", &query)
                .await
                .with_context(|| format!("cannot load the new releases of {artist_id}"))?;
            let rows = answer["items"].as_array().map_or(&[][..], Vec::as_slice);
            let (own, others): (Vec<Album>, Vec<Album>) = rows
                .iter()
                .filter_map(wire::album)
                .partition(|album| by(album, artist_id));
            let page = ArtistCatalogue {
                albums: own,
                appears_on: others,
                ..ArtistCatalogue::default()
            };
            let (page, older) = page.released_since(since);
            found.albums.extend(page.albums);
            if appearances {
                found.appears_on.extend(page.appears_on);
            }
            let more = answer["has_more"].as_bool().unwrap_or(false) && !rows.is_empty();
            if older || !more {
                return Ok((found, older));
            }
        }
        Ok((found, false))
    }
}

#[async_trait]
impl NewReleases for QobuzClient {
    async fn releases_since(
        &self,
        artist_ids: &[String],
        since: Date,
        appearances: bool,
    ) -> Result<Vec<Result<(ArtistCatalogue, bool)>>> {
        let reads: Vec<_> = artist_ids
            .iter()
            .map(|id| self.releases_of(id, since, appearances))
            .collect();
        Ok(stream::iter(reads)
            .buffered(RELEASES_AT_ONCE)
            .collect()
            .await)
    }
}

#[async_trait]
impl Radio for QobuzClient {
    async fn track_radio(
        &self,
        track_id: &str,
        _from: Option<&str>,
    ) -> Result<(Vec<Track>, Option<String>)> {
        Ok((self.radio("track", "track_id", track_id).await?, None))
    }
}

#[async_trait]
impl CollectionRadio for QobuzClient {
    fn seeds(&self) -> &'static [RadioSeed] {
        &[RadioSeed::Album, RadioSeed::Artist]
    }

    /// The radio of an album or an artist. Qobuz keeps none for a playlist, so its is blended.
    async fn collection_radio(
        &self,
        seed: RadioSeed,
        id: &str,
        _from: Option<&str>,
    ) -> Result<(Vec<Track>, Option<String>)> {
        let tracks = match seed {
            RadioSeed::Album => self.radio("album", "album_id", id).await?,
            RadioSeed::Artist => self.radio("artist", "artist_id", id).await?,
            RadioSeed::Playlist => anyhow::bail!("qobuz has no radio of a playlist"),
        };
        Ok((tracks, None))
    }
}

/// The shelves a discover answer holds something on.
fn shelves(answer: &Value, user_id: &str) -> Vec<GenreSection> {
    SHELVES
        .iter()
        .filter_map(|(name, title)| {
            let rows = answer["containers"][*name]["data"]["items"].as_array()?;
            let items: Vec<GenreItem> = rows
                .iter()
                .filter_map(|row| match *name {
                    "playlists" => wire::playlist(row, user_id).map(GenreItem::Playlist),
                    _ => wire::album(row).map(GenreItem::Album),
                })
                .collect();
            (!items.is_empty()).then(|| GenreSection {
                title: (*title).to_owned(),
                items,
                more: None,
            })
        })
        .collect()
}

/// Whether `artist_id` is one of the main artists of `album` rather than a guest on it.
fn by(album: &Album, artist_id: &str) -> bool {
    album
        .artist_refs
        .iter()
        .filter_map(|artist| artist.id.as_ref())
        .any(|id| id.as_str() == artist_id)
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;
    use music::UserProfile;
    use serde_json::json;

    use super::*;
    use crate::api::tests::{Server, api, query};

    fn client(server: &Server) -> QobuzClient {
        QobuzClient::new(api(server), UserProfile::default())
    }

    #[test]
    fn a_discover_page_becomes_shelves_and_empty_ones_are_left_out() {
        let answer = json!({"containers": {
            "playlists": {"data": {"items": [
                {"id": 7, "name": "Morning", "owner": {"id": 1, "name": "Qobuz"}, "tracks_count": 9,
                 "image": {"rectangle": "https://static.qobuz.com/images/playlists/7.jpg", "covers": []},
                 "rights": {"public": true, "collaborative": false}},
            ]}},
            "press_awards": {"data": {"items": []}},
            "new_releases": {"data": {"items": [
                {"id": "a", "title": "First", "track_count": 8,
                 "dates": {"original": "2026-11-19"},
                 "artists": [{"id": 3, "name": "Artist", "roles": ["main-artist"]}]},
            ]}},
        }});
        let shelves = shelves(&answer, "42");
        let titles: Vec<_> = shelves.iter().map(|shelf| shelf.title.as_str()).collect();
        assert_eq!(titles, ["home-newest-releases", "nav-playlists"]);
        let [GenreItem::Album(album)] = shelves[0].items.as_slice() else {
            panic!("no album");
        };
        assert_eq!((album.track_count, album.year), (8, 2026));
        let [GenreItem::Playlist(playlist)] = shelves[1].items.as_slice() else {
            panic!("no playlist");
        };
        assert!(playlist.public && playlist.cover.is_some());
    }

    /// The listing goes back to an artist's first release, so reading stops at the first old one,
    /// and what the artist only guests on is told apart from their own.
    #[tokio::test]
    async fn new_releases_stop_at_the_first_old_one() {
        let release = |id: &str, day: &str, artist: u32| {
            json!({"id": id, "title": id, "dates": {"original": day},
                   "artists": [{"id": artist, "name": "x", "roles": ["main-artist"]},
                               {"id": 3, "name": "y", "roles": ["featured-artist"]}]})
        };
        let mine = |id: &str, day: &str| {
            json!({"id": id, "title": id, "dates": {"original": day},
                   "artists": [{"id": 3, "name": "y", "roles": ["main-artist"]}]})
        };
        let server = Server::start(vec![
            (
                200,
                json!({"has_more": true, "items": [mine("a", "2026-12-04"), release("b", "2026-11-01", 9)]}),
            ),
            (
                200,
                json!({"has_more": true, "items": [mine("c", "2026-10-29"), mine("d", "2020-01-01")]}),
            ),
        ]);
        let ids = ["3".to_owned()];
        let read = client(&server)
            .releases_since(&ids, date(2026, 10, 1), true)
            .await
            .unwrap();
        let (found, older) = read.into_iter().next().unwrap().unwrap();
        let names = |albums: &[Album]| -> Vec<String> {
            albums.iter().map(|album| album.name.clone()).collect()
        };
        assert_eq!(names(&found.albums), ["a", "c"]);
        assert_eq!(names(&found.appears_on), ["b"]);
        assert!(older);
        assert_eq!(query(&server.sent()[1])["offset"], "20");
    }

    #[tokio::test]
    async fn a_radio_leaves_out_what_does_not_stream() {
        let track = |id: u32, streamable: bool| {
            json!({"id": id, "title": "Song", "duration": 100,
                   "physical_support": {"media_number": 2, "track_number": 5},
                   "rights": {"streamable": streamable},
                   "artists": [{"id": 3, "name": "Artist", "roles": ["main-artist"]}],
                   "album": {"id": "a", "title": "Album"}})
        };
        let server = Server::start(vec![(
            200,
            json!({"tracks": {"items": [track(1, true), track(2, false)]}}),
        )]);
        let (tracks, next) = client(&server).track_radio("1", None).await.unwrap();
        let [track] = tracks.as_slice() else {
            panic!("{} tracks", tracks.len());
        };
        assert_eq!(track.artists.as_ref(), "Artist");
        assert_eq!((track.disc_number, track.track_number), (2, 5));
        assert!(next.is_none());
    }
}
