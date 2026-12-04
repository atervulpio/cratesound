//! On-demand metadata reading for the Info panel, and the online lookup
//! it offers when a file's own tags are incomplete.
//!
//! Nothing in this module is ever consulted by `library.rs` to build,
//! group, or sort the collection — it exists purely so a track's own
//! tags and technical details can be *displayed*, and so missing ones
//! can be *looked up* online, without either ever feeding back into the
//! library's structure. Writing anything to disk is entirely
//! `tag_fill.rs`'s job, and only ever happens after an explicit,
//! separately confirmed user action.

use anyhow::{anyhow, Result};
use gstreamer as gst;
use gstreamer_pbutils::prelude::DiscovererStreamInfoExt;
use gstreamer_pbutils::Discoverer;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Clone, Default)]
pub struct TrackInfo {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub date: Option<String>,
    pub genre: Option<String>,
    pub bitrate_bps: Option<u32>,
    pub sample_rate_hz: Option<u32>,
    pub bit_depth: Option<u32>,
    pub codec: Option<String>,
    pub duration: Option<Duration>,
    pub cover: Option<Vec<u8>>,
    /// Anything else found, as raw key/value strings, for a generic
    /// "other metadata" section in the UI.
    pub other: Vec<(String, String)>,
}

/// Inspects a single file. Runs GStreamer's Discoverer synchronously
/// with a timeout — call this off the UI thread.
pub fn read_track_info(path: &Path) -> Result<TrackInfo> {
    gst::init().ok();
    let uri = glib::filename_to_uri(path, None).map_err(|e| anyhow!(e.to_string()))?;
    let discoverer = Discoverer::new(gst::ClockTime::from_seconds(10)).map_err(|e| anyhow!("failed to create discoverer: {e}"))?;
    let info = discoverer.discover_uri(&uri).map_err(|e| anyhow!("discovery failed: {e}"))?;

    let mut out = TrackInfo { duration: info.duration().map(|d| Duration::from_nanos(d.nseconds())), ..Default::default() };

    if let Some(audio) = info.audio_streams().into_iter().next() {
        out.sample_rate_hz = Some(audio.sample_rate());
        out.bit_depth = if audio.depth() > 0 { Some(audio.depth()) } else { None };
        out.bitrate_bps = if audio.bitrate() > 0 { Some(audio.bitrate()) } else { None };
        if let Some(caps) = audio.caps() {
            if let Some(s) = caps.structure(0) {
                out.codec = Some(s.name().to_string());
            }
        }
    }

    if let Some(tags) = info.tags() {
        use gst::tags::*;
        out.title = tags.get::<Title>().map(|v| v.get().to_string());
        out.artist = tags.get::<Artist>().map(|v| v.get().to_string());
        out.album = tags.get::<Album>().map(|v| v.get().to_string());
        out.date = tags.get::<DateTime>().and_then(|v| v.get().to_iso8601_string().ok().map(|s| s.to_string())).or_else(|| {
            tags.get::<Date>().map(|v| {
                let d = v.get();
                // `{:?}` on the month would print the `DateMonth` enum's
                // own name, so a plain date tag would come out as
                // "2003-March-05" — an English month name wedged into
                // the middle of an ISO date, in whatever language the
                // rest of the panel happens to be showing. Numbered,
                // it matches the ISO-8601 string the branch above
                // produces, which is the whole point of having a
                // fallback.
                format!("{:04}-{:02}-{:02}", d.year(), month_number(d.month()), d.day())
            })
        });
        out.genre = tags.get::<Genre>().map(|v| v.get().to_string());

        if let Some(img) = tags.get::<Image>() {
            if let Some(buf) = img.get().buffer() {
                if let Ok(map) = buf.map_readable() {
                    out.cover = Some(map.as_slice().to_vec());
                }
            }
        }

        for tag_name in ["comment", "composer", "album-artist", "track-number", "album-volume-count"] {
            if let Some(v) = tags.generic(tag_name) {
                out.other.push((tag_name.to_string(), format!("{v:?}")));
            }
        }
    }

    Ok(out)
}

/// A `glib::DateMonth` as its ISO month number. `BadMonth` — the value
/// glib uses for "not set or not valid" — becomes 0, which reads as
/// obviously wrong rather than silently claiming January.
fn month_number(month: glib::DateMonth) -> u32 {
    match month {
        glib::DateMonth::January => 1,
        glib::DateMonth::February => 2,
        glib::DateMonth::March => 3,
        glib::DateMonth::April => 4,
        glib::DateMonth::May => 5,
        glib::DateMonth::June => 6,
        glib::DateMonth::July => 7,
        glib::DateMonth::August => 8,
        glib::DateMonth::September => 9,
        glib::DateMonth::October => 10,
        glib::DateMonth::November => 11,
        glib::DateMonth::December => 12,
        _ => 0,
    }
}

/// Whatever an online lookup could find for an album, purely for display
/// (or, with explicit confirmation, for `tag_fill.rs` to write into a
/// file). Never fed into `library.rs`'s own grouping or sorting.
///
/// **No country.** It would name nothing true: an album as a whole has no one country, and what iTunes calls country
/// is the shop's.
#[derive(Debug, Clone, Default)]
pub struct OnlineReleaseInfo {
    pub cover: Option<Vec<u8>>,
    pub release_date: Option<String>,
    /// Who answered, as the window names it: one service, or both when the
    /// date is MusicBrainz's and the cover iTunes' (`combined`).
    pub source: &'static str,
}

fn http_agent() -> ureq::Agent {
    // MusicBrainz rejects requests with a generic or missing User-Agent
    // under its usage policy; this one names the program and its
    // version, and no home page: an address given is one that has to be
    // true.
    ureq::AgentBuilder::new().timeout(std::time::Duration::from_secs(10)).user_agent(&format!("cratesound/{}", env!("CARGO_PKG_VERSION"))).build()
}

/// Looks an album up online and pulls its cover art: MusicBrainz plus
/// the Cover Art Archive first (free, public, no API key), falling back
/// to the iTunes Search API (also free, no key, no registration — the
/// only other major catalog sharing that property, which is why it's
/// the one fallback rather than several) when MusicBrainz has no match,
/// or no cover for the match it did find; then the date stays
/// MusicBrainz's (`combined`).
///
/// This function only ever returns data; callers decide what to do with
/// it. Most just display it. `tag_fill.rs` is the one exception — with
/// an explicit, separately confirmed action, it writes what comes back
/// here into a file, never overwriting a tag or picture the file
/// already has. **So a wrong answer here is written for good**, and an
/// answer is taken only when both its artist and its title are the ones
/// asked for (`same_name`); no answer is better than somebody else's.
pub fn fetch_online_release_info(artist: &str, album: &str) -> Result<OnlineReleaseInfo> {
    if artist.trim().is_empty() || album.trim().is_empty() {
        return Err(anyhow!("no artist/album to search for"));
    }
    combined(fetch_from_musicbrainz(artist, album), || fetch_from_itunes(artist, album))
}

/// MusicBrainz's answer when it has the cover; else iTunes' cover, with MusicBrainz's date when MusicBrainz
/// found the album (when it first came out, not the edition iTunes sells); else whichever answered.
fn combined(musicbrainz: Result<OnlineReleaseInfo>, itunes: impl FnOnce() -> Result<OnlineReleaseInfo>) -> Result<OnlineReleaseInfo> {
    if musicbrainz.as_ref().is_ok_and(|info| info.cover.is_some()) {
        return musicbrainz;
    }
    match (musicbrainz, itunes()) {
        (Ok(mb), Ok(it)) => Ok(OnlineReleaseInfo { release_date: mb.release_date.or(it.release_date), cover: it.cover, source: "MusicBrainz, iTunes" }),
        (Err(_), Ok(it)) => Ok(it),
        (mb, Err(e)) => {
            crate::trace(&format!("  {e}"));
            mb
        }
    }
}

/// A name as it is compared: letters and digits only, in lower case, so
/// "OK Computer" and "OK computer", or "Mezzanine" and "Mezzanine
/// (Remastered)" once one is inside the other, read as the same.
fn plain(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// Whether a catalog's name is the one asked for: the same once plain ("R.E.M." and "REM"), or one's words a run
/// of the other's ("Abbey Road" in "Abbey Road (Remastered)"). A word inside a word is another name: "Load" is not
/// in "Reload", nor "Air" in "Fairport Convention".
fn same_name(theirs: &str, wanted: &str) -> bool {
    let words = |s: &str| s.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase).collect::<Vec<_>>();
    let holds = |long: &[String], short: &[String]| !short.is_empty() && long.windows(short.len()).any(|run| run == short);
    let (a, b) = (words(theirs), words(wanted));
    !plain(theirs).is_empty() && !plain(wanted).is_empty() && (plain(theirs) == plain(wanted) || holds(&a, &b) || holds(&b, &a))
}

/// Of the answers whose artist and title are the ones asked for, the one
/// whose title is exactly the one asked for, else the first that holds it
/// or is held by it. The catalogs' own order decides among equals.
fn pick<'a>(results: &'a [serde_json::Value], artist: &str, album: &str, artist_of: impl Fn(&serde_json::Value) -> String, title_key: &str) -> Option<&'a serde_json::Value> {
    let matching = || results.iter().filter(|r| same_name(&artist_of(r), artist) && r[title_key].as_str().is_some_and(|title| same_name(title, album)));
    matching().find(|r| r[title_key].as_str().map(plain) == Some(plain(album))).or_else(|| matching().next())
}

/// **The album, not one edition of it.** A release group is the album
/// as a whole: its date is when it first came out, and the Cover Art
/// Archive keeps one front for it. A search for releases answers with
/// editions, whichever the search ranks first, each with that edition's
/// date and that edition's sleeve: asked of the services themselves,
/// "Aja" comes back as the Mobile Fidelity reissue of 1988 with its gold
/// "Original Master Recording" sleeve, and "Always Outnumbered, Never
/// Outgunned" as an edition with no picture, though the album has one.
fn fetch_from_musicbrainz(artist: &str, album: &str) -> Result<OnlineReleaseInfo> {
    let agent = http_agent();
    let album = crate::naming::tidy(album);

    let query = format!("artist:\"{}\" AND releasegroup:\"{}\"", sanitize_query(artist), sanitize_query(&album));
    let request = agent.get("https://musicbrainz.org/ws/2/release-group/").query("query", &query).query("fmt", "json").query("limit", "10");
    let search: serde_json::Value = call_with_retry(request).map_err(|e| anyhow!("MusicBrainz request failed: {e}"))?.into_json()?;

    let credited = |group: &serde_json::Value| group["artist-credit"].as_array().map(|credit| credit.iter().map(|c| format!("{}{}", c["name"].as_str().unwrap_or(""), c["joinphrase"].as_str().unwrap_or(""))).collect()).unwrap_or_default();
    // **An album before a single of the same name.** "Aja" is both, and
    // the search ranks the single first: a group with no picture at all.
    // The search's own order is kept among each kind.
    let mut groups = search["release-groups"].as_array().cloned().unwrap_or_default();
    groups.sort_by_key(|g| g["primary-type"].as_str() != Some("Album"));
    for g in &groups {
        crate::trace(&format!("  MusicBrainz: {} {:?} by {:?}, {:?}, score {}", g["id"].as_str().unwrap_or(""), g["title"].as_str().unwrap_or(""), credited(g), g["primary-type"].as_str(), g["score"]));
    }
    let group = pick(&groups, artist, &album, credited, "title").ok_or_else(|| anyhow!("no matching album found on MusicBrainz"))?;

    let mut out = OnlineReleaseInfo { release_date: group["first-release-date"].as_str().filter(|d| !d.is_empty()).map(str::to_string), cover: None, source: "MusicBrainz / Cover Art Archive" };

    if let Some(mbid) = group["id"].as_str() {
        // The 1200-pixel copy the Archive keeps of every front, not the
        // upload itself: "OK Computer"'s is a 4000 × 4000 scan of 13.5 MB,
        // and a fill writes the cover into every track of the album.
        let cover_url = format!("https://coverartarchive.org/release-group/{mbid}/front-1200");
        match call_with_retry(agent.get(&cover_url)) {
            Ok(resp) => out.cover = read_cover_body(resp),
            Err(e) => crate::trace(&format!("  Cover Art Archive, {cover_url}: {e}")),
        }
        // No cover art on the Archive for a given album is common and
        // not an error — `out` still carries whatever else was found.
    }

    Ok(out)
}

/// The same shape of lookup against Apple's iTunes Search API — no key,
/// no registration, same as MusicBrainz. See `fetch_online_release_info`
/// for when this gets tried and why the two results aren't merged.
///
/// **The album's title is held too, not only its artist.** The first
/// result by the artist is not enough: asked for "The Dark Side of the
/// Moon", iTunes can answer with "The Wall" first, and that sleeve would
/// be written into the files.
fn fetch_from_itunes(artist: &str, album: &str) -> Result<OnlineReleaseInfo> {
    let agent = http_agent();
    let album = crate::naming::tidy(album);

    let term = format!("{artist} {album}");
    let request = agent.get("https://itunes.apple.com/search").query("term", &term).query("media", "music").query("entity", "album").query("limit", "10");
    let search: serde_json::Value = call_with_retry(request).map_err(|e| anyhow!("iTunes request failed: {e}"))?.into_json()?;

    let artist_of = |r: &serde_json::Value| r["artistName"].as_str().unwrap_or("").to_string();
    let results = search["results"].as_array().map(Vec::as_slice).unwrap_or_default();
    for r in results {
        crate::trace(&format!("  iTunes: {:?} by {:?}", r["collectionName"].as_str().unwrap_or(""), artist_of(r)));
    }
    let result = pick(results, artist, &album, artist_of, "collectionName").ok_or_else(|| anyhow!("no matching album found on iTunes"))?;

    let mut out = OnlineReleaseInfo {
        // iTunes returns a full ISO-8601 timestamp where MusicBrainz
        // returns a plain date — trimmed here so either source looks
        // the same to callers and to the file's own Year tag.
        release_date: result["releaseDate"].as_str().map(|d| d.split('T').next().unwrap_or(d).to_string()),
        cover: None,
        source: "iTunes",
    };

    if let Some(artwork_url) = result["artworkUrl100"].as_str() {
        // The search response only ever links a 100x100 thumbnail; this
        // is the standard way to get a full-resolution image from the
        // same URL — swap the pixel-size segment for a larger one.
        if let Some(hi_res_url) = full_size_cover_url(artwork_url) {
            if let Ok(resp) = call_with_retry(agent.get(&hi_res_url)) {
                out.cover = read_cover_body(resp);
            }
        }
    }

    Ok(out)
}

/// The full picture's address for iTunes' thumbnail: the same address with its size changed. One without the
/// thumbnail's size is changed into nothing, so no cover is taken rather than the thumbnail.
fn full_size_cover_url(artwork_url: &str) -> Option<String> {
    artwork_url.contains("100x100bb").then(|| artwork_url.replace("100x100bb", "1200x1200bb"))
}

/// Reads a cover image response into memory, up to a ceiling.
///
/// `read_to_end` on a response body is unbounded: how much it allocates
/// is decided by the far end, not by this process. A cover is a JPEG or
/// PNG of a record sleeve — twenty megabytes is already far past
/// anything real — and a whole-library tag fill runs this once per
/// track, so a server answering with something enormous, by fault or
/// otherwise, must not be able to grow this process without limit.
///
/// An image that hits the ceiling is discarded rather than embedded
/// half-read: a truncated picture written into somebody's music file
/// would be worse than none.
fn read_cover_body(response: ureq::Response) -> Option<Vec<u8>> {
    // The ceiling on a downloaded cover, 20 MiB: a guard against a runaway
    // response, not a measured figure.
    const MAX_COVER_BYTES: u64 = 20 * 1024 * 1024;
    let mut bytes = Vec::new();
    let mut reader = response.into_reader().take(MAX_COVER_BYTES + 1);
    if reader.read_to_end(&mut bytes).is_err() {
        return None;
    }
    if bytes.is_empty() {
        return None;
    }
    if bytes.len() as u64 > MAX_COVER_BYTES {
        eprintln!("cratesound: ignoring a cover image larger than {MAX_COVER_BYTES} bytes");
        return None;
    }
    Some(bytes)
}

/// MusicBrainz's Lucene-style query syntax treats double quotes and
/// backslashes specially; they're stripped rather than escaped, since
/// artist/album names containing them are rare and this is a
/// best-effort lookup, not a precise database query.
fn sanitize_query(s: &str) -> String {
    s.chars().filter(|c| *c != '"' && *c != '\\').collect()
}

/// Retries a request once, after a short pause, when the server answers
/// that it failed itself (5xx): MusicBrainz's public API is often briefly
/// overloaded, and the archive.org servers the Cover Art Archive sends
/// each picture from can answer 500 to one cover in four asked within
/// one hour, and serve the same cover on the next asking. A 4xx
/// is about the request, and retrying cannot fix it.
/// `ureq::Error` is a large enum (it carries a whole `Response` in its
/// `Status` variant), so it is boxed here to keep the `Result` small —
/// this function's value is returned up through several layers.
fn call_with_retry(request: ureq::Request) -> std::result::Result<ureq::Response, Box<ureq::Error>> {
    match request.clone().call() {
        Err(ureq::Error::Status(500..=599, _)) => {
            std::thread::sleep(std::time::Duration::from_millis(1500));
            request.call().map_err(Box::new)
        }
        other => other.map_err(Box::new),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A plain `Date` tag is rendered with the month as a number, not
    /// as the enum's own debug name — "2003-March-05" — which is neither
    /// ISO-8601 nor in the display language, and would disagree with the
    /// `DateTime` branch right above it that produces a proper ISO
    /// string.
    #[test]
    fn a_month_renders_as_its_iso_number_not_its_english_name() {
        assert_eq!(month_number(glib::DateMonth::January), 1);
        assert_eq!(month_number(glib::DateMonth::March), 3);
        assert_eq!(month_number(glib::DateMonth::December), 12);
        assert_eq!(month_number(glib::DateMonth::BadMonth), 0, "an unset month should read as obviously wrong, not as January");
        assert_eq!(format!("{:04}-{:02}-{:02}", 2003, month_number(glib::DateMonth::March), 5), "2003-03-05");
    }

    /// An answer is taken only when its artist and its title are both the
    /// ones asked for, and an exact title before one that only holds it.
    #[test]
    fn an_answer_by_another_artist_or_of_another_album_is_not_taken() {
        let results: Vec<serde_json::Value> = serde_json::from_str(
            r#"[{"artistName": "Somebody Else", "collectionName": "Aja"},
                {"artistName": "Pink Floyd", "collectionName": "The Wall"},
                {"artistName": "Pink Floyd", "collectionName": "The Dark Side of the Moon (2011 Remaster)"},
                {"artistName": "Pink Floyd", "collectionName": "The Dark Side of the Moon"},
                {"artistName": "Steely Dan", "collectionName": "Aja"}]"#,
        )
        .unwrap();
        let artist_of = |r: &serde_json::Value| r["artistName"].as_str().unwrap_or("").to_string();
        let title = |artist: &str, album: &str| pick(&results, artist, album, artist_of, "collectionName").map(|r| r["collectionName"].as_str().unwrap().to_string());
        assert_eq!(title("Pink Floyd", "The Dark Side of the Moon").as_deref(), Some("The Dark Side of the Moon"), "the exact title before the one that holds it, and never The Wall");
        assert_eq!(title("pink floyd", "Dark Side of the Moon").as_deref(), Some("The Dark Side of the Moon (2011 Remaster)"), "with no exact title, the first that holds it");
        assert_eq!(title("Steely Dan", "Aja").as_deref(), Some("Aja"), "not Somebody Else's Aja");
        assert!(title("Pink Floyd", "Animals").is_none(), "an album the catalog did not answer with is nobody's");
        assert!(title("\u{41a}\u{438}\u{43d}\u{43e}", "Aja").is_none(), "nobody matches, so nothing is taken");
        assert!(title("", "Aja").is_none());
    }

    /// A name holds another only as whole words in a run: "Reload" is not
    /// "Load", nor "Fairport Convention" "Air". Names that differ only in
    /// their marks ("R.E.M." and "REM") are still one name.
    #[test]
    fn a_name_inside_another_word_is_another_name() {
        assert!(!same_name("Reload", "Load"), "Metallica's Reload is not Load");
        assert!(!same_name("Load", "Reload"));
        assert!(!same_name("Fairport Convention", "Air"), "Air is not inside Fairport Convention");
        assert!(!same_name("Airbag", "Air"));
        assert!(same_name("Abbey Road (Remastered)", "Abbey Road"));
        assert!(same_name("The Dark Side of the Moon (2011 Remaster)", "Dark Side of the Moon"));
        assert!(same_name("OK computer", "OK Computer"));
        assert!(same_name("R.E.M.", "REM"), "the same letters once the marks are gone");
        assert!(same_name("AC/DC", "AC/DC"));
        assert!(same_name("\u{41a}\u{438}\u{43d}\u{43e}", "\u{41a}\u{438}\u{43d}\u{43e}"));
        assert!(!same_name("", "Aja"));
        assert!(!same_name("Aja", ""));
        assert!(!same_name("Moon Safari", "Safari Moon"), "the words in their own order");
    }

    /// iTunes links a 100-pixel thumbnail; the full picture is the same
    /// address with its size changed. An address without that size is not
    /// changed into anything, and gives no cover rather than the thumbnail.
    #[test]
    fn a_thumbnail_is_never_taken_for_the_cover() {
        assert_eq!(full_size_cover_url("https://is1.mzstatic.com/image/thumb/Music/x/100x100bb.jpg").as_deref(), Some("https://is1.mzstatic.com/image/thumb/Music/x/1200x1200bb.jpg"));
        assert_eq!(full_size_cover_url("https://is1.mzstatic.com/image/thumb/Music/x/60x60bb.jpg"), None);
    }

    /// MusicBrainz knows when an album first came out; iTunes answers with
    /// the edition it sells. When MusicBrainz found the album but has no
    /// picture, its date stays and iTunes gives only the cover.
    #[test]
    fn the_first_release_date_stays_when_the_cover_comes_from_itunes() {
        let musicbrainz = OnlineReleaseInfo { release_date: Some("1997-05-21".into()), cover: None, source: "MusicBrainz / Cover Art Archive" };
        let itunes = || Ok(OnlineReleaseInfo { release_date: Some("2009-01-01".into()), cover: Some(vec![1, 2, 3]), source: "iTunes" });
        let both = combined(Ok(musicbrainz), itunes).unwrap();
        assert_eq!(both.release_date.as_deref(), Some("1997-05-21"));
        assert_eq!(both.cover.as_deref(), Some(&[1u8, 2, 3][..]));

        let found_nothing = || Err(anyhow!("no matching album found on MusicBrainz"));
        let from_itunes = combined(found_nothing(), itunes).unwrap();
        assert_eq!(from_itunes.release_date.as_deref(), Some("2009-01-01"), "with no MusicBrainz match, iTunes' date is the only one");

        let with_cover = OnlineReleaseInfo { release_date: Some("1997-05-21".into()), cover: Some(vec![9]), source: "MusicBrainz / Cover Art Archive" };
        let asked = std::cell::Cell::new(false);
        let mb_whole = combined(Ok(with_cover), || {
            asked.set(true);
            itunes()
        })
        .unwrap();
        assert_eq!(mb_whole.cover.as_deref(), Some(&[9u8][..]));
        assert!(!asked.get(), "iTunes is not asked when MusicBrainz has the cover");

        let nothing_anywhere = combined(found_nothing(), found_nothing);
        assert!(nothing_anywhere.is_err());
    }

    /// **The lookup asked of the services themselves**, with names as album
    /// folders often carry them. Ignored, because it reaches the network, and
    /// nothing here does that unless asked:
    ///
    ///     COVERS_TO=<folder> cargo test --release online_lookup -- --ignored --nocapture
    ///
    /// Prints who answered, the date and the cover's size for each, and
    /// writes each cover into `COVERS_TO`, so a person can look at what
    /// would go into the files; `CRATESOUND_TRACE=1` adds every answer
    /// the services gave and every refusal.
    #[test]
    #[ignore]
    fn online_lookup_asked_of_the_services() {
        let records = [
            ("Massive Attack", "1998 - Mezzanine"),
            ("Steely Dan", "Aja"),
            ("Radiohead", "OK Computer [CAT 02]"),
            ("Pink Floyd", "The Dark Side of the Moon"),
            ("The Prodigy", "2004 - Always Outnumbered, Never Outgunned [ABCD 123]"),
            // Kino, "Gruppa krovi", as a folder names it.
            ("\u{41a}\u{438}\u{43d}\u{43e}", "\u{413}\u{440}\u{443}\u{43f}\u{43f}\u{430} \u{43a}\u{440}\u{43e}\u{432}\u{438}"),
            ("Rosal\u{ed}a", "El Mal Querer"),
            ("Boards of Canada", "Geogaddi"),
            ("Nobody At All Zzq", "No Such Record Qqx"),
        ];
        let to = std::env::var_os("COVERS_TO").map(std::path::PathBuf::from);
        for (i, (artist, album)) in records.iter().enumerate() {
            match fetch_online_release_info(artist, album) {
                Ok(info) => {
                    let cover = info.cover.as_ref().map(|c| format!("{} KB", c.len() / 1024)).unwrap_or_else(|| "none".into());
                    println!("{artist} / {album}: {} | date {:?} | cover {cover}", info.source, info.release_date);
                    if let (Some(dir), Some(bytes)) = (&to, &info.cover) {
                        std::fs::write(dir.join(format!("{i}.img")), bytes).unwrap();
                    }
                }
                Err(e) => println!("{artist} / {album}: nothing: {e}"),
            }
            std::thread::sleep(std::time::Duration::from_millis(1100));
        }
    }
}
