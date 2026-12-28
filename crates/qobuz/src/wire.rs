//! Qobuz's JSON read into Sonora's models. Every reader takes the raw `Value` and answers `None`
//! for an entry that lacks what a row cannot do without, such as an id or a title, so one odd
//! entry drops out of a listing instead of failing it.

use std::time::Duration;

use engine::Loudness;
use music::{
    Album, ArtistRef, CoverOrigin, CoverSize, Credit, CreditSection, Genre, ItemId, Playlist,
    ReleaseDate, ReleaseType, SavedArtist, Track, TrackId, TrackMeta, UserProfile, escape,
};
use serde_json::Value;

/// The host every cover Qobuz hands out lives on.
const IMAGES: &str = "https://static.qobuz.com/images/";

/// The sides Qobuz's image server keeps a cover at, smallest first, by the suffix it names
/// each with. `org` is the original upload.
const COVER_SIDES: [(u32, &str); 3] = [(50, "50"), (230, "230"), (600, "600")];

/// An id Qobuz writes as a number in one answer and a string in another.
pub(crate) fn id(value: &Value) -> Option<String> {
    match value {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// The text of a field, trimmed, with the HTML references some titles carry decoded. `None`
/// when it is missing or blank.
pub(crate) fn text(value: &Value) -> Option<String> {
    let text = value.as_str()?.trim();
    (!text.is_empty()).then(|| escape::unescape(text).into_owned())
}

/// A title with its version, as Qobuz shows it: `Title (Version)`. The version is kept apart
/// so a list can draw it fainter.
fn titled(value: &Value) -> Option<(String, Option<String>)> {
    let title = text(&value["title"]).or_else(|| text(&value["name"]))?;
    let version = text(&value["version"]).filter(|version| !title.contains(version.as_str()));
    match version {
        Some(version) => {
            let subtitle = format!("({version})");
            Some((format!("{title} {subtitle}"), Some(subtitle)))
        }
        None => Some((title, None)),
    }
}

/// Whether a user record's plan streams full tracks at any quality. A free account's plan lists
/// nothing it may do.
pub(crate) fn streams(user: &Value) -> bool {
    let plan = &user["credential"]["parameters"];
    ["lossy_streaming", "lossless_streaming", "hires_streaming"]
        .iter()
        .any(|right| plan[right].as_bool().unwrap_or(false))
}

pub(crate) fn profile(user: &Value) -> Option<UserProfile> {
    let id = id(&user["id"])?;
    let display_name = text(&user["display_name"])
        .or_else(|| text(&user["login"]))
        .unwrap_or_else(|| id.clone());
    Some(UserProfile {
        id,
        display_name,
        avatar: text(&user["avatar"]).filter(|url| url.starts_with("https://")),
    })
}

fn artist_ref(value: &Value) -> Option<ArtistRef> {
    Some(ArtistRef {
        name: text(&value["name"])?,
        id: id(&value["id"]).map(ItemId::provider),
        channel: false,
    })
}

/// Who an album is credited to: its main artists when the album lists them with roles, else
/// its one `artist`.
fn album_artists(album: &Value) -> Vec<ArtistRef> {
    let main: Vec<ArtistRef> = album["artists"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|artist| {
            artist["roles"].as_array().is_none_or(|roles| {
                roles
                    .iter()
                    .any(|role| role.as_str() == Some("main-artist"))
            })
        })
        .filter_map(artist_ref)
        .collect();
    match main.is_empty() {
        true => artist_ref(&album["artist"]).into_iter().collect(),
        false => main,
    }
}

fn names(artists: &[ArtistRef]) -> String {
    artists
        .iter()
        .map(|artist| artist.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// The cover of an album at its largest listed side, which is what lists ask for and shrink.
fn album_cover(album: &Value) -> Option<String> {
    let image = &album["image"];
    ["large", "small", "thumbnail"]
        .into_iter()
        .find_map(|size| text(&image[size]))
}

fn release_date(value: &Value) -> Option<ReleaseDate> {
    let dates = &value["dates"];
    [
        &value["release_date_original"],
        &value["release_date_stream"],
        &value["release_date_download"],
        &dates["original"],
        &dates["stream"],
        &dates["download"],
    ]
    .into_iter()
    .find_map(|date| date.as_str().and_then(ReleaseDate::parse))
}

/// What kind of release Qobuz files an album as. It spells EPs several ways, all starting so.
fn release_type(album: &Value) -> ReleaseType {
    let kind = album["release_type"]
        .as_str()
        .or_else(|| album["product_type"].as_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match kind.as_str() {
        "single" => ReleaseType::Single,
        "compilation" | "bestof" => ReleaseType::Compilation,
        kind if kind.starts_with("ep") => ReleaseType::Ep,
        _ => ReleaseType::Album,
    }
}

pub(crate) fn album(value: &Value) -> Option<Album> {
    let id = id(&value["id"])?;
    let (name, _) = titled(value)?;
    let artist_refs = album_artists(value);
    let release_date = release_date(value);
    let cover = album_cover(value);
    Some(Album {
        id: ItemId::provider(id),
        name,
        artists: names(&artist_refs),
        artist_refs,
        cover_large: cover
            .as_deref()
            .and_then(|url| cover_at(url, CoverSize::Large)),
        cover,
        release_type: release_type(value),
        year: release_date.map_or(0, |date| date.year() as i32),
        track_count: count(&value["tracks_count"]).max(count(&value["track_count"])),
        release_date,
        label: text(&value["label"]["name"]).unwrap_or_default(),
        copyrights: text(&value["copyright"]).into_iter().collect(),
        added_at: value["favorited_at"].as_i64(),
    })
}

/// A track, with `album` standing in for the album an album's own listing leaves off each of
/// its tracks.
pub(crate) fn track(value: &Value, album: Option<&Value>) -> Option<Track> {
    let track_id = id(&value["id"])?;
    let (name, subtitle) = titled(value)?;
    let on = match &value["album"] {
        Value::Object(_) => &value["album"],
        _ => album.unwrap_or(&Value::Null),
    };
    let album_refs = album_artists(on);
    let artist_refs = match artist_ref(&value["performer"]) {
        Some(performer) => vec![performer],
        None => Some(album_artists(value))
            .filter(|artists| !artists.is_empty())
            .unwrap_or_else(|| album_refs.clone()),
    };
    let streamable = value["streamable"]
        .as_bool()
        .or_else(|| value["rights"]["streamable"].as_bool())
        .unwrap_or(true);
    // a radio says where a track stands on its album one level further in
    let placed = &value["physical_support"];
    let mut track = Track {
        id: Some(TrackId::Provider(track_id)),
        name,
        playable: streamable,
        artists: names(&artist_refs).into(),
        artist_refs: artist_refs.into(),
        album: text(&on["title"]).unwrap_or_default().into(),
        album_artist: names(&album_refs).into(),
        album_id: id(&on["id"]).map(ItemId::provider),
        cover: album_cover(on).map(Into::into),
        duration: Duration::from_secs(value["duration"].as_u64().unwrap_or(0)),
        added_at: value["favorited_at"]
            .as_i64()
            .or_else(|| value["created_at"].as_i64()),
        release_date: release_date(value).or_else(|| release_date(on)),
        explicit: value["parental_warning"].as_bool().unwrap_or(false),
        track_number: count(&value["track_number"]).max(count(&placed["track_number"])),
        disc_number: count(&value["media_number"])
            .max(count(&placed["media_number"]))
            .max(1),
        genres: text(&on["genre"]["name"]).into_iter().collect(),
        meta: TrackMeta {
            isrc: text(&value["isrc"]),
            work: text(&value["work"]),
            ..TrackMeta::default()
        }
        .into(),
        ..Track::default()
    };
    if let Some(subtitle) = subtitle {
        track.mark_subtitle(&subtitle);
    }
    Some(track)
}

/// How loud Qobuz measured a track, from the ReplayGain its listing carries.
pub(crate) fn loudness(track: &Value) -> Option<Loudness> {
    let info = &track["audio_info"];
    let gain = info["replaygain_track_gain"].as_f64()?;
    let peak = info["replaygain_track_peak"]
        .as_f64()
        .map(|peak| peak as f32);
    Some(Loudness::replay_gain(gain as f32, peak))
}

pub(crate) fn saved_artist(value: &Value) -> Option<SavedArtist> {
    Some(SavedArtist {
        id: ItemId::provider(id(&value["id"])?),
        name: text(&value["name"])?,
        cover: artist_picture(value, false),
        added_at: value["favorited_at"].as_i64(),
    })
}

/// An artist's portrait: the largest Qobuz keeps when `large`, else one that suits a list.
pub(crate) fn artist_picture(artist: &Value, large: bool) -> Option<String> {
    let image = &artist["image"];
    let sizes: &[&str] = match large {
        true => &["mega", "extralarge", "large", "medium", "small"],
        false => &["large", "extralarge", "medium", "mega", "small"],
    };
    sizes
        .iter()
        .find_map(|size| text(&image[*size]))
        .or_else(|| text(&artist["picture"]))
}

/// An artist's biography as plain text, without the HTML Qobuz writes it in.
pub(crate) fn biography(artist: &Value) -> Option<String> {
    let biography = &artist["biography"];
    // read raw, since the markup's own references are decoded once its tags are gone
    let raw = |field: &str| {
        biography[field]
            .as_str()
            .filter(|text| !text.trim().is_empty())
    };
    let html = raw("content").or_else(|| raw("summary"))?;
    let plain = plain_text(html);
    (!plain.is_empty()).then_some(plain)
}

pub(crate) fn playlist(value: &Value, user_id: &str) -> Option<Playlist> {
    let id = id(&value["id"])?;
    let owner = &value["owner"];
    let owner_id = id_text(&owner["id"]);
    let owned = !user_id.is_empty() && owner_id == user_id;
    let cover = ["image_rectangle", "images300", "images150", "images"]
        .into_iter()
        .find_map(|field| value[field].as_array()?.iter().find_map(text))
        .or_else(|| text(&value["image"]["rectangle"]));
    let rights = &value["rights"];
    Some(Playlist {
        id: ItemId::provider(id),
        name: text(&value["name"])?,
        owner: text(&owner["name"]).unwrap_or_default(),
        owner_id,
        owned,
        collaborative: truthy(&value["is_collaborative"]) || truthy(&rights["collaborative"]),
        public: truthy(&value["is_public"]) || truthy(&rights["public"]),
        cover,
        cover_origin: CoverOrigin::Provider,
        track_count: count(&value["tracks_count"]),
        modified_at: value["updated_at"].as_i64(),
        ..Playlist::default()
    })
}

pub(crate) fn genre(value: &Value) -> Option<Genre> {
    Some(Genre {
        id: ItemId::provider(id(&value["id"])?),
        name: text(&value["name"])?,
        cover: None,
    })
}

/// Everyone credited on a track, from the `performers` line Qobuz writes as
/// `Name, Role, Role - Name, Role`.
pub(crate) fn credits(track: &Value) -> Vec<Credit> {
    let Some(line) = track["performers"].as_str() else {
        return Vec::new();
    };
    line.split(" - ")
        .flat_map(|person| {
            let mut parts = person
                .split(',')
                .map(str::trim)
                .filter(|part| !part.is_empty());
            let name = parts.next().map(|name| escape::unescape(name).into_owned());
            let roles: Vec<String> = parts.map(role).collect();
            name.into_iter().flat_map(move |name| {
                roles.clone().into_iter().map(move |role| Credit {
                    name: name.clone(),
                    section: Some(CreditSection::of(&role)),
                    role,
                    id: None,
                })
            })
        })
        .collect()
}

/// A role as Qobuz spells it, made readable: `MainArtist` reads `Main artist`, while a role
/// already spaced or in capitals, such as `Background Vocals` or `DJ`, stays as it is.
fn role(raw: &str) -> String {
    let mut spaced = String::with_capacity(raw.len() + 4);
    let mut previous: Option<char> = None;
    for character in raw.chars() {
        let joined = previous.is_some_and(char::is_lowercase) && character.is_uppercase();
        match joined {
            true => {
                spaced.push(' ');
                spaced.extend(character.to_lowercase());
            }
            false => spaced.push(character),
        }
        previous = Some(character);
    }
    Credit::role_name(&spaced)
}

/// The same Qobuz cover at `size`, worked out from its url alone. Qobuz names each size of a
/// cover by a suffix, so `…_230.jpg` is the 230 pixel copy and `…_org.jpg` the original.
pub(crate) fn cover_at(url: &str, size: CoverSize) -> Option<String> {
    let suffix = match size {
        CoverSize::Large => "600",
        CoverSize::Full => "org",
    };
    resized(url, suffix)
}

/// A smaller copy of a Qobuz cover that still covers `edge` pixels. `None` for a url Qobuz's
/// image server did not hand out, or one already no bigger than that.
pub(crate) fn thumbnail_at(url: &str, edge: u32) -> Option<String> {
    let (_, current) = cover_suffix(url)?;
    let current = match current {
        "org" | "max" => u32::MAX,
        side => side.parse().ok()?,
    };
    let (_, suffix) = COVER_SIDES
        .into_iter()
        .find(|(side, _)| *side >= edge)
        .filter(|(side, _)| *side < current)?;
    resized(url, suffix)
}

fn resized(url: &str, suffix: &str) -> Option<String> {
    let (stem, _) = cover_suffix(url)?;
    Some(format!("{stem}_{suffix}.jpg"))
}

/// A cover url split at its size suffix, as `(…/0060254728812, "600")`.
fn cover_suffix(url: &str) -> Option<(&str, &str)> {
    if !url.starts_with(IMAGES) {
        return None;
    }
    let stem = url.strip_suffix(".jpg")?;
    let (stem, suffix) = stem.rsplit_once('_')?;
    let known =
        suffix == "org" || suffix == "max" || COVER_SIDES.iter().any(|(_, side)| *side == suffix);
    known.then_some((stem, suffix))
}

/// The items of a paged listing, such as `{"tracks": {"items": [...], "total": 9}}`, and the
/// total it says it holds.
pub(crate) fn page<'a>(answer: &'a Value, key: &str) -> (&'a [Value], Option<usize>) {
    let listing = &answer[key];
    let items = listing["items"].as_array().map_or(&[][..], Vec::as_slice);
    let total = listing["total"].as_u64().map(|total| total as usize);
    (items, total)
}

/// Whether a flag is set, as Qobuz writes it either as a boolean or as a number.
pub(crate) fn truthy(flag: &Value) -> bool {
    flag.as_bool()
        .or_else(|| flag.as_u64().map(|number| number != 0))
        .unwrap_or(false)
}

fn count(value: &Value) -> u32 {
    value
        .as_u64()
        .map_or(0, |count| count.min(u64::from(u32::MAX)) as u32)
}

fn id_text(value: &Value) -> String {
    id(value).unwrap_or_default()
}

/// HTML reduced to its text: tags dropped, a paragraph or line break kept as a line break, and
/// character references decoded.
fn plain_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..open]);
        let Some(close) = rest[open..].find('>') else {
            rest = "";
            break;
        };
        let tag = rest[open + 1..open + close].trim_start_matches('/');
        let name = tag
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or_default();
        if name.eq_ignore_ascii_case("p") || name.eq_ignore_ascii_case("br") {
            out.push('\n');
        }
        rest = &rest[open + close + 1..];
    }
    out.push_str(rest);
    let decoded = escape::unescape(&out).into_owned();
    let lines: Vec<&str> = decoded.lines().map(str::trim).collect();
    let mut joined = String::with_capacity(decoded.len());
    let mut blank = true;
    for line in lines {
        match line.is_empty() {
            true if !blank => {
                joined.push_str("\n\n");
                blank = true;
            }
            true => {}
            false => {
                if !blank {
                    joined.push(' ');
                }
                joined.push_str(line);
                blank = false;
            }
        }
    }
    joined.trim().to_owned()
}

/// Shares one copy of the text a listing repeats on every row.
pub(crate) fn shared(mut tracks: Vec<Track>) -> Vec<Track> {
    music::share_text(&mut tracks);
    tracks
}

/// The cover a track list shows first, for a playlist that names none of its own.
pub(crate) fn first_cover(tracks: &[Track]) -> Option<String> {
    tracks
        .iter()
        .find_map(|track| track.cover.as_deref().map(str::to_owned))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn album_json() -> Value {
        json!({
            "id": "0060254728812",
            "title": "Random Access Memories",
            "version": "10th Anniversary Edition",
            "artist": {"id": 36819, "name": "Daft Punk"},
            "artists": [
                {"id": 36819, "name": "Daft Punk", "roles": ["main-artist"]},
                {"id": 1, "name": "Nile Rodgers", "roles": ["featured-artist"]}
            ],
            "image": {
                "small": "https://static.qobuz.com/images/covers/12/88/0060254728812_230.jpg",
                "large": "https://static.qobuz.com/images/covers/12/88/0060254728812_600.jpg"
            },
            "label": {"name": "Columbia"},
            "genre": {"name": "Electronic"},
            "release_date_original": "2013-05-17",
            "tracks_count": 22,
            "copyright": "(P) 2023 Daft Life",
            "release_type": "album"
        })
    }

    #[test]
    fn reads_an_album_with_its_main_artists_only() {
        let album = album(&album_json()).unwrap();
        assert_eq!(album.id, ItemId::provider("0060254728812"));
        assert_eq!(
            album.name,
            "Random Access Memories (10th Anniversary Edition)"
        );
        assert_eq!(album.artists, "Daft Punk");
        assert_eq!(album.year, 2013);
        assert_eq!(album.track_count, 22);
        assert_eq!(album.label, "Columbia");
        assert_eq!(
            album.cover_large.as_deref(),
            Some("https://static.qobuz.com/images/covers/12/88/0060254728812_600.jpg")
        );
    }

    #[test]
    fn an_album_track_takes_the_album_it_was_listed_under() {
        let entry = json!({
            "id": 19657078,
            "title": "Get Lucky",
            "version": "feat. Pharrell Williams",
            "performer": {"id": 36819, "name": "Daft Punk"},
            "duration": 369,
            "track_number": 8,
            "media_number": 1,
            "parental_warning": false,
            "streamable": true,
            "isrc": "USQX91300108"
        });
        let album = album_json();
        let track = track(&entry, Some(&album)).unwrap();
        assert!(track.has_id("19657078"));
        assert_eq!(
            track.title_parts(),
            ("Get Lucky ", "(feat. Pharrell Williams)")
        );
        assert_eq!(&*track.album, "Random Access Memories");
        assert_eq!(track.album_id, Some(ItemId::provider("0060254728812")));
        assert_eq!(&*track.artists, "Daft Punk");
        assert_eq!(track.duration, Duration::from_secs(369));
        assert_eq!(track.meta.isrc.as_deref(), Some("USQX91300108"));
        assert!(track.playable);
        assert!(track.cover.is_some());
    }

    #[test]
    fn a_track_qobuz_cannot_stream_is_not_playable() {
        let track = track(&json!({"id": 1, "title": "x", "streamable": false}), None).unwrap();
        assert!(!track.playable);
    }

    #[test]
    fn eps_are_spelled_several_ways() {
        for kind in ["ep", "epmini", "epSingle"] {
            assert_eq!(
                release_type(&json!({"release_type": kind})),
                ReleaseType::Ep
            );
        }
        assert_eq!(
            release_type(&json!({"product_type": "single"})),
            ReleaseType::Single
        );
        assert_eq!(release_type(&json!({})), ReleaseType::Album);
    }

    #[test]
    fn reads_the_performers_line_into_one_credit_per_role() {
        let track = json!({
            "performers": "Daft Punk, MainArtist - Thomas Bangalter, Composer, Producer - Nile Rodgers, Guitar"
        });
        let credits = credits(&track);
        let pairs: Vec<(&str, &str)> = credits
            .iter()
            .map(|credit| (credit.name.as_str(), credit.role.as_str()))
            .collect();
        assert_eq!(
            pairs,
            [
                ("Daft Punk", "Main artist"),
                ("Thomas Bangalter", "Composer"),
                ("Thomas Bangalter", "Producer"),
                ("Nile Rodgers", "Guitar"),
            ]
        );
        assert_eq!(credits[1].section(), CreditSection::Writing);
    }

    #[test]
    fn a_playlist_is_owned_by_the_account_that_made_it() {
        let value = json!({
            "id": 4242,
            "name": "Mine",
            "owner": {"id": 7, "name": "me"},
            "tracks_count": 3,
            "images300": ["https://static.qobuz.com/images/playlists/a.jpg"]
        });
        let mine = playlist(&value, "7").unwrap();
        assert!(mine.owned);
        assert!(mine.takes_tracks());
        assert_eq!(mine.track_count, 3);
        assert!(!playlist(&value, "8").unwrap().owned);
        assert!(!playlist(&value, "").unwrap().owned);
    }

    #[test]
    fn names_other_sizes_of_a_cover() {
        let cover = "https://static.qobuz.com/images/covers/12/88/0060254728812_600.jpg";
        assert_eq!(
            cover_at(cover, CoverSize::Full).as_deref(),
            Some("https://static.qobuz.com/images/covers/12/88/0060254728812_org.jpg")
        );
        assert_eq!(
            thumbnail_at(cover, 200).as_deref(),
            Some("https://static.qobuz.com/images/covers/12/88/0060254728812_230.jpg")
        );
        // never a bigger copy than the one asked about
        assert_eq!(thumbnail_at(cover, 900), None);
        assert_eq!(thumbnail_at("https://example.com/a_600.jpg", 50), None);
    }

    #[test]
    fn a_biography_loses_its_markup() {
        let artist =
            json!({"biography": {"content": "<p>First &amp; best.</p><p>Second<br/>line</p>"}});
        assert_eq!(
            biography(&artist).as_deref(),
            Some("First & best.\n\nSecond line")
        );
    }

    #[test]
    fn loudness_comes_from_replay_gain() {
        let track =
            json!({"audio_info": {"replaygain_track_gain": -9.0, "replaygain_track_peak": 0.98}});
        let loudness = loudness(&track).unwrap();
        assert_eq!(loudness, Loudness::replay_gain(-9.0, Some(0.98)));
        assert!(super::loudness(&json!({})).is_none());
    }

    #[test]
    fn roles_already_spaced_or_in_capitals_stay_as_they_are() {
        assert_eq!(role("MainArtist"), "Main artist");
        assert_eq!(role("Background Vocals"), "Background Vocals");
        assert_eq!(role("DJ"), "DJ");
    }

    #[test]
    fn escaped_angle_brackets_in_a_biography_are_text() {
        let artist = json!({"biography": {"content": "<p>Love &lt;3 music &amp;amp; more</p>"}});
        assert_eq!(
            biography(&artist).as_deref(),
            Some("Love <3 music &amp; more")
        );
    }
}
