//! The music library model.
//!
//! The guiding rule for this whole module: the filesystem *is* the
//! database. Every `Artist`, `Album`, and `Track` is derived strictly
//! from directory and file names on disk — nothing here ever opens a
//! file to read its tags. That job belongs entirely to `metadata.rs`
//! and `tag_fill.rs`, and its results never feed back into how the
//! library is built, grouped, or sorted.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Extensions accepted into the library. Whether a given file actually
/// plays depends on the GStreamer plugins installed on the system, but
/// every one of these is at least worth listing.
pub const AUDIO_EXTENSIONS: &[&str] =
    &["flac", "mp3", "ogg", "oga", "opus", "aac", "m4a", "m4b", "wav", "wave", "aiff", "aif", "alac", "wv", "ape", "mpc", "dsf", "dff"];

pub fn is_audio_file(path: &Path) -> bool {
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) => AUDIO_EXTENSIONS.iter().any(|a| a.eq_ignore_ascii_case(ext)),
        None => false,
    }
}

const COVER_FILE_STEMS: &[&str] = &["cover", "folder", "album", "front"];
const COVER_FILE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png"];

/// Looks for a standalone cover image — `cover.jpg`, `folder.png`, and
/// so on — sitting directly in an album's own directory. This is checked
/// ahead of any picture embedded in a track's own tags everywhere the
/// application displays cover art, since a plain image file next to the
/// tracks is an extremely common way rips and reissues actually carry
/// artwork.
///
/// A plain filesystem scan, deliberately: no image decoding, no
/// dependency on the tag- or media-reading machinery elsewhere in the
/// project. Matched case-insensitively; if a folder somehow has more
/// than one candidate, the first name in `COVER_FILE_STEMS` order wins.
fn find_folder_cover(album_dir: &Path) -> Option<PathBuf> {
    let trace = std::env::var_os("CRATESOUND_TRACE").is_some();
    let entries: Vec<PathBuf> = match std::fs::read_dir(album_dir) {
        Ok(rd) => rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.is_file()).collect(),
        Err(e) => {
            if trace {
                eprintln!("cratesound trace: find_folder_cover({}) — could not read directory: {e}", album_dir.display());
            }
            return None;
        }
    };
    if trace {
        let names: Vec<String> = entries.iter().filter_map(|p| p.file_name().map(|n| n.to_string_lossy().to_string())).collect();
        eprintln!("cratesound trace: find_folder_cover({}) — {} file(s): {:?}", album_dir.display(), names.len(), names);
    }
    for stem in COVER_FILE_STEMS {
        for entry in &entries {
            let stem_matches = entry.file_stem().and_then(|s| s.to_str()).map(|s| s.eq_ignore_ascii_case(stem)).unwrap_or(false);
            let ext_matches = entry.extension().and_then(|e| e.to_str()).map(|e| COVER_FILE_EXTENSIONS.iter().any(|c| e.eq_ignore_ascii_case(c))).unwrap_or(false);
            if stem_matches && ext_matches {
                if trace {
                    eprintln!("cratesound trace: find_folder_cover — MATCHED {}", entry.display());
                }
                return Some(entry.clone());
            }
        }
    }
    if trace {
        eprintln!("cratesound trace: find_folder_cover({}) — no match among known names {:?}", album_dir.display(), COVER_FILE_STEMS);
    }
    None
}

/// The cover belonging to `track`: the image in the track's own folder,
/// or — when that folder is one disc of a multi-disc release — the
/// image at the release root above it.
///
/// A multi-disc set keeps its tracks in `CD1/`, `CD2/` and its
/// `cover.jpg` one level up, so the track's own folder is the wrong
/// place to look. Climbing unconditionally is wrong in the other
/// direction: for an ordinary album the folder above is the *artist*
/// folder, and every release by that artist would come out wearing
/// whatever image happens to sit there. So the climb happens only when
/// the folder is named like a disc, which is the same evidence a person
/// reads it by.
fn find_cover_for_track(track: &Path) -> Option<PathBuf> {
    let dir = track.parent()?;
    if let Some(found) = find_folder_cover(dir) {
        return Some(found);
    }
    let name = dir.file_name()?.to_string_lossy().to_string();
    if !looks_like_disc_folder(&name) {
        return None;
    }
    find_folder_cover(dir.parent()?)
}

/// **A track's cover, by one rule everywhere** (the tree, the bar, the Info panel, both fills): the picture in the album
/// folder the library files it under, else the one `find_cover_for_track` finds from the track's own folder.
pub fn cover_for(album_path: &Path, track: &Path) -> Option<PathBuf> {
    find_folder_cover(album_path).or_else(|| find_cover_for_track(track))
}

/// Whether a folder name says "this is one disc of a release, not a
/// release" — `CD1`, `CD 2`, `Disc 3`, `Disk-1`, `Side A`, `Part 2`.
///
/// The whole name has to be that and nothing else: a real album called
/// `Discovery` or `Sideshow` starts with the same letters and is not a
/// disc folder.
fn looks_like_disc_folder(name: &str) -> bool {
    const MARKERS: &[&str] = &["cd", "disc", "disk", "side", "part"];
    let lower = name.trim().to_lowercase();
    for marker in MARKERS {
        let Some(rest) = lower.strip_prefix(marker) else { continue };
        let rest = rest.trim_start_matches([' ', '-', '_', '.']);
        // Something must follow, and it must be short — a number or a
        // letter, the way discs and sides are actually labelled.
        if !rest.is_empty() && rest.chars().count() <= 3 && rest.chars().all(|c| c.is_alphanumeric()) {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, Default, PartialEq)]
pub enum TrackSource {
    #[default]
    File,
    /// Boundaries came from a `.cue` sheet. `start`/`end` are offsets
    /// into the physical file named on the owning `Track`; `end == None`
    /// means "play to the end of the file" (the sheet's final track).
    Cue { start: Duration, end: Option<Duration> },
}

/// A stable identity for one track, independent of its position in the
/// library tree. Used to remember "removed from library" exclusions and
/// to key the background duration cache. A bare path isn't quite enough
/// on its own, since several `Track`s can share one physical file when
/// they come from the same cue sheet — cue-sourced tracks are keyed by
/// path *and* start offset.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum TrackKey {
    File(#[serde(with = "crate::serde_path")] PathBuf),
    /// Start offset in whole milliseconds: precise enough to be unique
    /// per cue entry, and an integer round-trips through JSON more
    /// legibly than a serialized `Duration`.
    Cue(#[serde(with = "crate::serde_path")] PathBuf, u64),
}

#[derive(Debug, Clone)]
pub struct Track {
    /// For `TrackSource::File`, this path is the track's own identity.
    /// For `TrackSource::Cue`, it's the shared underlying file, so more
    /// than one `Track` can legitimately carry the same path here.
    pub path: PathBuf,
    /// For a plain file, its filename stem. For a cue-sheet entry, the
    /// sheet's own `TITLE` field — there's no per-track filename to draw
    /// from, so the next-most-direct source is the sheet itself, still a
    /// plain file sitting on disk, not an embedded tag.
    pub title: String,
    pub source: TrackSource,
}

impl Track {
    fn from_path(path: PathBuf) -> Self {
        let title = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| path.to_string_lossy().to_string());
        Track { path, title, source: TrackSource::File }
    }

    pub fn key(&self) -> TrackKey {
        match self.source {
            TrackSource::File => TrackKey::File(self.path.clone()),
            TrackSource::Cue { start, .. } => TrackKey::Cue(self.path.clone(), start.as_millis() as u64),
        }
    }

    /// `self.key() == *key`, without building a key to compare. Asked of
    /// every track in the library for each row the tree draws, twice,
    /// every half second while anything changes: building a key would
    /// copy a path for each track of a large library each time.
    pub fn has_key(&self, key: &TrackKey) -> bool {
        match (key, &self.source) {
            (TrackKey::File(path), TrackSource::File) => *path == self.path,
            (TrackKey::Cue(path, ms), TrackSource::Cue { start, .. }) => start.as_millis() as u64 == *ms && *path == self.path,
            _ => false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Album {
    /// The album folder's own name; none for the tracks lying loose in a folder with no album folder of their own,
    /// which have no album: the window says so in its own words, and nothing writes one into a file.
    pub name: Option<String>,
    pub path: PathBuf,
    pub tracks: Vec<Track>,
}

#[derive(Debug, Clone)]
pub struct Artist {
    /// The artist folder's own name; none for the tracks lying loose at a library root, which have no artist.
    pub name: Option<String>,
    pub path: PathBuf,
    pub albums: Vec<Album>,
}

impl Artist {
    pub fn track_count(&self) -> usize {
        self.albums.iter().map(|album| album.tracks.len()).sum()
    }

    /// The artist's real albums: the placeholder that holds tracks lying
    /// loose in the artist's folder is not one.
    pub fn album_count(&self) -> usize {
        self.albums.iter().filter(|album| album.name.is_some()).count()
    }
}

#[derive(Debug, Clone, Default)]
pub struct Library {
    /// Order albums chronologically rather than alphabetically. The
    /// year is taken from the folder name first — folder names are
    /// this application's source of truth and are present even when
    /// tags are not.
    pub sort_albums_by_year: bool,
    pub roots: Vec<PathBuf>,
    pub artists: Vec<Artist>,
    /// Tracks hidden from view via "Remove from Library". This never
    /// touches anything on disk; it's a filter re-applied on every
    /// rescan, persisted across sessions so a hidden track doesn't
    /// reappear on the next launch.
    pub excluded: HashSet<TrackKey>,
}

impl Library {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a root folder and rescans everything. The expected layout is
    /// `root/Artist/Album/Track.ext`; anything that doesn't fit — audio
    /// files directly under the root, or directly under an artist
    /// directory with no album level — is still picked up rather than
    /// silently dropped, in a group with no album (and at a root no artist)
    /// of its own (`Album::name`, `Artist::name`).
    ///
    /// Adding a folder un-hides everything under it, whether or not it
    /// was already a root.
    ///
    /// Adding a folder *is* the statement "I want this music", so
    /// carrying old "Remove from Library" marks into it contradicts the
    /// gesture: the folder would be added and come up empty, with
    /// nothing on screen explaining why. Un-hiding only when the folder
    /// was already a root would leave the way back open for one case and
    /// silently shut for the other — remove a folder, fix its tags, add
    /// it again, and it would stay empty.
    ///
    /// Deliberate removals still survive a restart: `restore_root`, not
    /// this, is what session restore calls.
    pub fn add_root(&mut self, root: PathBuf) {
        self.excluded.retain(|key| !key_is_under(key, &root));
        self.insert_root(root);
        self.rescan();
    }

    /// Puts a root back from saved session state, leaving hidden tracks
    /// hidden.
    ///
    /// Kept apart from `add_root` for one reason, and it is not a small
    /// one: session restore adds every saved root on launch, so if that
    /// path un-hid anything, every "Remove from Library" would quietly
    /// undo itself on the next start.
    pub fn restore_root(&mut self, root: PathBuf) {
        self.insert_root(root);
        self.rescan();
    }

    /// Adds `root` to the list, keeping the list free of folders that
    /// contain one another.
    ///
    /// Two roots where one sits inside the other scan the same files
    /// twice, and not merely twice — the shape depends on where the
    /// scan starts, so `/music` and `/music/Artist` produce the tracks
    /// once as `Artist → Album` and again as `Album → (no album)`, with
    /// the album's folder name standing in for an artist. Every count
    /// doubles, the tree grows a row that is not a thing, and "Remove
    /// from Library" on one copy leaves the other. Adding a folder
    /// already covered by a root above it is therefore a request to
    /// rescan, not a second root; adding one that contains existing
    /// roots takes over from them, since it covers everything they did.
    ///
    /// Kept for session restore too, so a list saved by an older
    /// version, which may hold folders inside one another, straightens
    /// itself out on the next launch.
    fn insert_root(&mut self, root: PathBuf) {
        if self.roots.iter().any(|existing| root.starts_with(existing)) {
            return;
        }
        self.roots.retain(|existing| !existing.starts_with(&root));
        self.roots.push(root);
    }

    /// Drops a folder from the library, along with any record of what
    /// was hidden inside it — a folder that is no longer part of the
    /// library has no business carrying "this track is hidden" marks
    /// into the next time it is added.
    pub fn remove_root(&mut self, root: &Path) {
        self.roots.retain(|r| r != root);
        self.excluded.retain(|key| !key_is_under(key, root));
        self.rescan();
    }

    /// Hides `keys` from the library view — never touches disk — and
    /// rescans so the change takes effect immediately.
    pub fn exclude_keys(&mut self, keys: impl IntoIterator<Item = TrackKey>) {
        self.excluded.extend(keys);
        self.rescan();
    }

    /// Rescans every root from scratch. Cheap enough to call on every
    /// filesystem-watcher event, since only directory listings are
    /// touched, never file contents.
    pub fn rescan(&mut self) {
        let mut artists: Vec<Artist> = Vec::new();
        for root in &self.roots {
            scan_root(root, &mut artists, &self.excluded);
        }
        for artist in &mut artists {
            if self.sort_albums_by_year {
                // Albums with no discoverable year sort after those
                // that have one, alphabetically among themselves,
                // rather than clumping at the front under "0".
                artist.albums.sort_by(|a, b| {
                    let ya = a.name.as_deref().and_then(crate::naming::any_year);
                    let yb = b.name.as_deref().and_then(crate::naming::any_year);
                    match (ya, yb) {
                        (Some(x), Some(y)) if x != y => x.cmp(&y),
                        (Some(_), None) => std::cmp::Ordering::Less,
                        (None, Some(_)) => std::cmp::Ordering::Greater,
                        _ => natural_cmp(named(&a.name), named(&b.name)),
                    }
                });
            } else {
                artist.albums.sort_by(|a, b| natural_cmp(named(&a.name), named(&b.name)));
            }
            for album in &mut artist.albums {
                // Sorted by each track's path *below the album folder*,
                // not by its bare filename: a multi-disc release keeps
                // its tracks in `CD1/`, `CD2/` subfolders, where the
                // filenames restart at 01 on every disc. Comparing
                // filenames alone interleaves the discs — disc two's
                // opener lands directly after disc one's. For an album
                // with no subfolders the relative path *is* the
                // filename, so nothing changes there.
                let album_path = album.path.clone();
                album.tracks.sort_by(|a, b| track_cmp_within(&album_path, a, b));
            }
        }
        artists.sort_by(|a, b| natural_cmp(named(&a.name), named(&b.name)));
        self.artists = artists;
    }

    pub fn total_tracks(&self) -> usize {
        self.artists.iter().map(Artist::track_count).sum()
    }

    /// Finds an artist by its directory path.
    ///
    /// Paths, not positions, are the stable identity here: `rescan`
    /// rebuilds `artists` wholesale on every filesystem event, so an
    /// index captured before a rescan addresses a different artist
    /// afterwards. `merge_or_push_artist` already treats the path as
    /// the identity when merging roots, so this matches how the library
    /// itself thinks about it.
    pub fn artist_at(&self, path: &Path) -> Option<&Artist> {
        self.artists.iter().find(|a| a.path == path)
    }

    /// Finds an album by its directory path, together with the artist
    /// it belongs to. See [`Library::artist_at`] on why this is by path.
    pub fn album_at(&self, path: &Path) -> Option<(&Artist, &Album)> {
        self.artists.iter().find_map(|artist| artist.albums.iter().find(|al| al.path == path).map(|album| (artist, album)))
    }

    /// Every track by the file it plays, for finding many at once — the
    /// Queue restored from a session, a playlist opened, files dropped on
    /// the window. `track_at` walks the whole library for one answer,
    /// and building each track's key as it goes; asked once per entry of
    /// a long Queue, that is the whole library times the Queue.
    pub fn by_file(&self) -> FileIndex<'_> {
        let mut index = FileIndex::new();
        for artist in &self.artists {
            for album in &artist.albums {
                for track in &album.tracks {
                    index.entry(track.path.as_path()).or_default().push((artist, album, track));
                }
            }
        }
        index
    }

    /// Finds a track by its stable [`TrackKey`], together with the
    /// album and artist it belongs to.
    ///
    /// A cue sheet produces several tracks sharing one file path, which
    /// is why the key — not the path — is the identity.
    pub fn track_at(&self, key: &TrackKey) -> Option<(&Artist, &Album, &Track)> {
        self.artists
            .iter()
            .find_map(|artist| artist.albums.iter().find_map(|album| album.tracks.iter().find(|t| t.has_key(key)).map(|track| (artist, album, track))))
    }
}

/// See [`Library::by_file`].
pub type FileIndex<'a> = HashMap<&'a Path, Vec<(&'a Artist, &'a Album, &'a Track)>>;

/// A one-line "Artist — Album — Track" label, for anywhere a flat list
/// needs to show a track without the tree's visual grouping — the
/// now-playing line, a saved playlist's own display text, and so on.
pub fn display_label(artist_name: &str, album_name: &str, track_title: &str) -> String {
    [artist_name, album_name, track_title].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" — ")
}

/// The same three parts `display_label` joins together, kept apart for
/// callers that want them separately — MPRIS metadata, and reconstructing
/// a queue from a saved session or an `.m3u` playlist, where only paths
/// are available and there's no guarantee the library has been (re)scanned
/// yet.
pub fn parts_from_path(path: &Path) -> (String, String, String) {
    let title = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let album = path.parent().and_then(|p| p.file_name()).map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let artist = path.parent().and_then(|p| p.parent()).and_then(|p| p.file_name()).map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    (artist, album, title)
}

fn key_is_under(key: &TrackKey, root: &Path) -> bool {
    match key {
        TrackKey::File(p) => p.starts_with(root),
        TrackKey::Cue(p, _) => p.starts_with(root),
    }
}

/// A track's path relative to the album folder it was found under —
/// `01 - Track.flac` for an ordinary album, `CD2/01 - Track.flac` for
/// one disc of a multi-disc release — as the name without its extension
/// and the extension. This is what tracks are ordered by, so discs stay
/// whole and in order.
///
/// The name first and the extension after it: compared whole, the dot
/// before the extension would count as a character, and `Album CD2.flac`
/// would come before `Album.flac`, `Intro (Reprise)` before `Intro`. Numbers
/// written as words after Disc, CD, Side and their kind count as
/// numbers: `Disc One`, `Disc Two`, `Disc Three`, and not One, Three,
/// Two.
fn track_sort_key(album_dir: &Path, t: &Track) -> (String, String) {
    let rel = match t.path.strip_prefix(album_dir) {
        Ok(rel) => rel.to_path_buf(),
        // Not under this album at all, which nothing in the scan
        // produces; the filename is still a better answer than a panic.
        Err(_) => t.path.file_name().map(PathBuf::from).unwrap_or_else(|| PathBuf::from(&t.title)),
    };
    let extension = rel.extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default();
    (spelled_numbers(&rel.with_extension("").to_string_lossy()), extension)
}

/// `Side Two` as `Side 2`: a number written as a word, after a word that
/// numbers the parts of a release. Words are runs of letters and digits;
/// what is between them is kept as it is.
fn spelled_numbers(text: &str) -> String {
    const PARTS: [&str; 7] = ["cd", "disc", "disk", "side", "part", "vol", "volume"];
    const NUMBERS: [&str; 20] = ["one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven", "twelve", "thirteen", "fourteen", "fifteen", "sixteen", "seventeen", "eighteen", "nineteen", "twenty"];
    let mut out = String::with_capacity(text.len());
    let mut previous = String::new();
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if !c.is_alphanumeric() {
            out.push(c);
            rest = &rest[c.len_utf8()..];
            continue;
        }
        let (word, after) = rest.split_at(rest.find(|c: char| !c.is_alphanumeric()).unwrap_or(rest.len()));
        let lower = word.to_lowercase();
        match NUMBERS.iter().position(|n| *n == lower) {
            Some(n) if PARTS.contains(&previous.as_str()) => out.push_str(&(n + 1).to_string()),
            _ => out.push_str(word),
        }
        previous = lower;
        rest = after;
    }
    out
}

/// Orders tracks by natural sort of that relative path; two names that
/// natural sort calls equal (`1.flac` and `01.flac`) by the path itself;
/// and cue-sheet siblings, which share one path, by where they start in
/// the file.
///
/// All three in one chain, so that it is one order. Asking "same file?"
/// first and natural sort otherwise is not an order at all once a cue
/// sheet's file and another file sort equal: the cue tracks would
/// compare unequal to each other and equal to the other file,
/// and a sort handed that may put them anywhere — newer Rust panics
/// outright on a comparator that is not a total order.
fn track_cmp_within(album_dir: &Path, a: &Track, b: &Track) -> Ordering {
    let ((a_name, a_extension), (b_name, b_extension)) = (track_sort_key(album_dir, a), track_sort_key(album_dir, b));
    natural_cmp(&a_name, &b_name).then_with(|| natural_cmp(&a_extension, &b_extension)).then_with(|| a.path.cmp(&b.path)).then_with(|| cue_start(a).cmp(&cue_start(b)))
}

fn cue_start(t: &Track) -> Duration {
    match t.source {
        TrackSource::Cue { start, .. } => start,
        TrackSource::File => Duration::ZERO,
    }
}

/// A name that begins with a dot is hidden, and hidden is not music: a
/// drive's `.Trash-1000/files/…` would bring deleted albums back as
/// artist `.Trash-1000`, and a copy from a Mac leaves `._01.flac` beside
/// every track, which would be listed as a track that does not play.
fn is_hidden(entry: &std::fs::DirEntry) -> bool {
    entry.file_name().as_encoded_bytes().first() == Some(&b'.')
}

/// What an entry is, following a symbolic link to what it points at.
///
/// `DirEntry::file_type` does not follow links, so a linked album
/// folder — a common way to put music from another disk into a library —
/// and a linked track are to it neither a folder nor a file, and would
/// be left out without a word. Following them cannot walk for ever: every scan
/// here stops at a fixed depth (`MAX_ALBUM_DEPTH`), wherever a link
/// points. A link to nothing is nothing.
fn kind_of(entry: &std::fs::DirEntry) -> Option<std::fs::FileType> {
    let file_type = entry.file_type().ok()?;
    if file_type.is_symlink() {
        std::fs::metadata(entry.path()).ok().map(|m| m.file_type())
    } else {
        Some(file_type)
    }
}

fn scan_root(root: &Path, artists: &mut Vec<Artist>, excluded: &HashSet<TrackKey>) {
    let Ok(top) = std::fs::read_dir(root) else { return };

    for entry in top.flatten().filter(|e| !is_hidden(e)) {
        let artist_path = entry.path();
        let Some(file_type) = kind_of(&entry) else { continue };
        if !file_type.is_dir() {
            continue; // picked up by the root-level scan below instead
        }

        let artist_name = entry.file_name().to_string_lossy().to_string();
        let mut albums: Vec<Album> = Vec::new();

        if let Ok(album_dirs) = std::fs::read_dir(&artist_path) {
            for album_entry in album_dirs.flatten().filter(|e| !is_hidden(e)) {
                let album_path = album_entry.path();
                if kind_of(&album_entry).is_some_and(|t| t.is_dir()) {
                    let album_name = album_entry.file_name().to_string_lossy().to_string();
                    let tracks = collect_tracks_within(&album_path, MAX_ALBUM_DEPTH, excluded);
                    if !tracks.is_empty() {
                        albums.push(Album { name: Some(album_name), path: album_path, tracks });
                    }
                }
            }
        }

        // Audio files (and any cue sheet covering them) directly under
        // the artist folder, with no album subdirectory of their own —
        // the same cue-aware scan as a real album directory, so a loose
        // rip (one audio file plus a `.cue`, no enclosing Album folder)
        // still expands correctly.
        let loose_tracks = collect_tracks_within(&artist_path, 0, excluded);
        if !loose_tracks.is_empty() {
            albums.push(Album { name: None, path: artist_path.clone(), tracks: loose_tracks });
        }

        if !albums.is_empty() {
            merge_or_push_artist(artists, Artist { name: Some(artist_name), path: artist_path, albums });
        }
    }

    // Audio files directly under the library root, with no artist
    // directory at all.
    let unsorted_tracks = collect_tracks_within(root, 0, excluded);
    if !unsorted_tracks.is_empty() {
        let album = Album { name: None, path: root.to_path_buf(), tracks: unsorted_tracks };
        merge_or_push_artist(artists, Artist { name: None, path: root.to_path_buf(), albums: vec![album] });
    }
}

fn merge_or_push_artist(artists: &mut Vec<Artist>, new_artist: Artist) {
    if let Some(existing) = artists.iter_mut().find(|a| a.path == new_artist.path) {
        existing.albums.extend(new_artist.albums);
    } else {
        artists.push(new_artist);
    }
}

/// How far below an album folder the scan looks. Real releases nest one
/// level — `CD1/`, `Disc 2/` — occasionally two; the cap keeps a root
/// pointed at something enormous by mistake from walking a whole disk.
const MAX_ALBUM_DEPTH: usize = 4;

/// The audio in `dir`, and in the folders below it down to `depth`
/// levels, as tracks — cue sheets expanded, exclusions applied.
///
/// A release is not always one flat folder. Multi-disc sets — very
/// common on the kind of rip this application is built around — put
/// their tracks in `CD1/`, `CD2/`, `Disc 1/` subfolders. An album
/// folder scanned no deeper than itself has no audio at all in that
/// layout, so it would produce no tracks, be dropped for being empty,
/// and vanish from the library outright: not one row, not one warning,
/// just absent. Album folders are therefore scanned with a depth; the
/// artist folder and the library root are scanned with none, so that
/// audio sitting loose in either forms its own grouping without
/// swallowing the real albums beneath it.
///
/// Cue sheets are read across the whole set of folders *before* any
/// plain file is taken, and that order is the whole reason this is one
/// function rather than a loop over a per-folder one. A sheet's `FILE`
/// can point into a subfolder — a sheet at the release root naming
/// `CD1/side.flac` is exactly how a single-file-per-disc rip is
/// written — and a file a sheet covers must not also be listed as one
/// unbroken track. Deciding that per folder means the folder holding
/// the sheet knows the file is covered while the folder holding the
/// file does not, so the release comes out with its cue tracks *and* a
/// whole-file duplicate of the same audio.
///
/// A sheet speaks only for files this same scan lists, and each file is
/// read by one sheet: the first, in name order, that names it.
/// Otherwise a sheet at an artist's level naming a file inside one of
/// its albums would put that album's tracks in two albums at once, under
/// one key; two sheets for one image — `Album.cue` beside
/// `Album (utf-8).cue` — would list every track twice, and Next would
/// play the same track again.
fn collect_tracks_within(dir: &Path, depth: usize, excluded: &HashSet<TrackKey>) -> Vec<Track> {
    let folders = folders_within(dir, depth);
    let listed: HashSet<&Path> = folders.iter().flat_map(|f| f.files.iter().map(PathBuf::as_path)).collect();

    let mut cue_covered: HashSet<PathBuf> = HashSet::new();
    let mut tracks: Vec<Track> = Vec::new();
    for folder in &folders {
        for mut sheet in folder.cue_sheets() {
            sheet.files.retain(|section| listed.contains(section.audio_file.as_path()) && cue_covered.insert(section.audio_file.clone()));
            tracks.extend(expand_cue_sheet(&sheet));
        }
    }
    for folder in &folders {
        tracks.extend(folder.plain_audio(&cue_covered));
    }

    tracks.retain(|t| !excluded.contains(&t.key()));
    tracks
}

/// One folder and the files sitting directly inside it.
///
/// Listed once and carried, rather than read again for each question
/// asked of it: the scan needs the same listing twice — for the cue
/// sheets, then for the audio those sheets did not account for — and a
/// rescan walks every folder of the library, on every filesystem event
/// and every removal.
struct Folder {
    files: Vec<PathBuf>,
}

impl Folder {
    /// The `.cue` sheets here, parsed. A sheet that fails to parse is
    /// skipped, which leaves the audio it would have carved up to be
    /// listed as ordinary whole-file tracks — nothing is silently
    /// dropped.
    fn cue_sheets(&self) -> Vec<crate::cue::CueSheet> {
        self.files
            .iter()
            .filter(|path| path.extension().and_then(|e| e.to_str()).map(|e| e.eq_ignore_ascii_case("cue")).unwrap_or(false))
            .filter_map(|path| crate::cue::parse(path))
            .collect()
    }

    /// The audio files here that no cue sheet has already accounted
    /// for.
    fn plain_audio(&self, cue_covered: &HashSet<PathBuf>) -> Vec<Track> {
        self.files.iter().filter(|path| is_audio_file(path) && !cue_covered.contains(*path)).cloned().map(Track::from_path).collect()
    }
}

/// `dir` itself, followed by the folders under it, down to `depth`
/// levels — each with its files already listed.
///
/// Links are followed (see `kind_of`); `depth` is what ends the walk,
/// so a link pointing back up its own tree costs at most `depth` extra
/// levels and never recurses for ever.
fn folders_within(dir: &Path, depth: usize) -> Vec<Folder> {
    let Ok(entries) = std::fs::read_dir(dir) else { return vec![Folder { files: Vec::new() }] };

    let mut files = Vec::new();
    let mut subfolders = Vec::new();
    for entry in entries.flatten().filter(|e| !is_hidden(e)) {
        let Some(file_type) = kind_of(&entry) else { continue };
        if file_type.is_dir() {
            if depth > 0 {
                subfolders.push(entry.path());
            }
        } else if file_type.is_file() {
            files.push(entry.path());
        }
    }

    // In name order, so that which sheet is read first, and so what a
    // release lists, does not depend on the order the disk returns.
    files.sort();
    subfolders.sort();
    let mut out = vec![Folder { files }];
    for subfolder in subfolders {
        out.extend(folders_within(&subfolder, depth - 1));
    }
    out
}

/// Expands every `FILE` section of a cue sheet into its virtual tracks.
/// A track's end boundary is always the next track's start within the
/// *same* section, so one side of a multi-file rip never inherits
/// timing from another; a section whose physical file is missing is
/// skipped on its own rather than dropping the whole sheet.
pub(crate) fn expand_cue_sheet(sheet: &crate::cue::CueSheet) -> Vec<Track> {
    let mut out = Vec::new();
    for section in &sheet.files {
        if !section.audio_file.is_file() {
            continue;
        }
        for (i, entry) in section.tracks.iter().enumerate() {
            let end = section.tracks.get(i + 1).map(|next| next.start);
            out.push(Track { path: section.audio_file.clone(), title: entry.title.clone(), source: TrackSource::Cue { start: entry.start, end } });
        }
    }
    out
}

/// Natural-order string comparison, case-insensitive, with runs of
/// digits compared numerically rather than character by character —
/// "2 - Track" sorts before "10 - Track".
/// A name as it sorts: none before every name, so the loose files' group stands first.
fn named(name: &Option<String>) -> &str {
    name.as_deref().unwrap_or("")
}

pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let mut a_chars = a.chars().peekable();
    let mut b_chars = b.chars().peekable();
    loop {
        match (a_chars.peek(), b_chars.peek()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(&ca), Some(&cb)) => {
                if ca.is_ascii_digit() && cb.is_ascii_digit() {
                    let na = take_number(&mut a_chars);
                    let nb = take_number(&mut b_chars);
                    match na.cmp(&nb) {
                        Ordering::Equal => continue,
                        other => return other,
                    }
                } else {
                    match fold_case(ca).cmp(&fold_case(cb)) {
                        Ordering::Equal => {
                            a_chars.next();
                            b_chars.next();
                            continue;
                        }
                        other => return other,
                    }
                }
            }
        }
    }
}

/// Lowercases one character for comparison purposes, in any script.
///
/// `to_ascii_lowercase` leaves every non-ASCII letter alone, so with it
/// case-insensitive ordering would be case-insensitive only for English:
/// in a Cyrillic library "Ariya" and "akvarium" (written here in Latin
/// letters) would sort by the raw code points of their first letters,
/// the capital A (U+0410) and the small a (U+0430), putting every
/// capital-initial name ahead of every lowercase one instead of
/// interleaving them alphabetically. The same holds for accented Latin.
///
/// A character whose lowercase form is more than one character — "ß"
/// becoming "ss" — is represented by its first, which is enough to sort
/// by and keeps this a plain character comparison.
fn fold_case(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

fn take_number(iter: &mut std::iter::Peekable<std::str::Chars>) -> u64 {
    let mut n: u64 = 0;
    while let Some(&c) = iter.peek() {
        if c.is_ascii_digit() {
            n = n.saturating_mul(10).saturating_add(c.to_digit(10).unwrap() as u64);
            iter.next();
        } else {
            break;
        }
    }
    n
}

#[cfg(test)]
mod stable_identity_tests {
    use super::*;

    fn track(path: &str) -> Track {
        Track { path: PathBuf::from(path), title: path.rsplit('/').next().unwrap().to_string(), source: TrackSource::File }
    }

    fn library_with(order: [&str; 2]) -> Library {
        let mut lib = Library::new();
        lib.artists = order
            .iter()
            .map(|name| Artist {
                name: Some(name.to_string()),
                path: PathBuf::from(format!("/music/{name}")),
                albums: vec![Album {
                    name: Some("Album".to_string()),
                    path: PathBuf::from(format!("/music/{name}/Album")),
                    tracks: vec![track(&format!("/music/{name}/Album/01.flac"))],
                }],
            })
            .collect();
        lib
    }

    /// The bug this identity scheme exists to prevent.
    ///
    /// `rescan` rebuilds `artists` wholesale, so the same artist can
    /// land at a different index. A row identified by *position* then
    /// resolves to somebody else's track; a row identified by *path*
    /// resolves to the right one, or to nothing.
    #[test]
    fn identities_survive_the_library_being_rebuilt_in_a_different_order() {
        let before = library_with(["Aphex Twin", "Boards of Canada"]);
        let after = library_with(["Boards of Canada", "Aphex Twin"]);

        let key = before.artists[0].albums[0].tracks[0].key();
        assert_eq!(before.artists[0].name.as_deref(), Some("Aphex Twin"), "test premise: index 0 before the rescan");
        assert_eq!(after.artists[0].name.as_deref(), Some("Boards of Canada"), "test premise: index 0 is someone else after it");

        // Positional lookup silently returns the wrong artist's track.
        assert_ne!(after.artists[0].albums[0].tracks[0].key(), key, "test premise: the positional answer really did change");

        // Identity lookup returns the track that was actually clicked.
        let (artist, _, resolved) = after.track_at(&key).expect("the track is still in the library");
        assert_eq!(artist.name.as_deref(), Some("Aphex Twin"));
        assert_eq!(resolved.key(), key);
    }

    /// A row whose track has genuinely gone resolves to nothing, so the
    /// action does nothing — rather than landing on whatever now
    /// occupies that position.
    #[test]
    fn an_identity_that_no_longer_exists_resolves_to_none() {
        let lib = library_with(["Aphex Twin", "Boards of Canada"]);
        let gone = TrackKey::File(PathBuf::from("/music/Deleted/Album/01.flac"));
        assert!(lib.track_at(&gone).is_none());
        assert!(lib.album_at(&PathBuf::from("/music/Deleted/Album")).is_none());
        assert!(lib.artist_at(&PathBuf::from("/music/Deleted")).is_none());
    }

    /// Cue entries share one physical file, so the path alone cannot
    /// tell them apart — the key must, or every cue row on a sheet
    /// would resolve to the same track.
    #[test]
    fn cue_entries_sharing_a_file_are_told_apart_by_their_start_offset() {
        let mut lib = library_with(["Live", "Other"]);
        let file = PathBuf::from("/music/Live/Album/set.flac");
        lib.artists[0].albums[0].tracks = vec![
            Track { path: file.clone(), title: "First".into(), source: TrackSource::Cue { start: Duration::from_secs(0), end: Some(Duration::from_secs(180)) } },
            Track { path: file.clone(), title: "Second".into(), source: TrackSource::Cue { start: Duration::from_secs(180), end: None } },
        ];
        let second = lib.artists[0].albums[0].tracks[1].key();
        let (_, _, resolved) = lib.track_at(&second).expect("resolves");
        assert_eq!(resolved.title, "Second", "the start offset must distinguish cue entries sharing a file");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hidden folders and files are not the library.
    #[test]
    fn hidden_folders_and_files_are_left_out() {
        let dir = std::env::temp_dir().join(format!("cratesound_hidden_{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".Trash-1000/files/Deleted Album")).unwrap();
        std::fs::write(dir.join(".Trash-1000/files/Deleted Album/01.flac"), b"").unwrap();
        std::fs::create_dir_all(dir.join("Artist/Album")).unwrap();
        std::fs::write(dir.join("Artist/Album/01.flac"), b"").unwrap();
        std::fs::write(dir.join("Artist/Album/._01.flac"), b"").unwrap();
        let mut library = Library::new();
        library.add_root(dir.clone());
        library.rescan();
        let tracks: Vec<PathBuf> = library.artists.iter().flat_map(|a| a.albums.iter()).flat_map(|al| al.tracks.iter()).map(|t| t.path.clone()).collect();
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(tracks, vec![dir.join("Artist/Album/01.flac")]);
    }

    /// A multi-disc release keeps its tracks in `CD1/` and its
    /// `cover.jpg` at the release root, so looking only in the track's
    /// own folder finds nothing — and every such release would be
    /// reported as missing its cover, and offered up for an online lookup
    /// that would embed a stranger's scan next to the one already on disk.
    #[test]
    fn a_cover_one_level_up_belongs_to_the_track() {
        let dir = std::env::temp_dir().join(format!("cratesound_cover_up_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Album/CD1")).unwrap();
        std::fs::write(dir.join("Album/cover.jpg"), b"").unwrap();
        let track = dir.join("Album/CD1/01 - One.flac");
        std::fs::write(&track, b"").unwrap();

        assert_eq!(find_folder_cover(&dir.join("Album/CD1")), None, "test premise: nothing in the disc folder itself");
        assert_eq!(find_cover_for_track(&track), Some(dir.join("Album/cover.jpg")));

        // The disc folder's own image still wins when there is one:
        // a per-disc scan is more specific than the release's.
        std::fs::write(dir.join("Album/CD1/folder.jpg"), b"").unwrap();
        assert_eq!(find_cover_for_track(&track), Some(dir.join("Album/CD1/folder.jpg")));

        std::fs::remove_dir_all(&dir).ok();
    }

    /// And it climbs only out of a disc folder — never out of an
    /// ordinary album, whose parent is the artist folder, where an
    /// image belongs to the artist and not to this release.
    #[test]
    fn the_search_does_not_climb_into_the_artist_folder() {
        let dir = std::env::temp_dir().join(format!("cratesound_cover_climb_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Artist/Album")).unwrap();
        std::fs::write(dir.join("Artist/cover.jpg"), b"").unwrap();
        let track = dir.join("Artist/Album/01 - One.flac");
        std::fs::write(&track, b"").unwrap();

        assert_eq!(find_cover_for_track(&track), None, "an image two levels up is somebody else's");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn disc_folders_are_told_apart_from_albums_that_merely_start_the_same_way() {
        for name in ["CD1", "CD 2", "cd_3", "Disc 1", "disc-2", "Disk 1", "Side A", "side b", "Part 2"] {
            assert!(looks_like_disc_folder(name), "{name} should read as one disc of a release");
        }
        for name in ["Discovery", "Sideshow", "Partygoing", "CD", "Disc", "Greatest Hits", "Part One Of Something"] {
            assert!(!looks_like_disc_folder(name), "{name} is an album name, not a disc folder");
        }
    }

    /// Case-insensitive ordering is insensitive in every script, not in
    /// English only: a Cyrillic library sorts as one alphabet, not as two
    /// blocks with every non-ASCII capital ahead of every non-ASCII
    /// lowercase.
    #[test]
    fn case_is_ignored_in_every_script_not_only_in_english() {
        assert_eq!(natural_cmp("\u{410}\u{440}\u{438}\u{44f}", "\u{430}\u{440}\u{438}\u{44f}"), Ordering::Equal, "the same name in two cases is the same name");
        assert_eq!(natural_cmp("\u{430}\u{43a}\u{432}\u{430}\u{440}\u{438}\u{443}\u{43c}", "\u{410}\u{440}\u{438}\u{44f}"), Ordering::Less, "\"\u{430}\u{43a}\" comes before \"\u{430}\u{440}\" whatever the capitalisation");
        assert_eq!(natural_cmp("Éclair", "éclair"), Ordering::Equal, "accented letters fold like any others");

        let mut names = ["\u{42f}\u{43b}\u{442}\u{430}", "\u{430}\u{43a}\u{432}\u{430}\u{440}\u{438}\u{443}\u{43c}", "\u{410}\u{440}\u{438}\u{44f}", "\u{411}\u{440}\u{430}\u{432}\u{43e}"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(names, ["\u{430}\u{43a}\u{432}\u{430}\u{440}\u{438}\u{443}\u{43c}", "\u{410}\u{440}\u{438}\u{44f}", "\u{411}\u{440}\u{430}\u{432}\u{43e}", "\u{42f}\u{43b}\u{442}\u{430}"], "one alphabet, not capitals first");
    }

    /// A linked album folder and a linked track are music like any
    /// other; a link to nothing is nothing, and says nothing.
    #[test]
    fn linked_folders_and_files_are_followed() {
        use std::os::unix::fs::symlink;
        let dir = std::env::temp_dir().join(format!("cratesound_links_{}", std::process::id()));
        let elsewhere = dir.join("other disk/Album");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("01 - One.flac"), b"").unwrap();
        std::fs::create_dir_all(dir.join("root/Artist/Real Album")).unwrap();
        std::fs::write(dir.join("elsewhere.flac"), b"").unwrap();
        symlink(&elsewhere, dir.join("root/Artist/Linked Album")).unwrap();
        symlink(dir.join("elsewhere.flac"), dir.join("root/Artist/Real Album/02 - Linked.flac")).unwrap();
        symlink(dir.join("nowhere.flac"), dir.join("root/Artist/Real Album/03 - Dangling.flac")).unwrap();

        let mut lib = Library::new();
        lib.add_root(dir.join("root"));
        let albums: Vec<(String, usize)> = lib.artists[0].albums.iter().map(|a| (a.name.clone().unwrap_or_default(), a.tracks.len())).collect();
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(albums, vec![("Linked Album".to_string(), 1), ("Real Album".to_string(), 1)]);
    }

    /// Two names that natural sort calls equal, one of them a cue
    /// sheet's file: the order is still one order, whatever the sort
    /// starts from.
    #[test]
    fn tracks_equal_under_natural_sort_still_have_one_order() {
        let album = Path::new("/music/A/B");
        let cue = |start: u64| Track { path: album.join("1.flac"), title: format!("cue {start}"), source: TrackSource::Cue { start: Duration::from_secs(start), end: None } };
        let plain = Track { path: album.join("01.flac"), title: "plain".into(), source: TrackSource::File };
        let tracks = [cue(0), plain, cue(60)];
        for a in &tracks {
            for b in &tracks {
                assert_eq!(track_cmp_within(album, a, b), track_cmp_within(album, b, a).reverse(), "{} against {}", a.title, b.title);
                for c in &tracks {
                    let (ab, bc, ac) = (track_cmp_within(album, a, b), track_cmp_within(album, b, c), track_cmp_within(album, a, c));
                    if ab != Ordering::Greater && bc != Ordering::Greater {
                        assert_ne!(ac, Ordering::Greater, "{} <= {} <= {} but not {} <= {}", a.title, b.title, c.title, a.title, c.title);
                    }
                }
            }
        }
        assert_eq!(track_cmp_within(album, &cue(0), &cue(60)), Ordering::Less, "a sheet's tracks keep the sheet's order");
    }

    #[test]
    fn natural_sort_orders_numbers_correctly() {
        let mut v = vec!["10 - Track", "2 - Track", "1 - Track"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, vec!["1 - Track", "2 - Track", "10 - Track"]);
    }

    #[test]
    fn finds_a_folder_cover_case_insensitively_and_prefers_declared_order() {
        let dir = std::env::temp_dir().join(format!("cratesound_cover_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        assert_eq!(find_folder_cover(&dir), None);

        // "Folder.PNG" (mixed case, PNG) should still be found.
        std::fs::write(dir.join("Folder.PNG"), b"fake png bytes").unwrap();
        assert_eq!(find_folder_cover(&dir), Some(dir.join("Folder.PNG")));

        // Adding "cover.jpg" too: COVER_FILE_STEMS lists "cover" before
        // "folder", so it should now win instead.
        std::fs::write(dir.join("cover.jpg"), b"fake jpg bytes").unwrap();
        assert_eq!(find_folder_cover(&dir), Some(dir.join("cover.jpg")));

        // An unrelated image (a scanned booklet page, say) must never be
        // picked up.
        std::fs::remove_file(dir.join("cover.jpg")).unwrap();
        std::fs::remove_file(dir.join("Folder.PNG")).unwrap();
        std::fs::write(dir.join("booklet-01.jpg"), b"fake").unwrap();
        assert_eq!(find_folder_cover(&dir), None);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn excluded_track_disappears_after_rescan_and_stays_gone() {
        let dir = std::env::temp_dir().join(format!("cratesound_lib_test_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Artist/Album")).unwrap();
        std::fs::write(dir.join("Artist/Album/01 - Track.flac"), b"").unwrap();
        std::fs::write(dir.join("Artist/Album/02 - Track.flac"), b"").unwrap();

        let mut lib = Library::new();
        lib.add_root(dir.clone());
        assert_eq!(lib.total_tracks(), 2);

        let key = lib.artists[0].albums[0].tracks[0].key();
        lib.exclude_keys([key]);
        assert_eq!(lib.total_tracks(), 1, "excluded track should disappear immediately");

        lib.rescan();
        assert_eq!(lib.total_tracks(), 1, "excluded track should stay gone across rescans");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// A multi-disc release: one album, both discs, in disc order.
    /// The album folder has no audio directly inside it, so a scan of
    /// that folder alone would leave the whole release out of the
    /// library.
    #[test]
    fn a_multi_disc_release_is_one_album_with_its_discs_in_order() {
        let dir = std::env::temp_dir().join(format!("cratesound_lib_test_discs_{}", std::process::id()));
        for disc in ["CD1", "CD2"] {
            std::fs::create_dir_all(dir.join("Artist/Album").join(disc)).unwrap();
            std::fs::write(dir.join("Artist/Album").join(disc).join("01 - Opener.flac"), b"").unwrap();
            std::fs::write(dir.join("Artist/Album").join(disc).join("02 - Closer.flac"), b"").unwrap();
        }

        let mut lib = Library::new();
        lib.add_root(dir.clone());

        assert_eq!(lib.total_tracks(), 4, "every disc of the release belongs to the library");
        assert_eq!(lib.artists.len(), 1);
        assert_eq!(lib.artists[0].albums.len(), 1, "the discs are one release, not two albums");
        let album = &lib.artists[0].albums[0];
        assert_eq!(album.name.as_deref(), Some("Album"));

        // Ordered by path below the album folder, so disc one finishes
        // before disc two starts. Sorting on bare filenames would put
        // the two openers together, then the two closers.
        let order: Vec<String> = album.tracks.iter().map(|t| t.path.strip_prefix(dir.join("Artist/Album")).unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(order, vec!["CD1/01 - Opener.flac", "CD1/02 - Closer.flac", "CD2/01 - Opener.flac", "CD2/02 - Closer.flac"]);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// A folder inside a folder that is already in the library is not a
    /// second library. Scanned twice, the same files come out under two
    /// different shapes at once, because what counts as an artist
    /// depends on where the scan began.
    #[test]
    fn adding_a_folder_inside_an_existing_root_does_not_scan_it_a_second_time() {
        let dir = std::env::temp_dir().join(format!("cratesound_lib_test_nested_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Artist/Album")).unwrap();
        std::fs::write(dir.join("Artist/Album/01 - One.flac"), b"").unwrap();

        let mut lib = Library::new();
        lib.add_root(dir.clone());
        assert_eq!(lib.total_tracks(), 1);

        lib.add_root(dir.join("Artist"));

        assert_eq!(lib.roots, vec![dir.clone()], "the folder above it already covers this one");
        assert_eq!(lib.total_tracks(), 1, "one file on disk is one track in the library");
        assert_eq!(lib.artists.len(), 1, "and one artist, not an extra one named after the album folder");
        assert_eq!(lib.artists[0].name.as_deref(), Some("Artist"));

        std::fs::remove_dir_all(&dir).ok();
    }

    /// And the other way round: a folder that contains roots already in
    /// the library takes over from them, since it covers everything
    /// they did.
    #[test]
    fn adding_a_folder_that_contains_existing_roots_replaces_them() {
        let dir = std::env::temp_dir().join(format!("cratesound_lib_test_parent_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Artist/Album")).unwrap();
        std::fs::write(dir.join("Artist/Album/01 - One.flac"), b"").unwrap();

        let mut lib = Library::new();
        lib.add_root(dir.join("Artist"));
        assert_eq!(lib.total_tracks(), 1);

        lib.add_root(dir.clone());

        assert_eq!(lib.roots, vec![dir.clone()], "the folder inside it is redundant now");
        assert_eq!(lib.total_tracks(), 1);
        assert_eq!(lib.artists[0].name.as_deref(), Some("Artist"), "scanned from the top, the artist folder is an artist again");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Session restore straightens out a list saved by an older version,
    /// rather than carrying the double scan forward for ever.
    #[test]
    fn restoring_a_nested_pair_of_roots_keeps_only_the_one_above() {
        let dir = std::env::temp_dir().join(format!("cratesound_lib_test_restore_nested_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Artist/Album")).unwrap();
        std::fs::write(dir.join("Artist/Album/01 - One.flac"), b"").unwrap();

        let mut lib = Library::new();
        lib.restore_root(dir.join("Artist"));
        lib.restore_root(dir.clone());

        assert_eq!(lib.roots, vec![dir.clone()]);
        assert_eq!(lib.total_tracks(), 1);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// A cue sheet at the release root naming a file down in `CD1/` —
    /// how a single-file-per-disc rip is written. The sheet's tracks
    /// are the release; the physical file must not *also* be listed as
    /// one unbroken track beside them.
    ///
    /// Decided folder by folder, a downward scan would get this wrong:
    /// the folder holding the sheet would know the file was covered, the
    /// folder holding the file would not, and the album would come out
    /// with a duplicate of its own audio in it.
    #[test]
    fn a_sheet_covering_a_file_in_a_subfolder_does_not_leave_it_listed_twice() {
        let dir = std::env::temp_dir().join(format!("cratesound_lib_test_cue_below_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Artist/Album/CD1")).unwrap();
        std::fs::write(dir.join("Artist/Album/CD1/side.flac"), b"").unwrap();
        std::fs::write(
            dir.join("Artist/Album/sheet.cue"),
            b"FILE \"CD1/side.flac\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"One\"\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    TITLE \"Two\"\n    INDEX 01 03:00:00\n",
        )
        .unwrap();

        let mut lib = Library::new();
        lib.add_root(dir.clone());

        let tracks = &lib.artists[0].albums[0].tracks;
        assert_eq!(tracks.len(), 2, "the sheet's two tracks, and not the physical file as a third: {:?}", tracks.iter().map(|t| &t.title).collect::<Vec<_>>());
        assert!(tracks.iter().all(|t| matches!(t.source, TrackSource::Cue { .. })), "both tracks come from the sheet");
        assert_eq!(tracks.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(), vec!["One", "Two"]);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Two sheets for one image list each track once, from the first
    /// sheet in name order; a sheet at the artist's level naming a file
    /// inside an album does not put its tracks in a second album.
    #[test]
    fn a_file_is_read_by_one_sheet_and_only_where_it_is_listed() {
        let dir = std::env::temp_dir().join(format!("cratesound_lib_test_two_sheets_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Artist/Album")).unwrap();
        std::fs::write(dir.join("Artist/Album/image.flac"), b"").unwrap();
        let sheet = |first: &str| format!("FILE \"image.flac\" WAVE\n TRACK 01 AUDIO\n  TITLE \"{first}\"\n  INDEX 01 00:00:00\n TRACK 02 AUDIO\n  TITLE \"Two\"\n  INDEX 01 03:00:00\n");
        std::fs::write(dir.join("Artist/Album/Album.cue"), sheet("One")).unwrap();
        std::fs::write(dir.join("Artist/Album/Album (utf-8).cue"), sheet("One, from the second sheet")).unwrap();
        std::fs::write(dir.join("Artist/whole.cue"), "FILE \"Album/image.flac\" WAVE\n TRACK 01 AUDIO\n  INDEX 01 00:00:00\n").unwrap();

        let mut lib = Library::new();
        lib.add_root(dir.clone());
        std::fs::remove_dir_all(&dir).ok();

        let artist = &lib.artists[0];
        assert_eq!(artist.albums.len(), 1, "no (no album) made of a sheet for a file it does not list: {:?}", artist.albums.iter().map(|a| &a.name).collect::<Vec<_>>());
        let titles: Vec<&str> = artist.albums[0].tracks.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, vec!["One, from the second sheet", "Two"], "each track once, read by the first sheet by name");
    }

    /// Name before extension, and numbers written as words after Disc,
    /// Side and their kind.
    #[test]
    fn tracks_are_ordered_by_name_before_extension_and_by_spelled_numbers() {
        let dir = std::env::temp_dir().join(format!("cratesound_lib_test_spelled_{}", std::process::id()));
        for disc in ["Disc One", "Disc Two", "Disc Three"] {
            std::fs::create_dir_all(dir.join("Artist/Box").join(disc)).unwrap();
            std::fs::write(dir.join("Artist/Box").join(disc).join("01.flac"), b"").unwrap();
        }
        std::fs::create_dir_all(dir.join("Artist/Vinyl")).unwrap();
        for side in ["Side One.flac", "Side Two.flac", "Side Three.flac", "Album.flac", "Album CD2.flac"] {
            std::fs::write(dir.join("Artist/Vinyl").join(side), b"").unwrap();
        }
        let mut lib = Library::new();
        lib.add_root(dir.clone());
        std::fs::remove_dir_all(&dir).ok();
        let album = |name: &str| lib.artists[0].albums.iter().find(|a| a.name.as_deref() == Some(name)).unwrap().tracks.iter().map(|t| t.path.strip_prefix(dir.join("Artist").join(name)).unwrap().to_string_lossy().into_owned()).collect::<Vec<_>>();
        assert_eq!(album("Box"), vec!["Disc One/01.flac", "Disc Two/01.flac", "Disc Three/01.flac"]);
        assert_eq!(album("Vinyl"), vec!["Album.flac", "Album CD2.flac", "Side One.flac", "Side Two.flac", "Side Three.flac"]);
        assert_eq!(spelled_numbers("One More Time/Side Twelve - Vol. Two"), "One More Time/Side 12 - Vol. 2", "only after a word that numbers a part");
    }

    /// The recursion is confined to album folders. Audio sitting loose
    /// in an artist folder still forms its own `(no album)` grouping,
    /// and must not swallow that artist's real albums along with it.
    #[test]
    fn loose_tracks_under_an_artist_do_not_swallow_that_artists_albums() {
        let dir = std::env::temp_dir().join(format!("cratesound_lib_test_loose_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Artist/Album")).unwrap();
        std::fs::write(dir.join("Artist/Album/01 - In The Album.flac"), b"").unwrap();
        std::fs::write(dir.join("Artist/Loose.flac"), b"").unwrap();

        let mut lib = Library::new();
        lib.add_root(dir.clone());

        let artist = &lib.artists[0];
        assert_eq!(lib.total_tracks(), 2, "each track is counted once, under one grouping");
        let no_album = artist.albums.iter().find(|a| a.name.is_none()).expect("the loose track needs its own grouping");
        assert_eq!(no_album.tracks.len(), 1, "the loose grouping holds only what sits directly in the artist folder");
        let real = artist.albums.iter().find(|a| a.name.as_deref() == Some("Album")).expect("the real album is still there");
        assert_eq!(real.tracks.len(), 1);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// A folder that is *not* currently a root — removed earlier, or added by a different path — still
    /// comes back whole.
    #[test]
    fn adding_a_folder_that_is_not_a_root_yet_still_un_hides_it() {
        let dir = std::env::temp_dir().join(format!("cratesound_lib_test_fresh_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Artist/Album")).unwrap();
        std::fs::write(dir.join("Artist/Album/01 - Track.flac"), b"").unwrap();
        std::fs::write(dir.join("Artist/Album/02 - Track.flac"), b"").unwrap();

        let mut lib = Library::new();
        lib.add_root(dir.clone());
        let all_keys: Vec<_> = lib.artists[0].albums[0].tracks.iter().map(|t| t.key()).collect();
        lib.exclude_keys(all_keys);
        lib.remove_root(&dir);
        assert!(lib.roots.is_empty(), "the folder is no longer part of the library");

        lib.add_root(dir.clone());
        assert_eq!(lib.total_tracks(), 2, "adding the folder again should bring back every track");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// And the half that must *not* un-hide, or every removal would
    /// undo itself on the next launch.
    #[test]
    fn restoring_a_root_from_a_saved_session_keeps_hidden_tracks_hidden() {
        let dir = std::env::temp_dir().join(format!("cratesound_lib_test_restore_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Artist/Album")).unwrap();
        std::fs::write(dir.join("Artist/Album/01 - Track.flac"), b"").unwrap();
        std::fs::write(dir.join("Artist/Album/02 - Track.flac"), b"").unwrap();

        let mut lib = Library::new();
        lib.add_root(dir.clone());
        let one = lib.artists[0].albums[0].tracks[0].key();
        lib.exclude_keys([one]);
        assert_eq!(lib.total_tracks(), 1);

        // What happens on the next launch: same roots, same exclusions,
        // fed back in.
        let mut next_launch = Library::new();
        next_launch.excluded = lib.excluded.clone();
        next_launch.restore_root(dir.clone());
        assert_eq!(next_launch.total_tracks(), 1, "a removal must survive a restart");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn re_adding_a_known_root_restores_what_was_excluded_from_it() {
        let dir = std::env::temp_dir().join(format!("cratesound_lib_test_readd_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Artist/Album")).unwrap();
        std::fs::write(dir.join("Artist/Album/01 - Track.flac"), b"").unwrap();
        std::fs::write(dir.join("Artist/Album/02 - Track.flac"), b"").unwrap();

        let mut lib = Library::new();
        lib.add_root(dir.clone());
        let all_keys: Vec<_> = lib.artists[0].albums[0].tracks.iter().map(|t| t.key()).collect();
        lib.exclude_keys(all_keys);
        assert_eq!(lib.total_tracks(), 0, "both tracks removed from the library view");

        // Re-adding the same folder (what clicking "add" on it again
        // does) should read as "restore everything hidden from here" —
        // otherwise there'd be no way to undo a removal short of
        // hand-editing the saved session file.
        lib.add_root(dir.clone());
        assert_eq!(lib.total_tracks(), 2, "re-adding the folder should restore both tracks");
        assert!(lib.excluded.is_empty(), "no exclusions should remain under that root");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// A second, unrelated root's exclusions must survive re-adding a
    /// different folder — the restore is scoped to the folder actually
    /// being re-added, not global.
    #[test]
    fn re_adding_one_root_does_not_restore_exclusions_under_another() {
        let dir_a = std::env::temp_dir().join(format!("cratesound_lib_test_readd_a_{}", std::process::id()));
        let dir_b = std::env::temp_dir().join(format!("cratesound_lib_test_readd_b_{}", std::process::id()));
        std::fs::create_dir_all(dir_a.join("Artist/Album")).unwrap();
        std::fs::create_dir_all(dir_b.join("Artist/Album")).unwrap();
        std::fs::write(dir_a.join("Artist/Album/01 - Track.flac"), b"").unwrap();
        std::fs::write(dir_b.join("Artist/Album/01 - Track.flac"), b"").unwrap();

        let mut lib = Library::new();
        lib.add_root(dir_a.clone());
        lib.add_root(dir_b.clone());
        assert_eq!(lib.total_tracks(), 2);

        let key_b = {
            let artist_b = lib.artists.iter().find(|a| a.path == dir_b.join("Artist")).unwrap();
            artist_b.albums[0].tracks[0].key()
        };
        lib.exclude_keys([key_b]);
        assert_eq!(lib.total_tracks(), 1);

        lib.add_root(dir_a.clone());
        assert_eq!(lib.total_tracks(), 1, "root B's exclusion should be untouched by re-adding root A");

        std::fs::remove_dir_all(&dir_a).ok();
        std::fs::remove_dir_all(&dir_b).ok();
    }
}

/// Property-based tests for `natural_cmp`.
///
/// This comparator is passed to `sort_by`. A comparator that is not a
/// total order makes newer versions of `sort_by` panic outright, so
/// these are correctness requirements, not stylistic ones.
#[cfg(test)]
mod ordering_properties {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        /// Reversing the arguments must reverse the answer.
        #[test]
        fn the_comparison_is_antisymmetric(a in "\\PC{0,24}", b in "\\PC{0,24}") {
            prop_assert_eq!(natural_cmp(&a, &b), natural_cmp(&b, &a).reverse(), "{:?} vs {:?}", a, b);
        }

        /// Everything equals itself.
        #[test]
        fn the_comparison_is_reflexive(a in "\\PC{0,24}") {
            prop_assert_eq!(natural_cmp(&a, &a), Ordering::Equal);
        }

        /// If a <= b and b <= c then a <= c. A comparator that fails
        /// this produces an order that depends on the sort algorithm's
        /// internals rather than on the data.
        #[test]
        fn the_comparison_is_transitive(a in "[a-z0-9 ]{0,8}", b in "[a-z0-9 ]{0,8}", c in "[a-z0-9 ]{0,8}") {
            let (ab, bc, ac) = (natural_cmp(&a, &b), natural_cmp(&b, &c), natural_cmp(&a, &c));
            if ab != Ordering::Greater && bc != Ordering::Greater {
                prop_assert_ne!(ac, Ordering::Greater, "{:?} <= {:?} <= {:?} but first > last", a, b, c);
            }
        }

        /// Sorting with this comparator must not panic, and must
        /// preserve every element.
        #[test]
        fn sorting_with_it_is_safe_and_lossless(mut items in prop::collection::vec("[a-zA-Z0-9 .-]{0,10}", 0..24)) {
            let before = items.len();
            items.sort_by(|a, b| natural_cmp(a, b));
            prop_assert_eq!(items.len(), before);
            // The result really is ordered by the comparator.
            for pair in items.windows(2) {
                prop_assert_ne!(natural_cmp(&pair[0], &pair[1]), Ordering::Greater, "sorted output is out of order");
            }
        }

        /// Digit runs compare by value, not by text: "9" sorts before
        /// "10", which is the whole point of a natural ordering.
        #[test]
        fn digit_runs_compare_numerically(a in 0u32..2000, b in 0u32..2000) {
            let expected = a.cmp(&b);
            prop_assert_eq!(natural_cmp(&a.to_string(), &b.to_string()), expected, "{} vs {}", a, b);
        }

        /// Leading zeros do not change a number's value.
        #[test]
        fn leading_zeros_do_not_change_the_order(n in 0u32..500, pad in 1usize..4) {
            let padded = format!("{}{}", "0".repeat(pad), n);
            prop_assert_eq!(natural_cmp(&padded, &n.to_string()), Ordering::Equal, "{:?} vs {}", padded, n);
        }
    }
}



