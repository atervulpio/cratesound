//! Reads and writes audio file tags for the opt-in "complete missing
//! tags/covers" feature — the only part of the application that writes
//! to music files at all. Everything else touching a file's tags is
//! read-only (see `metadata.rs`, which only ever displays what it
//! finds). Every write here happens after an explicit, separately
//! confirmed user action, and only ever *fills gaps*: an existing tag
//! value or embedded picture is never overwritten, no matter what an
//! online lookup returns.

use anyhow::{anyhow, Result};
use lofty::config::WriteOptions;
use lofty::file::{TaggedFile, TaggedFileExt};
use lofty::picture::{Picture, PictureType};
use lofty::probe::Probe;
use lofty::tag::{Accessor, ItemKey, Tag, TagExt};
use std::path::Path;

#[derive(Debug, Clone, Copy, Default)]
pub struct TagGaps {
    pub missing_title: bool,
    pub missing_artist: bool,
    pub missing_album: bool,
    pub missing_cover: bool,
}

impl TagGaps {
    pub fn any(&self) -> bool {
        self.missing_title || self.missing_artist || self.missing_album || self.missing_cover
    }
}

fn is_blank(s: Option<&str>) -> bool {
    s.map(|v| v.trim().is_empty()).unwrap_or(true)
}

/// Whether any tag in the file carries the value, not only the primary
/// one. An MP3 with nothing but an ID3v1 tag has its title there; asked
/// of the primary tag alone it would read as blank, and a fill would
/// write a new ID3v2 tag with the folder's names on top of it — which
/// every player reads first, hiding the file's own names.
fn any_tag(file: &TaggedFile, has: impl Fn(&Tag) -> bool) -> bool {
    file.tags().iter().any(has)
}

fn has_title(t: &Tag) -> bool {
    !is_blank(t.title().as_deref())
}
fn has_artist(t: &Tag) -> bool {
    !is_blank(t.artist().as_deref())
}
fn has_album(t: &Tag) -> bool {
    !is_blank(t.album().as_deref())
}
fn has_picture(t: &Tag) -> bool {
    !t.pictures().is_empty()
}
/// A date may sit under either key: lofty reads Vorbis `DATE` and ID3v2
/// `TDRC` as `RecordingDate`, and `YEAR`/`TYER` as `Year`.
fn has_date(t: &Tag) -> bool {
    [ItemKey::RecordingDate, ItemKey::Year].iter().any(|key| !is_blank(t.get_string(key)))
}

/// Reports what's missing from `path`'s tags and cover art. A file
/// lofty can't parse tags for at all (an unsupported format, a corrupt
/// file) is treated as having nothing missing — silently skipped rather
/// than surfaced as a false positive.
///
/// A cover only counts as missing if there's neither an embedded
/// picture *nor* a `cover.jpg`/`folder.png`/etc sitting in the track's
/// album folder (`library::cover_for`, the rule the tree shows covers by) —
/// both are equally valid ways an album can carry its artwork, and
/// there's no reason to flag art that's already sitting right there on
/// disk.
pub fn read_tag_gaps(path: &Path, album_path: &Path) -> Result<TagGaps> {
    let has_folder_cover = crate::library::cover_for(album_path, path).is_some();
    let tagged_file = Probe::open(path).map_err(|e| anyhow!(e.to_string()))?.read().map_err(|e| anyhow!(e.to_string()))?;
    Ok(TagGaps {
        missing_title: !any_tag(&tagged_file, has_title),
        missing_artist: !any_tag(&tagged_file, has_artist),
        missing_album: !any_tag(&tagged_file, has_album),
        missing_cover: !any_tag(&tagged_file, has_picture) && !has_folder_cover,
    })
}

/// Fills in whichever of title/artist/album/date/cover are currently
/// missing on `path`, using the given values — never overwrites a tag
/// or embedded picture the file already has, in any of its tags.
/// `title` is `None` when the file's title is not ours to give: a cue
/// track is one stretch of a file that holds a whole side. A tag
/// container is created in the file's own preferred format if it doesn't
/// have one yet. `cover`, if given, is raw image bytes (format
/// auto-detected from the data itself) embedded as the front cover only
/// when the file doesn't already have any picture of its own.
///
/// **A file with nothing to fill is not written at all.** A file that
/// lacks only a cover, when no cover can be found, is left alone:
/// rewriting it unchanged would be a write into somebody's music for
/// nothing, and a change the folder watcher would rescan the library
/// for.
///
/// **And a write is read back before it is called done.** A save that
/// reports success while a field it set still reads as missing is an
/// error, said as one.
///
/// **Written through a copy, never into the file itself**: the tags go into a copy beside it (`whole_file`), the copy is read
/// back for its tags and decoded for its sound, and only a copy that holds both is renamed over the file. A file whose
/// sound cannot be decoded here is left as it is, since its sound could not be checked: lofty 0.21 breaks a FLAC with
/// no room kept for its tags (`lofty_writes_a_flac_with_no_room_whole`), and only the sound tells.
pub fn fill_missing_tags(path: &Path, title: Option<&str>, artist: Option<&str>, album: Option<&str>, date: Option<&str>, cover: Option<&[u8]>) -> Result<()> {
    crate::trace(&format!("fill_missing_tags({}) — title={title:?} artist={artist:?} album={album:?} date={date:?} cover={} bytes", path.display(), cover.map(|c| c.len()).unwrap_or(0)));
    let mut tagged_file = Probe::open(path).map_err(|e| anyhow!(e.to_string()))?.read().map_err(|e| anyhow!(e.to_string()))?;
    let title = title.filter(|_| !any_tag(&tagged_file, has_title));
    let artist = artist.filter(|_| !any_tag(&tagged_file, has_artist));
    let album = album.filter(|_| !any_tag(&tagged_file, has_album));
    let date = date.filter(|_| !any_tag(&tagged_file, has_date));
    let picture = cover.filter(|_| !any_tag(&tagged_file, has_picture)).and_then(|bytes| {
        // An unrecognized image format is skipped, the same policy as
        // everywhere else here — a gap that can't be filled is left as a
        // gap, never surfaced as an error.
        let mut picture = Picture::from_reader(&mut std::io::Cursor::new(bytes)).ok()?;
        picture.set_pic_type(PictureType::CoverFront);
        Some(picture)
    });
    if title.is_none() && artist.is_none() && album.is_none() && date.is_none() && picture.is_none() {
        crate::trace("  nothing to fill; the file is left as it is");
        return Ok(());
    }
    let wrote_picture = picture.is_some();

    if tagged_file.primary_tag().is_none() {
        let tag_type = tagged_file.primary_tag_type();
        crate::trace(&format!("  file had no tag container; creating a {tag_type:?} tag"));
        tagged_file.insert_tag(Tag::new(tag_type));
    }
    let tag = tagged_file.primary_tag_mut().ok_or_else(|| anyhow!("no tag container available for this file"))?;
    if let Some(title) = title {
        tag.set_title(title.to_string());
    }
    if let Some(artist) = artist {
        tag.set_artist(artist.to_string());
    }
    if let Some(album) = album {
        tag.set_album(album.to_string());
    }
    if let Some(date) = date {
        // `RecordingDate` is the standard field in every format lofty
        // writes: Vorbis `DATE`, ID3v2.4 `TDRC`, RIFF `ICRD`.
        tag.insert_text(ItemKey::RecordingDate, date.to_string());
    }
    if let Some(picture) = picture {
        tag.push_picture(picture);
    }
    let heard = sound_of(path).map_err(|e| anyhow!("its sound cannot be read here, so it is left as it is: {e}"))?;
    crate::whole_file::replace_with(path, |copy| {
        std::fs::copy(path, copy)?;
        tag.save_to_path(copy, WriteOptions::default()).map_err(|e| anyhow!(e.to_string()))?;
        let after = Probe::open(copy).and_then(|probe| probe.read()).map_err(|e| anyhow!("written, but could not be read back: {e}"))?;
        let missing: Vec<&str> = [
            (title.is_some() && !any_tag(&after, has_title), "title"),
            (artist.is_some() && !any_tag(&after, has_artist), "artist"),
            (album.is_some() && !any_tag(&after, has_album), "album"),
            (date.is_some() && !any_tag(&after, has_date), "date"),
            (wrote_picture && !any_tag(&after, has_picture), "cover"),
        ]
        .into_iter()
        .filter_map(|(lost, name)| lost.then_some(name))
        .collect();
        if !missing.is_empty() {
            return Err(anyhow!("written, but it reads back without its {}, so it is left as it is", missing.join(", ")));
        }
        if sound_of(copy)? != heard {
            return Err(anyhow!("writing the tags changed its sound, so it is left as it is"));
        }
        Ok(())
    })
}

/// **A file's sound as one number**: every byte its decoders give, and how many, hashed. Tags and pictures are not
/// sound, so a file with a tag written into it gives the number it gave before; any change to what is heard gives
/// another. An error when the file cannot be decoded here.
fn sound_of(path: &Path) -> Result<u64> {
    use gstreamer as gst;
    use gstreamer::prelude::*;
    use std::hash::Hasher;
    gst::init()?;
    let uri = glib::filename_to_uri(path, None)?;
    let pipeline = gst::parse_launch(&format!("uridecodebin uri={uri} caps=audio/x-raw expose-all-streams=false ! fakesink name=sink signal-handoffs=true sync=false"))?
        .downcast::<gst::Bin>()
        .map_err(|_| anyhow!("the decoding pipeline is not a bin"))?;
    let heard = std::sync::Arc::new(std::sync::Mutex::new((std::hash::DefaultHasher::new(), 0u64)));
    let into = heard.clone();
    pipeline.by_name("sink").ok_or_else(|| anyhow!("the pipeline has no sink"))?.connect("handoff", false, move |values| {
        if let Some(buffer) = values.get(1).and_then(|v| v.get::<gst::Buffer>().ok()) {
            if let (Ok(map), Ok(mut h)) = (buffer.map_readable(), into.lock()) {
                h.0.write(map.as_slice());
                h.1 += map.size() as u64;
            }
        }
        None
    });
    pipeline.set_state(gst::State::Playing)?;
    let bus = pipeline.bus().ok_or_else(|| anyhow!("the pipeline has no bus"))?;
    let end = bus.timed_pop_filtered(gst::ClockTime::from_seconds(600), &[gst::MessageType::Eos, gst::MessageType::Error]);
    pipeline.set_state(gst::State::Null).ok();
    match end.as_ref().map(|m| m.view()) {
        Some(gst::MessageView::Eos(_)) => {
            let (mut hasher, bytes) = heard.lock().map_err(|_| anyhow!("the sound's count was poisoned"))?.clone();
            hasher.write_u64(bytes);
            Ok(hasher.finish())
        }
        Some(gst::MessageView::Error(e)) => Err(anyhow!("{}", e.error())),
        _ => Err(anyhow!("not decoded in 600 s")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    /// A real, tiny, valid WAV file — lofty needs an actual parseable
    /// container, not just arbitrary bytes.
    fn make_test_wav(path: &Path) {
        let status = Command::new("gst-launch-1.0").args(["-e", "audiotestsrc", "num-buffers=10", "!", "audioconvert", "!", "wavenc", "!", "filesink", &format!("location={}", path.display())]).status().expect("gst-launch-1.0 should be available in the test environment");
        assert!(status.success());
    }

    /// A file of a given kind, made by GStreamer: `encoder` is the elements between the sound and the file.
    fn make_audio(path: &Path, wave: &str, encoder: &[&str]) {
        let mut args = vec!["-q", "-e", "audiotestsrc", "num-buffers=40", wave, "!", "audioconvert", "!"];
        args.extend_from_slice(encoder);
        let location = format!("location={}", path.display());
        args.extend_from_slice(&["!", "filesink", &location]);
        assert!(Command::new("gst-launch-1.0").args(&args).status().expect("gst-launch-1.0 should be available").success());
    }

    /// A picture of noise, a PNG of some megabytes: big enough that a FLAC cannot take it into the room it keeps for
    /// its tags, and has to be written again whole.
    fn make_big_picture(path: &Path) {
        let location = format!("location={}", path.display());
        let args = ["-q", "-e", "videotestsrc", "num-buffers=1", "pattern=snow", "!", "video/x-raw,width=1000,height=1000", "!", "pngenc", "!", "filesink", &location];
        assert!(Command::new("gst-launch-1.0").args(args).status().expect("gst-launch-1.0 should be available").success());
    }

    fn folder(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("cratesound_tagfill_{label}_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// **The music file is replaced whole, never written into**: a write in place keeps the file's inode and passes
    /// through a broken file, which a crash or a power cut would leave; a copy written and renamed over gives a new
    /// one. Nothing is left beside it.
    #[test]
    fn his_file_is_replaced_whole_never_written_into() {
        use std::os::unix::fs::MetadataExt;
        let dir = folder("whole");
        let path = dir.join("track.wav");
        make_test_wav(&path);
        let before = std::fs::metadata(&path).unwrap().ino();
        fill_missing_tags(&path, Some("T"), Some("A"), Some("Al"), Some("1999"), None).unwrap();
        let after = std::fs::metadata(&path).unwrap().ino();
        let left = std::fs::read_dir(&dir).unwrap().count();
        std::fs::remove_dir_all(&dir).ok();
        assert_ne!(before, after, "the file was written into, not replaced");
        assert_eq!(left, 1, "a scratch file left beside it");
    }

    /// **The sound survives the tags**: a FLAC that keeps room for its tags, given a cover far bigger than that room, is
    /// written again whole and plays the same samples after as before.
    #[test]
    fn a_flac_with_room_for_tags_takes_a_big_cover_and_sounds_as_it_did() {
        let dir = folder("flac");
        let (path, kept, picture) = (dir.join("track.flac"), dir.join("kept.flac"), dir.join("cover.png"));
        make_audio(&path, "wave=pink-noise", &["flacenc", "padding=8192"]);
        make_big_picture(&picture);
        std::fs::copy(&path, &kept).unwrap();
        let filled = fill_missing_tags(&path, Some("T"), Some("A"), Some("Al"), None, Some(&std::fs::read(&picture).unwrap()));
        let (before, after, gaps) = (sound_of(&kept), sound_of(&path), read_tag_gaps(&path, path.parent().unwrap()));
        std::fs::remove_dir_all(&dir).ok();
        filled.unwrap();
        assert_eq!(before.unwrap(), after.unwrap(), "writing the tags changed the sound");
        assert!(!gaps.unwrap().missing_cover, "the cover was not written");
    }

    /// **A write that would break the sound is not made.** A FLAC with no room kept for its tags is where lofty 0.21
    /// breaks the first frame (`lofty_writes_a_flac_with_no_room_whole`): the fill then refuses, and the file is the same
    /// to the byte; or, once the writer is mended, the tags go in and the sound is the same.
    #[test]
    fn a_flac_the_writer_would_break_is_left_as_it_was() {
        let dir = folder("flac_no_room");
        let path = dir.join("track.flac");
        make_audio(&path, "wave=pink-noise", &["flacenc", "padding=0"]);
        let (bytes, heard) = (std::fs::read(&path).unwrap(), sound_of(&path).unwrap());
        let filled = fill_missing_tags(&path, Some("T"), Some("A"), Some("Al"), None, None);
        let (bytes_after, heard_after, left) = (std::fs::read(&path).unwrap(), sound_of(&path).unwrap(), std::fs::read_dir(&dir).unwrap().count());
        std::fs::remove_dir_all(&dir).ok();
        match filled {
            Ok(()) => assert_eq!(heard, heard_after, "the tags went in and the sound changed"),
            Err(e) => {
                assert!(bytes == bytes_after, "refused ({e}), but the file was changed");
                assert!(e.to_string().contains("sound"), "refused for another reason: {e}");
            }
        }
        assert_eq!(left, 1, "a scratch file left beside it");
    }

    /// lofty 0.21.1, writing tags into a FLAC with no PADDING block, turns the first byte of its first audio frame from
    /// 0xFF to 0x04 (every other byte as it was): `flac -t` cannot decode the file at all, GStreamer skips that frame.
    /// The sound check of `fill_missing_tags` keeps the fill from making such a write.
    #[test]
    #[ignore = "not run: lofty 0.21.1 breaks a FLAC with no padding; to run once lofty is updated"]
    fn lofty_writes_a_flac_with_no_room_whole() {
        let dir = folder("lofty");
        let path = dir.join("track.flac");
        make_audio(&path, "wave=pink-noise", &["flacenc", "padding=0"]);
        let heard = sound_of(&path).unwrap();
        let mut file = Probe::open(&path).unwrap().read().unwrap();
        if file.primary_tag().is_none() {
            file.insert_tag(Tag::new(file.primary_tag_type()));
        }
        file.primary_tag_mut().unwrap().set_title("T".into());
        file.primary_tag().unwrap().save_to_path(&path, WriteOptions::default()).unwrap();
        let after = sound_of(&path);
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(Some(heard), after.ok(), "lofty changed the sound");
    }

    /// Two sounds are told apart, the same sound is the same number, and what cannot be decoded is an error.
    #[test]
    fn a_sound_is_told_from_another() {
        let dir = folder("sounds");
        let (sine, square, garbage) = (dir.join("sine.wav"), dir.join("square.wav"), dir.join("garbage.flac"));
        make_audio(&sine, "wave=sine", &["wavenc"]);
        make_audio(&square, "wave=square", &["wavenc"]);
        std::fs::write(&garbage, b"fLaC and nothing a decoder can read").unwrap();
        let (a, a_again, b, broken) = (sound_of(&sine).unwrap(), sound_of(&sine).unwrap(), sound_of(&square).unwrap(), sound_of(&garbage));
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(a, a_again);
        assert_ne!(a, b, "a sine and a square are one sound");
        assert!(broken.is_err(), "a file that cannot be decoded gave a sound");
    }

    /// A file with nothing missing that can be filled is not written:
    /// not a byte of it changes.
    #[test]
    fn a_file_with_nothing_to_fill_is_left_untouched() {
        let dir = std::env::temp_dir().join(format!("cratesound_tagfill_untouched_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("track.wav");
        make_test_wav(&path);
        fill_missing_tags(&path, Some("T"), Some("A"), Some("Al"), Some("1999"), None).unwrap();
        let before = std::fs::read(&path).unwrap();
        // Only the cover is missing now, and no cover is to be had.
        fill_missing_tags(&path, Some("Other"), Some("Other"), Some("Other"), Some("2001"), None).unwrap();
        fill_missing_tags(&path, Some("Other"), Some("Other"), Some("Other"), None, Some(b"not an image")).unwrap();
        let after = std::fs::read(&path).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        assert!(before == after, "the file was rewritten with nothing to put in it");
    }

    #[test]
    fn fills_only_missing_fields_and_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("cratesound_tagfill_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("track.wav");
        make_test_wav(&path);

        let gaps = read_tag_gaps(&path, path.parent().unwrap()).expect("should read gaps on a fresh file");
        assert!(gaps.missing_title && gaps.missing_artist && gaps.missing_album && gaps.missing_cover);

        fill_missing_tags(&path, Some("My Title"), Some("My Artist"), Some("My Album"), Some("1999"), None).expect("fill should succeed");

        let gaps_after = read_tag_gaps(&path, path.parent().unwrap()).expect("should read gaps after filling");
        assert!(!gaps_after.missing_title && !gaps_after.missing_artist && !gaps_after.missing_album);
        assert!(gaps_after.missing_cover, "no cover was supplied, so that gap should remain");

        // A file that already has a title (tagged by the user
        // themselves, say) must keep it untouched — but its other blanks
        // should still get filled.
        let path2 = dir.join("track2.wav");
        make_test_wav(&path2);
        {
            let mut tagged = Probe::open(&path2).unwrap().read().unwrap();
            tagged.insert_tag(Tag::new(tagged.primary_tag_type()));
            let tag = tagged.primary_tag_mut().unwrap();
            tag.set_title("Existing Title".to_string());
            tag.save_to_path(&path2, WriteOptions::default()).unwrap();
        }
        fill_missing_tags(&path2, Some("Should Not Be Used"), Some("New Artist"), Some("New Album"), None, None).expect("fill should succeed");
        let tagged2 = Probe::open(&path2).unwrap().read().unwrap();
        let tag2 = tagged2.primary_tag().unwrap();
        assert_eq!(tag2.title().as_deref(), Some("Existing Title"), "existing title must survive untouched");
        assert_eq!(tag2.artist().as_deref(), Some("New Artist"), "missing artist should still get filled");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// A 1x1 pixel PNG — small enough to embed inline, and a real, valid
    /// PNG signature so `Picture::from_reader` accepts it.
    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41,
        0x54, 0x78, 0x9C, 0x62, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    #[test]
    fn embeds_a_cover_when_missing_and_never_overwrites_an_existing_one() {
        let dir = std::env::temp_dir().join(format!("cratesound_tagfill_cover_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let path = dir.join("track.wav");
        make_test_wav(&path);
        assert!(read_tag_gaps(&path, path.parent().unwrap()).unwrap().missing_cover);
        fill_missing_tags(&path, Some("T"), Some("A"), Some("Al"), None, Some(TINY_PNG)).expect("fill with cover should succeed");
        let gaps_after = read_tag_gaps(&path, path.parent().unwrap()).expect("should read gaps after filling");
        assert!(!gaps_after.missing_cover, "a valid cover was supplied and should now be embedded");

        let tagged = Probe::open(&path).unwrap().read().unwrap();
        let tag = tagged.primary_tag().unwrap();
        assert_eq!(tag.pictures().len(), 1);
        assert_eq!(tag.pictures()[0].pic_type(), PictureType::CoverFront);
        assert_eq!(tag.pictures()[0].data(), TINY_PNG);

        // A second fill (a later, unrelated lookup, say) must not add a
        // duplicate picture or replace the one already embedded.
        fill_missing_tags(&path, Some("T"), Some("A"), Some("Al"), None, Some(&[0x89, 0x50, 0x4E, 0x47, 0xFF, 0xFF, 0xFF, 0xFF])).expect("fill should succeed even though there's nothing left to fill");
        let tagged2 = Probe::open(&path).unwrap().read().unwrap();
        let tag2 = tagged2.primary_tag().unwrap();
        assert_eq!(tag2.pictures().len(), 1, "must not add a second picture on top of an existing one");
        assert_eq!(tag2.pictures()[0].data(), TINY_PNG, "the original cover must survive untouched");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// A title in any of the file's tags is the file's title. A WAV's
    /// primary tag is RIFF INFO; asked of that alone, a title kept in its
    /// ID3v2 tag would read as missing, and a fill would put the folder's
    /// name in RIFF INFO beside it.
    #[test]
    fn a_title_in_a_second_tag_is_not_covered_by_a_new_one() {
        let dir = std::env::temp_dir().join(format!("cratesound_tagfill_second_tag_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("track.wav");
        make_test_wav(&path);
        {
            let mut id3 = Tag::new(lofty::tag::TagType::Id3v2);
            id3.set_title("The File's Own Title".to_string());
            id3.save_to_path(&path, WriteOptions::default()).unwrap();
        }
        assert!(!read_tag_gaps(&path, path.parent().unwrap()).unwrap().missing_title, "the title in ID3v2 counts");
        fill_missing_tags(&path, Some("Folder Name"), Some("A"), Some("Al"), None, None).unwrap();
        let tagged = Probe::open(&path).unwrap().read().unwrap();
        for tag in tagged.tags() {
            assert_ne!(tag.title().as_deref(), Some("Folder Name"), "{:?} got the folder's name", tag.tag_type());
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A date supplied is a date written, and read back as one.
    #[test]
    fn a_supplied_date_is_written_where_it_is_read_back() {
        let dir = std::env::temp_dir().join(format!("cratesound_tagfill_date_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("track.wav");
        make_test_wav(&path);
        fill_missing_tags(&path, Some("T"), Some("A"), Some("Al"), Some("1999"), None).unwrap();
        let tagged = Probe::open(&path).unwrap().read().unwrap();
        assert!(any_tag(&tagged, has_date), "the date did not land in any tag");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// FLAC and Ogg keep the date as `DATE`. Asked only as `Year`, a
    /// dated file would read as undated and get a second date beside its
    /// own.
    #[test]
    fn a_vorbis_date_counts_as_a_date() {
        let mut comments = lofty::ogg::VorbisComments::default();
        comments.push("DATE".to_string(), "1998".to_string());
        let tag: Tag = comments.into();
        assert!(has_date(&tag));
    }

    /// With no title to give, none is written, and the rest still is.
    #[test]
    fn no_title_given_means_none_written() {
        let dir = std::env::temp_dir().join(format!("cratesound_tagfill_no_title_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("side-a.wav");
        make_test_wav(&path);
        fill_missing_tags(&path, None, Some("Artist"), Some("Album"), None, None).unwrap();
        let gaps = read_tag_gaps(&path, path.parent().unwrap()).unwrap();
        assert!(gaps.missing_title, "a cue track's title must not become the file's");
        assert!(!gaps.missing_artist && !gaps.missing_album);
        std::fs::remove_dir_all(&dir).ok();
    }
}
