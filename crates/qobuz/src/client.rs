//! Qobuz's catalog and the account's library through `api.json/0.2`, the stream urls the player
//! fetches, and the listening reports Qobuz pays rights holders by.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context as _, Result, anyhow, bail};
use async_trait::async_trait;
use futures::StreamExt as _;
use md5::{Digest as _, Md5};
use music::features::IsrcLookup;
use music::{
    Album, AlbumCatalogue, AlbumDetail, Artist, ArtistCatalogue, ArtistProfile, CoverSize, Credit,
    Encoding, Found, Isrc, MediaKind, MusicApi, Offer, Page, Pages, PlayedFrom, Playlist,
    PlaylistDetail, Quality, SavedArtist, SearchPart, Stream, Track, Unsubscribed, UserProfile,
    distinct_covers,
};
use serde_json::{Value, json};

use crate::api::{self, Api, Missing, NO_PLAN, Pager, UPGRADE};
use crate::wire;

/// The levels Qobuz streams at, best first.
pub(crate) const QUALITIES: &[Offer] = &[
    Offer {
        quality: Quality::HiRes,
        encoding: Encoding::Flac {
            depth: 24,
            rate: 192_000,
        },
        up_to: true,
    },
    Offer {
        quality: Quality::Lossless,
        encoding: Encoding::Flac {
            depth: 16,
            rate: 44_100,
        },
        up_to: false,
    },
    Offer {
        quality: Quality::High,
        encoding: Encoding::Mp3 { kbps: 320 },
        up_to: false,
    },
];

/// How many rows a search asks for of each kind.
const SEARCH_ROWS: usize = 30;
/// How many tracks a playlist write sends at once.
const WRITE_BATCH: usize = 100;
/// How many of an artist's tracks the artist page ranks as popular.
const TOP_TRACKS: usize = 10;
/// How many of an artist's releases playing the artist reads tracks from.
const ALBUMS_PLAYED: usize = 20;
/// How many recent stream grants are kept for the listening reports, which covers the track
/// playing and the ones fetched ahead of it.
const GRANTS_KEPT: usize = 16;

/// A signed-in Qobuz session. Clones share one transport and one set of stream grants.
#[derive(Clone)]
pub struct QobuzClient {
    inner: Arc<Inner>,
}

struct Inner {
    api: Api,
    profile: Mutex<UserProfile>,
    /// What each recent stream was granted at, so a report can name the format and the blob.
    grants: Mutex<VecDeque<(String, Granted)>>,
    /// The grant each play that started was heard under, by track. A later grant of the same
    /// track, such as a reload at another quality, leaves it alone, so the play's end is
    /// reported with the blob its start was.
    playing: Mutex<HashMap<String, Granted>>,
}

/// A stream url Qobuz granted for a full track, and what it said of the stream. The url is
/// signed and runs out, so its `Debug` leaves it out and it is never logged.
#[derive(Clone)]
pub(crate) struct Grant {
    pub url: String,
    /// The format Qobuz granted, which a renewal of the url has to name again.
    pub format: u64,
    pub encoding: Option<Encoding>,
    pub duration: Option<Duration>,
}

impl fmt::Debug for Grant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Grant")
            .field("format", &self.format)
            .field("encoding", &self.encoding)
            .field("duration", &self.duration)
            .finish_non_exhaustive()
    }
}

/// What a listening report needs of a grant.
#[derive(Clone)]
struct Granted {
    format: u64,
    blob: Option<String>,
}

impl QobuzClient {
    pub(crate) fn new(api: Api, profile: UserProfile) -> Self {
        Self {
            inner: Arc::new(Inner {
                api,
                profile: Mutex::new(profile),
                grants: Mutex::new(VecDeque::new()),
                playing: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub(crate) fn http(&self) -> &reqwest::Client {
        &self.inner.api.http
    }

    fn api(&self) -> &Api {
        &self.inner.api
    }

    fn user_id(&self) -> &str {
        self.api().user_id()
    }

    /// Checks the stored token with Qobuz and reads the account it belongs to.
    pub(crate) async fn connect(&self) -> Result<UserProfile> {
        let user = self
            .api()
            .get("user/get", &[("user_id", self.user_id().to_owned())])
            .await
            .context("cannot reach qobuz with the stored sign-in")?;
        let profile = wire::profile(&user).context("qobuz answered no account")?;
        *lock(&self.inner.profile) = profile.clone();
        Ok(profile)
    }

    /// A url for the whole of `track_id` at `quality`, or the best below it the account and the
    /// track allow. Qobuz answers a format a track does not come in with the best it has below
    /// that, so stepping down is only needed when it refuses a format outright. A preview is
    /// never taken for the track: an account whose plan streams no full tracks is `Unsubscribed`,
    /// and a track Qobuz only previews is `Missing`.
    pub(crate) async fn grant(&self, track_id: &str, quality: Quality) -> Result<Grant> {
        for format in formats(quality.within(QUALITIES)) {
            match self.ask_grant(track_id, *format).await {
                Ok(Some((grant, granted))) => {
                    self.keep_grant(track_id, granted);
                    return Ok(grant);
                }
                Ok(None) => continue,
                Err(error) if error.is::<Missing>() => continue,
                Err(error) => return Err(error),
            }
        }
        Err(anyhow!(Missing))
            .with_context(|| format!("qobuz streams no full version of {track_id}"))
    }

    /// A fresh url for the file `grant` was for, once its signed url has run out part way.
    /// Only the format the stream was granted at is asked for, since a range of another file
    /// does not continue this one. The play keeps the report blob of its first grant.
    pub(crate) async fn renew(&self, track_id: &str, grant: &Grant) -> Result<String> {
        let (fresh, _) = self
            .ask_grant(track_id, grant.format)
            .await?
            .with_context(|| format!("qobuz no longer streams {track_id} in full"))?;
        let codec =
            |encoding: Option<Encoding>| encoding.map(|encoding| std::mem::discriminant(&encoding));
        let other_codec = codec(fresh.encoding)
            .zip(codec(grant.encoding))
            .is_some_and(|(fresh, held)| fresh != held);
        if fresh.format != grant.format || other_codec {
            bail!(
                "qobuz now streams {track_id} as format {} rather than {}",
                fresh.format,
                grant.format
            );
        }
        Ok(fresh.url)
    }

    /// Asks for `track_id` at one format. `None` when Qobuz offers only a preview there.
    async fn ask_grant(&self, track_id: &str, format: u64) -> Result<Option<(Grant, Granted)>> {
        let fields = [
            ("format_id", format.to_string()),
            ("intent", "stream".to_owned()),
            ("track_id", track_id.to_owned()),
        ];
        let answer = self
            .api()
            .signed("track/getFileUrl", &fields)
            .await
            .context("qobuz refused the stream")?;
        read_grant(&answer, format)
    }

    fn keep_grant(&self, track_id: &str, granted: Granted) {
        let mut grants = lock(&self.inner.grants);
        grants.retain(|(id, _)| id != track_id);
        grants.push_back((track_id.to_owned(), granted));
        while grants.len() > GRANTS_KEPT {
            grants.pop_front();
        }
    }

    fn granted(&self, track_id: &str) -> Option<Granted> {
        lock(&self.inner.grants)
            .iter()
            .rev()
            .find(|(id, _)| id == track_id)
            .map(|(_, granted)| granted.clone())
    }

    /// The raw listing of one track, which carries its loudness and its credits.
    pub(crate) async fn track_value(&self, track_id: &str) -> Result<Value> {
        self.api()
            .get("track/get", &[("track_id", track_id.to_owned())])
            .await
            .with_context(|| format!("cannot load the qobuz track {track_id}"))
    }

    async fn search_raw(&self, query: &str, kind: Option<&str>, rows: usize) -> Result<Value> {
        let mut fields = vec![("query", query.to_owned()), ("limit", rows.to_string())];
        if let Some(kind) = kind {
            fields.push(("type", kind.to_owned()));
        }
        self.api()
            .get("catalog/search", &fields)
            .await
            .context("cannot search qobuz")
    }

    async fn artist_value(&self, artist_id: &str, albums: usize) -> Result<Value> {
        let mut fields = vec![("artist_id", artist_id.to_owned())];
        if albums > 0 {
            fields.push(("extra", "albums".to_owned()));
            fields.push(("limit", albums.to_string()));
        }
        self.api()
            .get("artist/get", &fields)
            .await
            .with_context(|| format!("cannot load the qobuz artist {artist_id}"))
    }

    /// Every release Qobuz lists for an artist, newest first.
    async fn artist_albums(&self, artist_id: &str) -> Result<Vec<Album>> {
        let rows = self
            .api()
            .all(
                "artist/get",
                "albums",
                &[
                    ("artist_id", artist_id.to_owned()),
                    ("extra", "albums".to_owned()),
                ],
            )
            .await
            .with_context(|| format!("cannot load the releases of {artist_id}"))?;
        let mut albums: Vec<Album> = rows.iter().filter_map(wire::album).collect();
        albums.sort_by_key(|album| Reverse(album.release_date));
        Ok(albums)
    }

    /// The artist's most popular tracks, as Qobuz ranks a search for their name, keeping only
    /// tracks they perform.
    async fn top_tracks(&self, artist_id: &str, name: &str) -> Result<Vec<Track>> {
        if name.trim().is_empty() {
            return Ok(Vec::new());
        }
        let found = self.search_raw(name, Some("tracks"), 50).await?;
        let (rows, _) = wire::page(&found, "tracks");
        Ok(rows
            .iter()
            .filter(|row| wire::id(&row["performer"]["id"]).as_deref() == Some(artist_id))
            .filter_map(|row| wire::track(row, None))
            .take(TOP_TRACKS)
            .collect())
    }

    async fn album_value(&self, album_id: &str) -> Result<(Value, Vec<Track>)> {
        let (album, rows) = self
            .api()
            .listing("album/get", "tracks", &[("album_id", album_id.to_owned())])
            .await
            .with_context(|| format!("cannot load the qobuz album {album_id}"))?;
        let tracks = rows
            .iter()
            .filter_map(|row| wire::track(row, Some(&album)))
            .collect();
        Ok((album, wire::shared(tracks)))
    }

    /// A playlist's header and every row of it, each row keeping the id Qobuz knows that one
    /// entry by, which is what removing it takes.
    async fn playlist_rows(&self, playlist_id: &str) -> Result<(Value, Vec<Value>)> {
        let fields = [
            ("playlist_id", playlist_id.to_owned()),
            ("extra", "tracks".to_owned()),
        ];
        self.api()
            .listing("playlist/get", "tracks", &fields)
            .await
            .with_context(|| format!("cannot load the qobuz playlist {playlist_id}"))
    }

    async fn favorites(&self, kind: &str) -> Result<Vec<Value>> {
        self.api()
            .all(
                "favorite/getUserFavorites",
                kind,
                &[
                    ("type", kind.to_owned()),
                    ("user_id", self.user_id().to_owned()),
                ],
            )
            .await
            .with_context(|| format!("cannot load the favorite {kind}"))
    }

    /// The favorites of `kind` a page at a time, read on the runtime while the caller shows the
    /// first rows.
    fn favorites_paged<T: Send + 'static>(
        &self,
        kind: &'static str,
        read: fn(&Value) -> Option<T>,
    ) -> Pages<T> {
        let (sender, receiver) = tokio::sync::mpsc::channel(2);
        let client = self.clone();
        tokio::spawn(async move {
            let fields = [
                ("type", kind.to_owned()),
                ("user_id", client.user_id().to_owned()),
            ];
            let mut pager = Pager::default();
            loop {
                let page = client
                    .api()
                    .page("favorite/getUserFavorites", kind, &fields, pager.offset)
                    .await
                    .with_context(|| format!("cannot load the favorite {kind}"));
                let rows = match page {
                    Ok((_, rows)) => rows,
                    Err(error) => {
                        sender.send(Err(error)).await.ok();
                        return;
                    }
                };
                let taken = pager.take(rows);
                let page = Page {
                    total: taken.total,
                    items: taken.items.iter().filter_map(read).collect(),
                };
                if sender.send(Ok(page)).await.is_err() || !taken.more {
                    return;
                }
            }
        });
        receiver
    }

    async fn favorite(&self, saved: bool, field: &str, id: &str) -> Result<()> {
        let endpoint = match saved {
            true => "favorite/create",
            false => "favorite/delete",
        };
        self.api()
            .post(endpoint, &[(field, id.to_owned())])
            .await
            .context("cannot change the qobuz favorite")?;
        Ok(())
    }

    fn found(&self, answer: &Value) -> Found {
        let (tracks, _) = wire::page(answer, "tracks");
        let (albums, _) = wire::page(answer, "albums");
        let (playlists, _) = wire::page(answer, "playlists");
        let (artists, _) = wire::page(answer, "artists");
        Found {
            tracks: Ok(tracks
                .iter()
                .filter_map(|row| wire::track(row, None))
                .collect()),
            albums: Ok(albums.iter().filter_map(wire::album).collect()),
            playlists: Ok(playlists
                .iter()
                .filter_map(|row| wire::playlist(row, self.user_id()))
                .collect()),
            artists: Ok(artists.iter().filter_map(wire::saved_artist).collect()),
            mixed: None,
        }
    }
}

#[async_trait]
impl MusicApi for QobuzClient {
    fn share_url(&self, kind: MediaKind, id: &str) -> Option<String> {
        let kind = match kind {
            MediaKind::Track => "track",
            MediaKind::Album => "album",
            MediaKind::Artist => "artist",
            MediaKind::Playlist => "playlist",
        };
        Some(format!(
            "https://open.qobuz.com/{kind}/{}",
            music::escape::component(id)
        ))
    }

    fn cover_at(&self, cover: &str, size: CoverSize) -> Option<String> {
        wire::cover_at(cover, size)
    }

    fn cover_original(&self, cover: &str) -> Option<String> {
        wire::cover_at(cover, CoverSize::Full)
    }

    /// Whether Qobuz still takes the session's token, so the app signs in again once it does not.
    fn alive(&self) -> bool {
        self.api().alive()
    }

    async fn profile(&self) -> Result<UserProfile> {
        Ok(lock(&self.inner.profile).clone())
    }

    async fn artist(&self, artist_id: &str) -> Result<Artist> {
        let value = self.artist_value(artist_id, 50).await?;
        let name = wire::text(&value["name"]).unwrap_or_default();
        let mut albums: Vec<Album> = wire::page(&value, "albums")
            .0
            .iter()
            .filter_map(wire::album)
            .collect();
        albums.sort_by_key(|album| Reverse(album.release_date));
        Ok(Artist {
            cover_large: wire::artist_picture(&value, true),
            biography: wire::biography(&value),
            name,
            albums,
            ..Artist::default()
        })
    }

    async fn artist_catalogue(&self, artist_id: &str, _known: &[Track]) -> Result<ArtistCatalogue> {
        let value = self.artist_value(artist_id, 0).await?;
        let name = wire::text(&value["name"]).unwrap_or_default();
        let (albums, top_tracks) = tokio::join!(
            self.artist_albums(artist_id),
            self.top_tracks(artist_id, &name)
        );
        Ok(ArtistCatalogue {
            albums: albums?,
            top_tracks: top_tracks.unwrap_or_else(|error| {
                log::warn!("qobuz: cannot rank the tracks of {artist_id}: {error:#}");
                Vec::new()
            }),
            ..ArtistCatalogue::default()
        })
    }

    /// The artist's popular tracks, then every track of their releases in order.
    async fn artist_tracks(&self, artist_id: &str) -> Result<Vec<Track>> {
        let catalogue = self.artist_catalogue(artist_id, &[]).await?;
        let mut tracks = catalogue.top_tracks;
        let mut seen: HashSet<String> = tracks
            .iter()
            .filter_map(|track| track.provider_id().map(str::to_owned))
            .collect();
        let albums = futures::stream::iter(catalogue.albums.into_iter().take(ALBUMS_PLAYED))
            .map(|album| async move { self.album_tracks(album.id.as_str()).await })
            .buffered(4)
            .collect::<Vec<_>>()
            .await;
        for album in albums.into_iter().flatten() {
            for track in album {
                if track
                    .provider_id()
                    .is_some_and(|id| seen.insert(id.to_owned()))
                {
                    tracks.push(track);
                }
            }
        }
        Ok(music::artist_songs(tracks, artist_id))
    }

    async fn artist_profile(&self, artist_id: &str) -> Result<ArtistProfile> {
        let value = self.artist_value(artist_id, 0).await?;
        Ok(ArtistProfile {
            name: wire::text(&value["name"]).unwrap_or_default(),
            cover_large: wire::artist_picture(&value, true),
            biography: wire::biography(&value),
        })
    }

    async fn artist_images(&self, ids: Vec<String>) -> Result<HashMap<String, String>> {
        Ok(futures::stream::iter(ids)
            .map(|id| async move {
                let value = self.artist_value(&id, 0).await.ok()?;
                Some((id, wire::artist_picture(&value, false)?))
            })
            .buffer_unordered(4)
            .filter_map(std::future::ready)
            .collect()
            .await)
    }

    async fn saved_tracks(&self) -> Result<Vec<Track>> {
        let rows = self.favorites("tracks").await?;
        Ok(wire::shared(
            rows.iter()
                .filter_map(|row| wire::track(row, None))
                .collect(),
        ))
    }

    async fn saved_tracks_paged(&self) -> Result<Pages<Track>> {
        Ok(self.favorites_paged("tracks", |row| wire::track(row, None)))
    }

    async fn set_track_saved(&self, track_id: &str, saved: bool) -> Result<()> {
        self.favorite(saved, "track_ids", track_id).await
    }

    async fn track(&self, track_id: &str) -> Result<Track> {
        let value = self.track_value(track_id).await?;
        wire::track(&value, None).with_context(|| format!("cannot read the qobuz track {track_id}"))
    }

    async fn credits(&self, track_id: &str) -> Result<Vec<Credit>> {
        Ok(wire::credits(&self.track_value(track_id).await?))
    }

    /// Tells Qobuz a stream has started, at the format it was granted. A track the player never
    /// asked a url for has nothing to report.
    async fn report_play(&self, track_id: &str, _from: Option<PlayedFrom<'_>>) -> Result<()> {
        let Some(granted) = self.granted(track_id) else {
            return Ok(());
        };
        lock(&self.inner.playing).insert(track_id.to_owned(), granted.clone());
        let events = json!([{
            "user_id": number(self.user_id())?,
            "track_id": number(track_id)?,
            "date": api::now(),
            "format_id": granted.format,
            "intent": "stream",
            "sample": false,
            "online": true,
            "local": false,
            "purchase": false,
        }]);
        self.api()
            .post(
                "track/reportStreamingStart",
                &[("events", events.to_string())],
            )
            .await
            .context("cannot report the stream's start to qobuz")?;
        Ok(())
    }

    /// Tells Qobuz how long a stream actually played, which is what it pays rights holders by.
    /// It needs the blob Qobuz handed out with the stream's url, so a stream of a url this
    /// session never asked for, or one that played for under a second, is not reported.
    async fn streamed(&self, stream: Stream) -> Result<()> {
        let started_under = lock(&self.inner.playing).remove(&stream.track_id);
        let Some(blob) = started_under
            .or_else(|| self.granted(&stream.track_id))
            .and_then(|granted| granted.blob)
        else {
            return Ok(());
        };
        let played = stream.played.as_secs();
        if played == 0 {
            return Ok(());
        }
        let started = stream
            .started
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        let body = json!({
            "events": [{
                "blob": blob,
                "track_context_uuid": context_uuid(&blob, started),
                "start_stream": iso_8601(started),
                "online": true,
                "local": false,
                "duration": played,
            }],
            "renderer_context": {
                "software_version": concat!("Sonora/", env!("CARGO_PKG_VERSION")),
            },
        });
        self.api()
            .post_json("track/reportStreamingEndJson", &body)
            .await
            .context("cannot report the stream's end to qobuz")?;
        Ok(())
    }

    async fn playlists(&self) -> Result<Vec<Playlist>> {
        let rows = self
            .api()
            .all(
                "playlist/getUserPlaylists",
                "playlists",
                &[("user_id", self.user_id().to_owned())],
            )
            .await
            .context("cannot load the qobuz playlists")?;
        Ok(rows
            .iter()
            .filter_map(|row| wire::playlist(row, self.user_id()))
            .collect())
    }

    async fn create_playlist(&self, name: &str) -> Result<String> {
        let created = self
            .api()
            .post(
                "playlist/create",
                &[
                    ("name", name.to_owned()),
                    ("is_public", "false".to_owned()),
                    ("is_collaborative", "false".to_owned()),
                ],
            )
            .await
            .context("cannot create the qobuz playlist")?;
        wire::id(&created["id"]).context("qobuz created a playlist with no id")
    }

    async fn rename_playlist(&self, playlist_id: &str, name: &str) -> Result<()> {
        self.api()
            .post(
                "playlist/update",
                &[
                    ("playlist_id", playlist_id.to_owned()),
                    ("name", name.to_owned()),
                ],
            )
            .await
            .context("cannot rename the qobuz playlist")?;
        Ok(())
    }

    async fn delete_playlist(&self, playlist_id: &str) -> Result<()> {
        self.api()
            .post(
                "playlist/delete",
                &[("playlist_id", playlist_id.to_owned())],
            )
            .await
            .context("cannot delete the qobuz playlist")?;
        Ok(())
    }

    async fn remove_playlist_from_library(&self, playlist_id: &str) -> Result<()> {
        self.api()
            .post(
                "playlist/unsubscribe",
                &[("playlist_id", playlist_id.to_owned())],
            )
            .await
            .context("cannot unfollow the qobuz playlist")?;
        Ok(())
    }

    async fn add_playlist_to_library(&self, playlist_id: &str) -> Result<()> {
        self.api()
            .post(
                "playlist/subscribe",
                &[("playlist_id", playlist_id.to_owned())],
            )
            .await
            .context("cannot follow the qobuz playlist")?;
        Ok(())
    }

    async fn add_track_to_playlist(&self, playlist_id: &str, track_id: &str) -> Result<()> {
        self.add_tracks_to_playlist(playlist_id, &[track_id.to_owned()])
            .await
    }

    async fn add_tracks_to_playlist(&self, playlist_id: &str, track_ids: &[String]) -> Result<()> {
        for batch in track_ids.chunks(WRITE_BATCH) {
            self.api()
                .post(
                    "playlist/addTracks",
                    &[
                        ("playlist_id", playlist_id.to_owned()),
                        ("track_ids", batch.join(",")),
                        ("no_duplicate", "false".to_owned()),
                    ],
                )
                .await
                .context("cannot add the tracks to the qobuz playlist")?;
        }
        Ok(())
    }

    async fn remove_track_from_playlist(&self, playlist_id: &str, track_id: &str) -> Result<()> {
        self.remove_tracks_from_playlist(playlist_id, &[track_id.to_owned()])
            .await
    }

    /// Removes every entry of the named tracks. Qobuz removes entries by their own ids, which
    /// the playlist's listing hands out beside each row, so the playlist is read first.
    async fn remove_tracks_from_playlist(
        &self,
        playlist_id: &str,
        track_ids: &[String],
    ) -> Result<()> {
        let (_, rows) = self.playlist_rows(playlist_id).await?;
        let entries = entries_of(&rows, track_ids);
        if entries.is_empty() {
            return Ok(());
        }
        for batch in entries.chunks(WRITE_BATCH) {
            self.api()
                .post(
                    "playlist/deleteTracks",
                    &[
                        ("playlist_id", playlist_id.to_owned()),
                        ("playlist_track_ids", batch.join(",")),
                    ],
                )
                .await
                .context("cannot remove the tracks from the qobuz playlist")?;
        }
        Ok(())
    }

    async fn saved_albums(&self) -> Result<Vec<Album>> {
        Ok(self
            .favorites("albums")
            .await?
            .iter()
            .filter_map(wire::album)
            .collect())
    }

    async fn saved_albums_paged(&self) -> Result<Pages<Album>> {
        Ok(self.favorites_paged("albums", wire::album))
    }

    async fn set_album_saved(&self, album_id: &str, saved: bool) -> Result<()> {
        self.favorite(saved, "album_ids", album_id).await
    }

    async fn saved_artists(&self) -> Result<Vec<SavedArtist>> {
        Ok(self
            .favorites("artists")
            .await?
            .iter()
            .filter_map(wire::saved_artist)
            .collect())
    }

    async fn set_artist_saved(&self, artist_id: &str, saved: bool) -> Result<()> {
        self.favorite(saved, "artist_ids", artist_id).await
    }

    async fn album(&self, album_id: &str) -> Result<AlbumDetail> {
        let (value, mut tracks) = self.album_value(album_id).await?;
        let album = wire::album(&value)
            .with_context(|| format!("cannot read the qobuz album {album_id}"))?;
        album.date_tracks(&mut tracks);
        Ok(AlbumDetail {
            album,
            tracks,
            release_at: None,
        })
    }

    async fn song_album(&self, album_id: &str) -> Result<Option<Album>> {
        let value = self
            .api()
            .get(
                "album/get",
                &[("album_id", album_id.to_owned()), ("limit", "1".to_owned())],
            )
            .await?;
        Ok(wire::album(&value))
    }

    async fn album_tracks(&self, album_id: &str) -> Result<Vec<Track>> {
        Ok(self.album_value(album_id).await?.1)
    }

    /// More releases by the album's artist, newest first.
    async fn album_catalogue(
        &self,
        album_id: &str,
        artist_id: Option<&str>,
    ) -> Result<AlbumCatalogue> {
        let Some(artist_id) = artist_id else {
            return Ok(AlbumCatalogue::default());
        };
        let value = self.artist_value(artist_id, 30).await?;
        let mut also_like: Vec<Album> = wire::page(&value, "albums")
            .0
            .iter()
            .filter_map(wire::album)
            .filter(|album| album.id.as_str() != album_id)
            .collect();
        also_like.sort_by_key(|album| Reverse(album.release_date));
        also_like.truncate(music::SUGGESTIONS);
        Ok(AlbumCatalogue {
            also_like,
            ..AlbumCatalogue::default()
        })
    }

    async fn playlist(&self, playlist_id: &str) -> Result<PlaylistDetail> {
        let (header, rows) = self.playlist_rows(playlist_id).await?;
        let tracks = wire::shared(
            rows.iter()
                .filter_map(|row| wire::track(row, None))
                .collect(),
        );
        let mut playlist = wire::playlist(&header, self.user_id())
            .with_context(|| format!("cannot read the qobuz playlist {playlist_id}"))?;
        if playlist.track_count == 0 {
            playlist.track_count = u32::try_from(tracks.len()).unwrap_or(u32::MAX);
        }
        if playlist.cover.is_none() {
            playlist.cover = wire::first_cover(&tracks);
        }
        Ok(PlaylistDetail {
            playlist,
            tracks,
            continuation: None,
        })
    }

    async fn playlist_tracks(&self, playlist_id: &str) -> Result<Vec<Track>> {
        Ok(self.playlist(playlist_id).await?.tracks)
    }

    async fn playlist_covers(&self, playlist_id: &str, wanted: usize) -> Result<Vec<String>> {
        let tracks = self.playlist_tracks(playlist_id).await?;
        Ok(distinct_covers(&tracks, wanted))
    }

    async fn search(&self, query: &str) -> Result<Vec<Track>> {
        let answer = self.search_raw(query, Some("tracks"), SEARCH_ROWS).await?;
        self.found(&answer).tracks
    }

    async fn search_albums(&self, query: &str) -> Result<Vec<Album>> {
        let answer = self.search_raw(query, Some("albums"), SEARCH_ROWS).await?;
        self.found(&answer).albums
    }

    async fn search_playlists(&self, query: &str) -> Result<Vec<Playlist>> {
        let answer = self
            .search_raw(query, Some("playlists"), SEARCH_ROWS)
            .await?;
        self.found(&answer).playlists
    }

    async fn search_artists(&self, query: &str) -> Result<Vec<SavedArtist>> {
        let answer = self.search_raw(query, Some("artists"), SEARCH_ROWS).await?;
        self.found(&answer).artists
    }

    /// One search answers every kind at once.
    async fn search_all(&self, query: &str) -> Found {
        match self.search_raw(query, None, SEARCH_ROWS).await {
            Ok(answer) => self.found(&answer),
            Err(error) => failed(&error),
        }
    }

    async fn search_with_preview(
        &self,
        query: &str,
        preview: tokio::sync::mpsc::Sender<SearchPart>,
    ) -> Found {
        let found = self.search_all(query).await;
        let parts = [
            found.tracks.as_ref().ok().cloned().map(SearchPart::Tracks),
            found.albums.as_ref().ok().cloned().map(SearchPart::Albums),
            found
                .artists
                .as_ref()
                .ok()
                .cloned()
                .map(SearchPart::Artists),
            found
                .playlists
                .as_ref()
                .ok()
                .cloned()
                .map(SearchPart::Playlists),
        ];
        for part in parts.into_iter().flatten() {
            if preview.send(part).await.is_err() {
                break;
            }
        }
        found
    }
}

#[async_trait]
impl IsrcLookup for QobuzClient {
    async fn by_isrc(&self, isrc: &Isrc) -> Result<Vec<Track>> {
        let answer = self
            .search_raw(isrc.as_str(), Some("tracks"), SEARCH_ROWS)
            .await?;
        let tracks = self.found(&answer).tracks?;
        Ok(tracks
            .into_iter()
            .filter(|track| {
                track
                    .meta
                    .isrc
                    .as_deref()
                    .is_some_and(|own| own.eq_ignore_ascii_case(isrc.as_str()))
            })
            .collect())
    }
}

/// The formats to ask for at `quality`, best first: FLAC up to 24-bit 192 kHz, 24-bit 96 kHz,
/// 16-bit 44.1 kHz, then MP3 at 320 kbps.
fn formats(quality: Quality) -> &'static [u64] {
    match quality {
        Quality::HiRes => &[27, 7, 6, 5],
        Quality::Lossless => &[6, 5],
        _ => &[5],
    }
}

/// A full-track grant out of a `track/getFileUrl` answer to a request for `asked`. An account
/// with no streaming plan is `Unsubscribed` whatever else the answer says, since no other track
/// will play either. `None` for a preview, or for no url at all, so the caller tries the next
/// format down.
fn read_grant(answer: &Value, asked: u64) -> Result<Option<(Grant, Granted)>> {
    let unplanned = answer["restrictions"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|restriction| restriction["code"].as_str() == Some(NO_PLAN));
    if unplanned {
        return Err(anyhow!(Unsubscribed { upgrade: UPGRADE }));
    }
    let sample = truthy(&answer["sample"])
        || truthy(&answer["is_sample"])
        || answer["intent"]
            .as_str()
            .is_some_and(|intent| intent != "stream");
    if sample {
        return Ok(None);
    }
    let Some(url) = answer["url"].as_str().filter(|url| !url.is_empty()) else {
        return Ok(None);
    };
    if !url.starts_with("https://") {
        bail!("qobuz granted a stream that is not https");
    }
    let format = answer["format_id"]
        .as_u64()
        .or_else(|| answer["format_id"].as_str()?.parse().ok())
        .unwrap_or(asked);
    let encoding = match answer["mime_type"].as_str() {
        Some("audio/flac") => answer["bit_depth"]
            .as_u64()
            .zip(answer["sampling_rate"].as_f64())
            .map(|(depth, rate)| Encoding::Flac {
                depth: depth as u8,
                rate: (rate * 1000.0).round() as u32,
            }),
        Some("audio/mpeg") => Some(Encoding::Mp3 { kbps: 320 }),
        _ => None,
    };
    let grant = Grant {
        url: url.to_owned(),
        format,
        encoding,
        duration: answer["duration"].as_u64().map(Duration::from_secs),
    };
    let granted = Granted {
        format,
        blob: answer["blob"].as_str().map(str::to_owned),
    };
    Ok(Some((grant, granted)))
}

/// Whether a flag is set, as Qobuz writes it either as a boolean or as a number.
fn truthy(flag: &Value) -> bool {
    flag.as_bool()
        .or_else(|| flag.as_u64().map(|number| number != 0))
        .unwrap_or(false)
}

/// The entry ids of every row of `rows` that holds one of `track_ids`.
fn entries_of(rows: &[Value], track_ids: &[String]) -> Vec<String> {
    let wanted: HashSet<&str> = track_ids.iter().map(String::as_str).collect();
    rows.iter()
        .filter(|row| wire::id(&row["id"]).is_some_and(|id| wanted.contains(id.as_str())))
        .filter_map(|row| wire::id(&row["playlist_track_id"]))
        .collect()
}

/// An id Qobuz wants as a number in a report.
fn number(id: &str) -> Result<u64> {
    id.parse()
        .with_context(|| format!("qobuz ids are numbers, not {id:?}"))
}

/// A stable id for one play, made from its blob and when it started, shaped as a version 4
/// UUID the way Qobuz's own players send one.
fn context_uuid(blob: &str, started: u64) -> String {
    let mut digest = Md5::digest(format!("{blob}{started}").as_bytes());
    digest[6] = (digest[6] & 0x0f) | 0x40;
    digest[8] = (digest[8] & 0x3f) | 0x80;
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

fn iso_8601(seconds: u64) -> String {
    i64::try_from(seconds)
        .ok()
        .and_then(|seconds| jiff::Timestamp::from_second(seconds).ok())
        .unwrap_or(jiff::Timestamp::UNIX_EPOCH)
        .to_string()
}

/// A search that failed, the failure standing for every kind.
fn failed(error: &anyhow::Error) -> Found {
    let error = || anyhow!("{error:#}");
    Found {
        tracks: Err(error()),
        albums: Err(error()),
        playlists: Err(error()),
        artists: Err(error()),
        mixed: None,
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use serde_json::json;

    use super::*;
    use crate::api::tests::{Server, api, query};

    fn client(server: &Server) -> QobuzClient {
        QobuzClient::new(api(server), UserProfile::default())
    }

    #[tokio::test]
    async fn steps_down_past_refused_formats_and_never_takes_a_preview() {
        let server = Server::start(vec![
            (
                404,
                json!({"status": "error", "code": 404, "message": "not found"}),
            ),
            (
                200,
                json!({"url": "https://cdn.test/preview", "sample": true, "restrictions": [{"code": "FormatRestrictedByFormatAvailability"}]}),
            ),
            (
                200,
                json!({"url": "https://cdn.test/full", "format_id": 6, "mime_type": "audio/flac", "bit_depth": 16, "sampling_rate": 44.1, "duration": 200, "blob": "b"}),
            ),
        ]);
        let client = client(&server);
        let grant = client.grant("99", Quality::HiRes).await.unwrap();
        assert_eq!(grant.url, "https://cdn.test/full");
        assert_eq!(
            grant.encoding,
            Some(Encoding::Flac {
                depth: 16,
                rate: 44_100
            })
        );
        assert_eq!(grant.duration, Some(Duration::from_secs(200)));
        let formats: Vec<String> = server
            .sent()
            .iter()
            .map(|sent| query(sent)["format_id"].clone())
            .collect();
        assert_eq!(formats, ["27", "7", "6"]);
    }

    #[tokio::test]
    async fn an_account_without_a_plan_is_unsubscribed() {
        let server = Server::start(vec![(
            200,
            json!({"url": "https://cdn.test/preview", "sample": true, "restrictions": [{"code": "UserUncredentialed"}]}),
        )]);
        let error = client(&server)
            .grant("99", Quality::Lossless)
            .await
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<Unsubscribed>(),
            Some(&Unsubscribed { upgrade: UPGRADE })
        );
        assert_eq!(server.sent().len(), 1);
    }

    #[tokio::test]
    async fn a_refused_token_stops_at_once() {
        let server = Server::start(vec![(
            401,
            json!({"status": "error", "code": 401, "message": "User authentication is required."}),
        )]);
        let error = client(&server)
            .grant("99", Quality::HiRes)
            .await
            .unwrap_err();
        assert!(error.is::<api::Expired>());
        assert_eq!(server.sent().len(), 1);
    }

    #[tokio::test]
    async fn a_track_only_previewed_everywhere_is_missing() {
        let preview = json!({"url": "https://cdn.test/preview", "sample": true});
        let server = Server::start(vec![(200, preview.clone()), (200, preview)]);
        let error = client(&server)
            .grant("99", Quality::Lossless)
            .await
            .unwrap_err();
        assert!(error.is::<Missing>());
    }

    #[test]
    fn refuses_a_stream_that_is_not_https() {
        assert!(read_grant(&json!({"url": "http://cdn.test/full"}), 6).is_err());
    }

    #[tokio::test]
    async fn reports_only_streams_it_granted() {
        let server = Server::start(vec![
            (
                200,
                json!({"url": "https://cdn.test/full", "format_id": 27, "blob": "the-blob"}),
            ),
            (200, json!({"status": "success"})),
            (200, json!({"status": "success"})),
        ]);
        let client = client(&server);
        // nothing granted yet, so nothing is sent
        client.report_play("99", None).await.unwrap();
        assert!(server.sent().is_empty());
        client.grant("99", Quality::HiRes).await.unwrap();
        client.report_play("99", None).await.unwrap();
        let stream = Stream {
            track_id: "99".into(),
            context: None,
            started: SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000),
            ended: SystemTime::now(),
            played: Duration::from_secs(95),
            stretches: Vec::new(),
            began: music::Cause::Listener,
            stopped: music::Cause::Finished,
            shuffle: false,
        };
        client.streamed(stream).await.unwrap();
        let sent = server.sent();
        assert_eq!(sent.len(), 3);
        assert!(sent[1].starts_with("POST /track/reportStreamingStart "));
        assert!(sent[1].contains("format_id%22%3A27"));
        assert!(sent[2].starts_with("POST /track/reportStreamingEndJson "));
        assert!(sent[2].contains(r#""blob":"the-blob""#));
        assert!(sent[2].contains(r#""duration":95"#));
        assert!(sent[2].contains("2023-11-14T22:13:20Z"));
    }

    #[test]
    fn removal_names_playlist_entries_rather_than_tracks() {
        let rows = vec![
            json!({"id": 1, "playlist_track_id": 100}),
            json!({"id": 2, "playlist_track_id": 200}),
            json!({"id": 1, "playlist_track_id": 300}),
        ];
        assert_eq!(entries_of(&rows, &["1".to_owned()]), ["100", "300"]);
        assert!(entries_of(&rows, &["9".to_owned()]).is_empty());
    }

    #[test]
    fn a_play_id_is_a_version_4_uuid() {
        let id = context_uuid("blob", 1);
        assert_eq!(id.len(), 36);
        assert_eq!(&id[14..15], "4");
        assert_eq!(id, context_uuid("blob", 1));
        assert_ne!(id, context_uuid("blob", 2));
    }

    #[tokio::test]
    async fn one_search_fills_every_kind() {
        let server = Server::start(vec![(
            200,
            json!({
                "tracks": {"items": [{"id": 1, "title": "Song", "album": {"id": "a", "title": "Album"}}]},
                "albums": {"items": [{"id": "a", "title": "Album", "artist": {"id": 3, "name": "Artist"}}]},
                "artists": {"items": [{"id": 3, "name": "Artist"}]},
                "playlists": {"items": [{"id": 5, "name": "List", "owner": {"id": 42, "name": "me"}}]}
            }),
        )]);
        let found = client(&server).search_all("song").await;
        assert_eq!(found.tracks.unwrap().len(), 1);
        assert_eq!(found.albums.unwrap().len(), 1);
        assert_eq!(found.artists.unwrap().len(), 1);
        assert!(found.playlists.unwrap()[0].owned);
        assert_eq!(server.sent().len(), 1);
        assert!(!query(&server.sent()[0]).contains_key("type"));
    }

    #[test]
    fn no_plan_is_unsubscribed_even_without_a_sample_flag() {
        let answer = json!({"restrictions": [{"code": "UserUncredentialed"}]});
        let error = read_grant(&answer, 27).err().unwrap();
        assert!(error.is::<Unsubscribed>());
        let with_url =
            json!({"url": "https://cdn.test/x", "restrictions": [{"code": "UserUncredentialed"}]});
        assert!(read_grant(&with_url, 27).is_err());
    }

    #[test]
    fn a_sample_written_as_a_number_is_still_a_preview() {
        let answer = json!({"url": "https://cdn.test/preview", "sample": 1});
        assert!(read_grant(&answer, 6).unwrap().is_none());
    }

    #[test]
    fn a_grant_without_a_format_is_at_the_format_asked_for() {
        let (grant, granted) = read_grant(&json!({"url": "https://cdn.test/full"}), 7)
            .unwrap()
            .unwrap();
        assert_eq!(grant.format, 7);
        assert_eq!(granted.format, 7);
    }

    #[tokio::test]
    async fn a_renewal_asks_for_the_granted_format_alone_and_keeps_the_first_blob() {
        let server = Server::start(vec![
            (
                200,
                json!({"url": "https://cdn.test/a", "format_id": 6, "blob": "first"}),
            ),
            (
                200,
                json!({"url": "https://cdn.test/b", "format_id": 6, "blob": "second"}),
            ),
            (200, json!({"url": "https://cdn.test/c", "format_id": 5})),
        ]);
        let client = client(&server);
        let grant = client.grant("99", Quality::Lossless).await.unwrap();
        assert_eq!(
            client.renew("99", &grant).await.unwrap(),
            "https://cdn.test/b"
        );
        // a renewal granted at another format is another file, which a range cannot continue
        assert!(client.renew("99", &grant).await.is_err());
        let formats: Vec<String> = server
            .sent()
            .iter()
            .map(|sent| query(sent)["format_id"].clone())
            .collect();
        assert_eq!(formats, ["6", "6", "6"]);
        assert_eq!(client.granted("99").unwrap().blob.as_deref(), Some("first"));
    }

    #[test]
    fn a_format_written_as_text_is_read() {
        let (grant, _) = read_grant(&json!({"url": "https://cdn.test/x", "format_id": "5"}), 6)
            .unwrap()
            .unwrap();
        assert_eq!(grant.format, 5);
    }

    #[tokio::test]
    async fn a_renewal_in_another_codec_is_refused_even_without_a_format() {
        let server = Server::start(vec![
            (
                200,
                json!({"url": "https://cdn.test/a", "format_id": 6, "mime_type": "audio/flac", "bit_depth": 16, "sampling_rate": 44.1}),
            ),
            (
                200,
                json!({"url": "https://cdn.test/b", "mime_type": "audio/mpeg"}),
            ),
        ]);
        let client = client(&server);
        let grant = client.grant("99", Quality::Lossless).await.unwrap();
        assert!(client.renew("99", &grant).await.is_err());
    }

    #[tokio::test]
    async fn a_play_is_reported_with_the_blob_it_started_under() {
        let server = Server::start(vec![
            (
                200,
                json!({"url": "https://cdn.test/a", "format_id": 27, "blob": "first"}),
            ),
            (200, json!({"status": "success"})),
            (
                200,
                json!({"url": "https://cdn.test/b", "format_id": 6, "blob": "second"}),
            ),
            (200, json!({"status": "success"})),
        ]);
        let client = client(&server);
        client.grant("99", Quality::HiRes).await.unwrap();
        client.report_play("99", None).await.unwrap();
        // the listener changes quality mid-song, so the same track is granted again
        client.grant("99", Quality::Lossless).await.unwrap();
        let stream = Stream {
            track_id: "99".into(),
            context: None,
            started: SystemTime::UNIX_EPOCH,
            ended: SystemTime::now(),
            played: Duration::from_secs(30),
            stretches: Vec::new(),
            began: music::Cause::Listener,
            stopped: music::Cause::Skipped,
            shuffle: false,
        };
        client.streamed(stream).await.unwrap();
        let sent = server.sent();
        assert!(sent[3].contains(r#""blob":"first""#));
    }
}
