//! Playback for Qobuz: what [`engine`] needs that is Qobuz's own.
//!
//! A Qobuz stream is one FLAC or MP3 file behind a signed url, so it plays like any other file.
//! A seek past what has arrived starts a second download near the target through a
//! [`ranged::File`], and a url that runs out part way is asked for again.
//!
//! A track that has arrived whole is kept in the vault, sealed the way every kept track is, and a
//! kept or downloaded one plays again without asking Qobuz for the stream. What spools while a
//! track plays is sealed on disk as well.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use engine::{self, Fetch, Loudness};
use music::vault::{Recording, Shelf};
use music::{Ask, Encoding, PlaybackFactory, Quality, TrackId};
use reqwest::header::HeaderMap;
use rodio::Source as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sound::decode::{self, Decoded, Media};
use sound::ranged::{self, Address, Resuming};
use sound::stream::{self, Stream};

use crate::api::Expired;
use crate::client::{Grant, QobuzClient};
use crate::wire;

/// How long a track may take to arrive as far as the preroll before its load fails.
const PRIMING: Duration = Duration::from_secs(20);

/// How long a track's own listing may take. It only adds how loud the track is, which is not
/// worth holding up the music for.
const LISTING: Duration = Duration::from_secs(3);

/// The most one Qobuz track may spool. 24-bit FLAC at 192 kHz runs to about 40 MB a minute, so
/// this holds more than an hour and a half of it. On a 32-bit target it is as much as a size
/// can count.
const SPOOL_CEILING: u64 = 4 * 1024 * 1024 * 1024;

/// A track arriving, and how long, how loud and in what format Qobuz says it is.
#[derive(Clone)]
pub struct Loaded {
    stream: Stream<Long>,
    /// What a seek past the download enters the file with. `None` for a track from the vault,
    /// which is whole, and for a format a seek cannot enter part way.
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
    /// Where played tracks are kept, so playing one again fetches nothing.
    shelf: Option<Shelf>,
}

/// What Qobuz said about a track, kept beside it in the vault.
#[derive(Serialize, Deserialize)]
struct Facts {
    /// The format the kept stream was granted at, which a report of a later play names.
    format: u64,
    duration_s: Option<u64>,
    lufs: Option<f32>,
    peak: Option<f32>,
    /// What Qobuz announced the stream as, for a file whose header does not say.
    encoding: Option<Encoding>,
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
    let media = ranged::media("qobuz", || client.http().clone());
    engine::factory(move |config| Qobuz {
        client: client.clone(),
        media: media.clone(),
        shelf: config.vault.as_ref().map(|vault| vault.shelf("qobuz")),
    })
}

impl Qobuz {
    /// The track from the vault, when it was kept at the level asked for.
    async fn recall(&self, id: &str, quality: Quality) -> Option<Loaded> {
        let kept = self.shelf.as_ref()?.find(id, quality.id()).await?;
        let facts = serde_json::from_slice::<Facts>(&kept.facts)
            .inspect_err(|error| {
                log::warn!("playback: the kept facts of {id} do not read: {error}")
            })
            .ok()?;
        let stream = Stream::pulling(kept.source, Some(kept.length), Long)
            .primed()
            .await
            .inspect_err(|error| log::warn!("playback: the kept copy of {id} broke: {error:#}"))
            .ok()?;
        log::debug!("playback: {id} started from the vault");
        self.client.recalled(id, facts.format);
        Some(Loaded {
            encoding: encoding(&stream, facts.encoding),
            stream,
            file: None,
            duration: facts.duration_s.map(Duration::from_secs),
            loudness: facts.lufs.map(|lufs| Loudness {
                lufs,
                peak: facts.peak,
            }),
        })
    }

    /// Starts the download of what `grant` is for and waits for the preroll. The track is kept at
    /// `quality` once all of it has arrived, with the loudness `heard` holds by then.
    async fn arrive(
        &self,
        id: &str,
        quality: Quality,
        grant: &Grant,
        heard: Arc<OnceLock<Loudness>>,
    ) -> Result<(Stream<Long>, Option<Arc<ranged::File<Long>>>)> {
        let url = grant.url.clone();
        let renewal = Arc::new(Renewal {
            client: self.client.clone(),
            id: id.to_owned(),
            grant: grant.clone(),
        });
        let address = Address::new("qobuz", self.media.clone(), url.clone());
        let body = Resuming::open(address.renewed(renewal.clone())).await?;
        let total = body.total();
        let body = match &self.shelf {
            Some(shelf) => {
                let grant = grant.clone();
                let facts = move || {
                    let heard = heard.get();
                    serde_json::to_vec(&Facts {
                        format: grant.format,
                        duration_s: grant.duration.map(|duration| duration.as_secs()),
                        lufs: heard.map(|loudness| loudness.lufs),
                        peak: heard.and_then(|loudness| loudness.peak),
                        encoding: grant.encoding,
                    })
                    .ok()
                };
                shelf.keep(id, quality.id(), facts, body)
            }
            None => Recording::through(body),
        };
        let stream = Stream::pulling(body, total, Long).primed().await?;
        let media = self.media.clone();
        let reach = ranged::Reach::new("qobuz", id, move |_| {
            let address = Address::new("qobuz", media.clone(), url.clone());
            (address.renewed(renewal.clone()), Long)
        });
        let file = ranged::File::detect(&stream, reach);
        Ok((stream, file))
    }

    /// The track's own listing, or `None` when it fails or takes longer than `LISTING`.
    async fn listing(&self, id: &str) -> Option<Value> {
        tokio::time::timeout(LISTING, self.client.track_value(id))
            .await
            .context("the listing took too long")
            .flatten()
            .inspect_err(|error| log::debug!("qobuz: no loudness for {id}: {error:#}"))
            .ok()
    }
}

#[async_trait]
impl Fetch for Qobuz {
    type Loaded = Loaded;

    fn name(&self) -> &'static str {
        "qobuz"
    }

    /// Asks for the chosen quality, or the best below it the account and the track allow, and
    /// starts the download, which is waited for only as far as the preroll and no longer than
    /// `PRIMING`. The track's loudness is read beside all of that, so it seldom adds to the wait
    /// and never by more than `LISTING`. A track in the vault needs none of it.
    async fn load(&self, track: &TrackId, ask: Ask) -> Result<Loaded> {
        let id = track.require_provider()?;
        if let Some(loaded) = self.recall(id, ask.quality).await {
            return Ok(loaded);
        }
        let heard = Arc::new(OnceLock::new());
        let start = async {
            let grant = self.client.grant(id, ask.quality).await?;
            let arriving = self.arrive(id, ask.quality, &grant, heard.clone());
            let (stream, file) = tokio::time::timeout(PRIMING, arriving)
                .await
                .context("the qobuz track did not start arriving in time")??;
            anyhow::Ok((grant, stream, file))
        };
        let listing = async {
            let listing = self.listing(id).await;
            if let Some(loudness) = listing.as_ref().and_then(wire::loudness) {
                heard.set(loudness).ok();
            }
            Ok(listing)
        };
        let ((grant, stream, file), listing) = tokio::try_join!(start, listing)?;
        let encoding = encoding(&stream, grant.encoding);
        log::info!("qobuz: {id} arrives as {encoding:?}");
        let listed = listing.as_ref();
        Ok(Loaded {
            stream,
            file,
            duration: grant.duration.or_else(|| {
                listed
                    .and_then(|listing| listing["duration"].as_u64())
                    .map(Duration::from_secs)
            }),
            loudness: heard.get().copied(),
            encoding,
        })
    }

    fn shelf(&self) -> Option<&Shelf> {
        self.shelf.as_ref()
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
            return Some((Decoded::new(decoder), Duration::ZERO));
        }
        if let Err(error) = decoder.try_seek(at) {
            log::warn!(
                "playback: cannot start the qobuz track {id} at {}s: {error}",
                at.as_secs()
            );
            return None;
        }
        Some((Decoded::new(decoder), at))
    }
}

/// How the stream is encoded. A FLAC file's own header says so, and what Qobuz `announced` with the
/// url stands in for a file that has none.
fn encoding(stream: &Stream<Long>, announced: Option<Encoding>) -> Option<Encoding> {
    stream
        .with(|_, spool| ranged::flac_format(spool))
        .flatten()
        .map(|(depth, rate)| Encoding::Flac { depth, rate })
        .or(announced)
}

/// A seekable decoder over the whole of a track.
fn file_decoder(id: &str, stream: &Stream<Long>) -> Option<rodio::Decoder<'static, Media>> {
    let builder = decode::builder()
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
