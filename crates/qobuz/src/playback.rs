//! Playback for Qobuz: what [`engine`] needs that is Qobuz's own.
//!
//! A Qobuz stream is one FLAC or MP3 file behind a signed url, so it plays like any other file.
//! A seek past what has arrived starts a second download near the target through a
//! [`ranged::File`], and a url that runs out part way is asked for again.
//!
//! Qobuz tracks are never kept: no shelf, so nothing of a stream reaches the vault, the cache
//! or a download, and every play asks Qobuz for the stream again. What spools while a track
//! plays is sealed on disk.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use engine::{self, Fetch, Loudness};
use music::{Ask, Encoding, PlaybackFactory, TrackId};
use reqwest::header::HeaderMap;
use rodio::Source as _;
use sound::decode::{Decoded, Media};
use sound::ranged::{self, Address, Resuming};
use sound::stream::{self, Stream};

use crate::api::Expired;
use crate::client::{Grant, QobuzClient};
use crate::wire;

/// How long a stream's server may take to accept a connection, and to send the next bytes once
/// it has, matching the media client every other provider streams through.
const MEDIA_CONNECT: Duration = Duration::from_secs(5);
const MEDIA_STALL: Duration = Duration::from_secs(8);

/// How many redirects a stream may take, as reqwest allows by default.
const MEDIA_REDIRECTS: usize = 10;

/// How long a track may take to arrive as far as the preroll before its load fails.
const PRIMING: Duration = Duration::from_secs(20);

/// The most one Qobuz track may spool. 24-bit FLAC at 192 kHz runs to about 40 MB a minute, so
/// this holds more than an hour and a half of it. On a 32-bit target it is as much as a size
/// can count.
const SPOOL_CEILING: u64 = 4 * 1024 * 1024 * 1024;

/// A track arriving, and how long, how loud and in what format Qobuz says it is.
#[derive(Clone)]
pub struct Loaded {
    stream: Stream<Long>,
    /// What a seek past the download enters the file with. `None` for a format a seek cannot
    /// enter part way.
    file: Option<Arc<ranged::File<Long>>>,
    duration: Option<Duration>,
    loudness: Option<Loudness>,
    encoding: Option<Encoding>,
}

/// The body of a Qobuz track, taken as it comes but allowed to run as long as hi-res does.
struct Long;

/// What the shared engine is given: how to fetch a Qobuz track and open a decoder over it.
struct Qobuz {
    client: QobuzClient,
    /// The http client the track's bytes come through, which gives up on a stalled request
    /// sooner than the api client does.
    media: reqwest::Client,
}

/// What a download asks Qobuz for a fresh url of the file it is fetching, once the signed one
/// it holds has run out: the same track at the format it was granted.
struct Renewal {
    client: QobuzClient,
    id: String,
    grant: Grant,
}

impl stream::Body for Long {
    fn ceiling(&self) -> usize {
        usize::try_from(SPOOL_CEILING).unwrap_or(usize::MAX)
    }

    /// The stream is plain audio, so what spools to disk is sealed and never a file another
    /// program could play.
    fn confidential(&self) -> bool {
        true
    }
}

#[async_trait]
impl ranged::Renew for Renewal {
    async fn url(&self) -> Result<(String, HeaderMap)> {
        let url = self.client.renew(&self.id, &self.grant).await?;
        Ok((url, HeaderMap::new()))
    }
}

/// Starts a playback engine for a session, which is what a [`music::ProviderSession`] hands
/// the app.
pub fn factory(client: QobuzClient) -> Arc<dyn PlaybackFactory> {
    let media = media().unwrap_or_else(|error| {
        log::warn!("qobuz: cannot build the media client, streaming through another: {error:#}");
        ranged::media("qobuz", || client.http().clone())
    });
    engine::factory(move |_| Qobuz {
        client: client.clone(),
        media: media.clone(),
    })
}

impl Qobuz {
    /// Starts the download of `url` and waits for the preroll.
    async fn arrive(
        &self,
        id: &str,
        url: String,
        renewal: Arc<Renewal>,
    ) -> Result<(Stream<Long>, Option<Arc<ranged::File<Long>>>)> {
        let address = Address::new("qobuz", self.media.clone(), url.clone());
        let body = Resuming::open(address.renewed(renewal.clone())).await?;
        let total = body.total();
        let stream = Stream::pulling(body, total, Long).primed().await?;
        let media = self.media.clone();
        let reach = ranged::Reach::new("qobuz", id, move |_| {
            let address = Address::new("qobuz", media.clone(), url.clone());
            (address.renewed(renewal.clone()), Long)
        });
        let file = ranged::File::detect(&stream, reach);
        Ok((stream, file))
    }
}

#[async_trait]
impl Fetch for Qobuz {
    type Loaded = Loaded;

    fn name(&self) -> &'static str {
        "qobuz"
    }

    /// Asks for the chosen quality, or the best below it the account and the track allow, and
    /// reads the track's loudness beside it, so neither round trip waits on the other. The
    /// download then waits only for the preroll, and for that no longer than `PRIMING`.
    async fn load(&self, track: &TrackId, ask: Ask) -> Result<Loaded> {
        let id = track.require_provider()?;
        let (grant, listing) = tokio::join!(
            self.client.grant(id, ask.quality),
            self.client.track_value(id)
        );
        let grant = grant?;
        let listing = listing
            .inspect_err(|error| log::debug!("qobuz: no loudness for {id}: {error:#}"))
            .ok();
        log::info!("qobuz: {id} streams as {:?}", grant.encoding);
        let renewal = Arc::new(Renewal {
            client: self.client.clone(),
            id: id.to_owned(),
            grant: grant.clone(),
        });
        let url = grant.url.clone();
        let (stream, file) = tokio::time::timeout(PRIMING, self.arrive(id, url, renewal))
            .await
            .context("the qobuz track did not start arriving in time")??;
        let listed = listing.as_ref();
        Ok(Loaded {
            stream,
            file,
            duration: grant.duration.or_else(|| {
                listed
                    .and_then(|listing| listing["duration"].as_u64())
                    .map(Duration::from_secs)
            }),
            loudness: listed.and_then(wire::loudness),
            encoding: grant.encoding,
        })
    }

    fn length(&self, loaded: &Loaded) -> Option<Duration> {
        loaded.duration
    }

    fn loudness(&self, loaded: &Loaded) -> Option<Loudness> {
        loaded.loudness
    }

    fn encoding(&self, loaded: &Loaded) -> Option<Encoding> {
        loaded.encoding
    }

    /// A track that failed because Qobuz refused the session is the listener having to sign
    /// in again, not the track being unplayable.
    fn gated(&self, error: &anyhow::Error) -> bool {
        error.is::<Expired>()
    }

    async fn downloaded(&self, loaded: &Loaded) {
        loaded.stream.finished().await;
    }

    /// A track fetched ahead whose download broke cannot play in full, so the engine fetches it
    /// again when it is wanted rather than playing the opening and ending early.
    fn spoiled(&self, loaded: &Loaded) -> bool {
        loaded.stream.failed().is_some()
    }

    fn progress(&self, loaded: &Loaded) -> Option<f32> {
        let total = loaded.stream.total().filter(|total| *total > 0)?;
        Some(loaded.stream.arrived() as f32 / total as f32)
    }

    /// Every seek opens a second decoder, so a seek past the download can open it over a
    /// download started near the target.
    fn reopen_to_seek(&self) -> bool {
        true
    }

    fn open(&self, track: &TrackId, loaded: &Loaded, at: Duration) -> Option<Decoded> {
        self.open_near(track, loaded, at).map(|(source, _)| source)
    }

    /// Builds a decoder placed at `at`. A file still arriving whose format allows it is entered
    /// part way, so a position past the download waits for one short stretch, never for the way
    /// there. An MP3 entered that way starts where its bitrate places it rather than at `at`.
    /// Otherwise the decoder opens seekable over the whole stream and is moved, which waits for
    /// the bytes at `at`.
    fn open_near(
        &self,
        track: &TrackId,
        loaded: &Loaded,
        at: Duration,
    ) -> Option<(Decoded, Duration)> {
        let id = track.provider()?;
        let stream = &loaded.stream;
        let entered = loaded
            .file
            .as_ref()
            .zip(loaded.duration)
            .and_then(|(file, length)| {
                file.enter(stream, length, at, |reader| {
                    ranged::forward("qobuz", id, reader)
                })
            });
        if let Some((decoder, start)) = entered {
            return Some((Decoded::new(decoder), start));
        }
        let mut decoder = file_decoder(id, stream)?;
        log::debug!(
            "playback: {id} decodes at {} Hz, {} channels",
            decoder.sample_rate(),
            decoder.channels()
        );
        if at.is_zero() {
            return Some((
                Decoded::trimmed(decoder, Duration::ZERO, None),
                Duration::ZERO,
            ));
        }
        if let Err(error) = decoder.try_seek(at) {
            log::warn!(
                "playback: cannot start the qobuz track {id} at {}s: {error}",
                at.as_secs()
            );
            return None;
        }
        Some((Decoded::trimmed(decoder, Duration::ZERO, None), at))
    }
}

/// The http client a stream's bytes come through. A signed url is a credential, so it never
/// rides along as a `Referer`, and a redirect off https is not followed.
fn media() -> Result<reqwest::Client> {
    let redirects = reqwest::redirect::Policy::custom(|attempt| {
        match attempt.url().scheme() == "https" && attempt.previous().len() < MEDIA_REDIRECTS {
            true => attempt.follow(),
            false => attempt.stop(),
        }
    });
    music::tls::preconfigure(reqwest::Client::builder())
        .connect_timeout(MEDIA_CONNECT)
        .read_timeout(MEDIA_STALL)
        .referer(false)
        .redirect(redirects)
        .build()
        .context("cannot build the qobuz media client")
}

/// A seekable decoder over the whole of a track.
fn file_decoder(id: &str, stream: &Stream<Long>) -> Option<rodio::Decoder<'static, Media>> {
    let builder = rodio::Decoder::builder()
        .with_data(Media::new(stream.reader()))
        .with_seekable(true);
    let builder = match stream.total() {
        Some(total) => builder.with_byte_len(total),
        None => builder,
    };
    builder
        .build()
        .inspect_err(|error| log::warn!("playback: cannot decode the qobuz track {id}: {error}"))
        .ok()
}
