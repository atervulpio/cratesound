//! ReplayGain support: volume normalisation from tags a file already
//! carries.
//!
//! Only *reading* is implemented. Computing gain values for untagged
//! files means analysing the entire audio stream and then writing to
//! the file, which is a much larger and riskier operation; it is
//! deliberately out of scope.
//!
//! Album gain is preferred over track gain, because this is an
//! album-oriented player: normalising each track individually flattens
//! the deliberate loudness differences within an album, which is
//! usually the opposite of what the record intends.

use lofty::file::TaggedFileExt;
use lofty::probe::Probe;
use lofty::tag::ItemKey;
use std::path::Path;

/// The ReplayGain information found in a file, if any.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ReplayGainInfo {
    /// Gain in decibels, as stored in the tag.
    pub gain_db: Option<f64>,
    /// Peak sample level, where 1.0 is full scale. Used to hold back
    /// positive gain that would otherwise clip.
    pub peak: Option<f64>,
}

impl ReplayGainInfo {
    /// The linear volume multiplier to apply, clamped so that a
    /// positive gain can never push the loudest sample past full
    /// scale.
    ///
    /// Returns 1.0 (no change) when the file carries no gain tag, so
    /// that a partially tagged library plays at a consistent level
    /// rather than jumping between normalised and un-normalised
    /// tracks.
    pub fn multiplier(&self) -> f64 {
        let Some(db) = self.gain_db else {
            return 1.0;
        };
        // A tag is arbitrary text from a file this application did not
        // write, and `"NaN"`/`"inf"` both parse as valid `f64` values.
        // `NaN` survives every comparison, `min` and `clamp` below
        // unchanged, so without this guard it reaches
        // `playbin.set_property("volume", ...)` and breaks playback
        // volume outright. Anything not finite means "this tag is
        // unusable", which is exactly the no-tag case: leave the volume
        // alone.
        if !db.is_finite() {
            return 1.0;
        }
        let linear = 10f64.powf(db / 20.0);
        let limited = match self.peak {
            // Amplifying a track whose peak is already at `p` by more
            // than `1/p` clips it. Honour that ceiling. `is_finite`
            // for the same reason as above — `parse_peak` only rejects
            // values `<= 0.0`, which lets `inf` and `NaN` through.
            //
            // A peak is a fraction of full scale, 1.0 at most but for
            // clipped material. One written as a sample value — `32767`
            // — is not one, and taken as one it would hold the track down
            // to the -80 dB floor: silent, and nothing would say why.
            Some(p) if p > 0.0 && p.is_finite() && p <= MOST_PLAUSIBLE_PEAK => linear.min(1.0 / p),
            _ => linear,
        };
        // A final clamp: never amplify by more than a few dB even if a
        // tag claims otherwise. The lower bound is deliberately a small
        // positive number rather than 0.0 — a gain tag should never
        // silence a track completely, which would be indistinguishable
        // from a broken audio device.
        const MIN_MULTIPLIER: f64 = 0.000_1; // -80 dB
        limited.clamp(MIN_MULTIPLIER, 4.0)
    }
}

/// The highest peak read as a fraction of full scale: 12 dB over it,
/// further than any clipped master goes.
const MOST_PLAUSIBLE_PEAK: f64 = 4.0;

/// An EBU R128 gain, `R128_ALBUM_GAIN` or `R128_TRACK_GAIN`: an integer
/// in 1/256 dB, to -23 LUFS, as rsgain, loudgain and opus-tools write it
/// into Opus files, which carry no `REPLAYGAIN_*`. ReplayGain's level is
/// -18 LUFS, so 5 dB is added. Read only as `REPLAYGAIN_*`, an Opus
/// library would never be normalised.
fn parse_r128(raw: &str) -> Option<f64> {
    raw.trim().parse::<i32>().ok().map(|q| f64::from(q) / 256.0 + 5.0)
}

/// Parses a ReplayGain tag value such as `-7.06 dB`, `+3.21 dB`, or a
/// bare number. Returns `None` for anything unparseable rather than
/// guessing.
fn parse_gain_db(raw: &str) -> Option<f64> {
    let cleaned = raw.trim().trim_end_matches("dB").trim_end_matches("DB").trim_end_matches("db").trim();
    // `f64::from_str` accepts `"NaN"`, `"inf"` and `"-inf"`. None of
    // those is a gain value; treating them as unparseable here keeps a
    // non-finite number out of `ReplayGainInfo` in the first place.
    cleaned.parse::<f64>().ok().filter(|v| v.is_finite())
}

/// Parses a peak value. These are plain floats, where 1.0 is full
/// scale, though values above 1.0 do occur on clipped material.
fn parse_peak(raw: &str) -> Option<f64> {
    // `*v > 0.0` already rejects `NaN` (every comparison with `NaN` is
    // false), but not `inf` — hence the explicit `is_finite`.
    raw.trim().parse::<f64>().ok().filter(|v| *v > 0.0 && v.is_finite())
}

/// Reads ReplayGain tags from a file: album gain, or track gain where
/// the file has no album gain — a file tagged with only track gain is
/// still normalised rather than ignored. A file without them, or whose
/// tags cannot be read at all, yields an empty result, which
/// `multiplier` turns into "leave the volume alone".
///
/// Every tag in the file is asked, not only the primary one. `mp3gain`
/// writes its values into an APEv2 tag by default, and an MP3's primary
/// tag is ID3v2: asked of that alone, a file tagged by the most common
/// tool for the job would play un-normalised.
pub fn read(path: &Path) -> ReplayGainInfo {
    let Ok(tagged) = Probe::open(path).and_then(|probe| probe.read()) else {
        return ReplayGainInfo::default();
    };
    let first = |key: ItemKey, parse: fn(&str) -> Option<f64>| tagged.tags().iter().find_map(|tag| tag.get_string(&key).and_then(parse));
    let r128 = |name: &str| first(ItemKey::Unknown(name.to_string()), parse_r128);
    ReplayGainInfo {
        gain_db: first(ItemKey::ReplayGainAlbumGain, parse_gain_db).or_else(|| r128("R128_ALBUM_GAIN")).or_else(|| first(ItemKey::ReplayGainTrackGain, parse_gain_db)).or_else(|| r128("R128_TRACK_GAIN")),
        peak: first(ItemKey::ReplayGainAlbumPeak, parse_peak).or_else(|| first(ItemKey::ReplayGainTrackPeak, parse_peak)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untagged_file_leaves_volume_unchanged() {
        let info = ReplayGainInfo { gain_db: None, peak: None };
        assert_eq!(info.multiplier(), 1.0, "a file without gain tags must play at the unmodified volume");
    }

    #[test]
    fn negative_gain_attenuates() {
        // -6 dB is very close to half amplitude.
        let info = ReplayGainInfo { gain_db: Some(-6.0), peak: None };
        let m = info.multiplier();
        assert!(m > 0.49 && m < 0.51, "expected roughly half amplitude, got {m}");
    }

    #[test]
    fn positive_gain_amplifies() {
        let info = ReplayGainInfo { gain_db: Some(6.0), peak: None };
        let m = info.multiplier();
        assert!(m > 1.9 && m < 2.1, "expected roughly double amplitude, got {m}");
    }

    #[test]
    fn peak_prevents_clipping() {
        // A track already peaking at 0.9 must not be amplified past
        // 1/0.9 regardless of how much gain the tag asks for.
        let info = ReplayGainInfo { gain_db: Some(12.0), peak: Some(0.9) };
        let m = info.multiplier();
        assert!(m <= 1.0 / 0.9 + 1e-9, "gain must be held back by the peak, got {m}");
    }

    #[test]
    fn absurd_gain_is_clamped() {
        let info = ReplayGainInfo { gain_db: Some(60.0), peak: None };
        assert!(info.multiplier() <= 4.0, "a nonsensical tag must not blow the volume up without bound");
    }

    #[test]
    fn parses_the_usual_tag_spellings() {
        assert_eq!(parse_gain_db("-7.06 dB"), Some(-7.06));
        assert_eq!(parse_gain_db("+3.21 dB"), Some(3.21));
        assert_eq!(parse_gain_db("-7.06"), Some(-7.06));
        assert_eq!(parse_gain_db("  -7.06 DB "), Some(-7.06));
        assert_eq!(parse_gain_db("not a number"), None);
    }

    /// A tag holding the literal text "NaN" parses as a valid `f64` and
    /// survives every comparison, `min` and `clamp` unchanged; it must
    /// not reach `playbin.set_property("volume", ...)`.
    #[test]
    fn a_non_numeric_gain_tag_cannot_reach_the_volume() {
        assert_eq!(parse_gain_db("NaN"), None, "\"NaN\" parses as f64 but is not a gain value");
        assert_eq!(parse_gain_db("inf"), None);
        assert_eq!(parse_gain_db("-inf"), None);
        assert_eq!(parse_peak("inf"), None);
        assert_eq!(parse_peak("NaN"), None);

        // And even if a non-finite value reached the struct directly,
        // the multiplier must still be usable.
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let m = ReplayGainInfo { gain_db: Some(bad), peak: None }.multiplier();
            assert!(m.is_finite(), "multiplier must always be finite, got {m} for gain {bad}");
        }
        for bad_peak in [f64::INFINITY, f64::NAN] {
            let m = ReplayGainInfo { gain_db: Some(-3.0), peak: Some(bad_peak) }.multiplier();
            assert!(m.is_finite(), "multiplier must always be finite, got {m} for peak {bad_peak}");
        }
    }

    /// The doc comment promises the volume is never driven to silence;
    /// a clamp to `0.0` would be exactly silence.
    #[test]
    fn a_gain_tag_never_silences_a_track_completely() {
        let m = ReplayGainInfo { gain_db: Some(-400.0), peak: None }.multiplier();
        assert!(m > 0.0, "an absurd negative gain must not mute the track outright, got {m}");
        assert!(m.is_finite());
    }

    /// A peak written as a sample value is no peak: the gain is heard.
    #[test]
    fn a_peak_written_as_a_sample_value_does_not_silence_the_track() {
        let m = ReplayGainInfo { gain_db: Some(-6.0), peak: Some(32767.0) }.multiplier();
        assert!(m > 0.49 && m < 0.51, "the gain alone, -6 dB; got {m}");
    }

    /// An Opus file normalised the Opus way: `R128_ALBUM_GAIN` in 1/256
    /// dB to -23 LUFS, written by lofty into a real file, read as its
    /// ReplayGain to -18.
    #[test]
    fn an_opus_file_s_r128_gain_is_read() {
        use lofty::config::WriteOptions;
        use lofty::tag::{ItemValue, TagExt, TagItem};
        assert_eq!(parse_r128("-2560"), Some(-5.0));
        assert_eq!(parse_r128(" 0 "), Some(5.0));
        assert_eq!(parse_r128("-7.5 dB"), None);

        let dir = std::env::temp_dir().join(format!("cratesound_r128_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("track.opus");
        let made = std::process::Command::new("gst-launch-1.0").args(["-q", "audiotestsrc", "num-buffers=20", "!", "opusenc", "!", "oggmux", "!", "filesink", &format!("location={}", file.display())]).status().expect("gst-launch-1.0");
        assert!(made.success(), "test premise: an Opus file");
        let mut tagged = Probe::open(&file).unwrap().read().unwrap();
        let tag = match tagged.primary_tag_mut() {
            Some(tag) => tag,
            None => {
                let kind = tagged.primary_tag_type();
                tagged.insert_tag(lofty::tag::Tag::new(kind));
                tagged.primary_tag_mut().unwrap()
            }
        };
        tag.insert_unchecked(TagItem::new(ItemKey::Unknown("R128_ALBUM_GAIN".into()), ItemValue::Text("-2560".into())));
        tag.save_to_path(&file, WriteOptions::default()).unwrap();
        let info = read(&file);
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(info.gain_db, Some(-5.0));
    }

    #[test]
    fn rejects_nonsensical_peak() {
        assert_eq!(parse_peak("0.988"), Some(0.988));
        assert_eq!(parse_peak("0"), None, "a zero peak would imply division by zero");
        assert_eq!(parse_peak("-1"), None);
    }
}

/// Property-based tests for the volume multiplier.
///
/// Gain and peak values come from tags written by other software, so
/// the input is arbitrary. The multiplier reaches
/// `playbin.set_property("volume", ...)` (see `player::pipeline_volume`),
/// where a `NaN` or a negative value misbehaves rather than erroring —
/// which makes "always a usable number" the property that matters.
#[cfg(test)]
mod replaygain_properties {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        /// The multiplier is always a finite number in the documented
        /// range, for *any* pair of tag values — including `NaN`,
        /// infinities and absurd magnitudes.
        #[test]
        fn the_multiplier_is_always_a_usable_volume(gain in proptest::option::of(any::<f64>()), peak in proptest::option::of(any::<f64>())) {
            let m = ReplayGainInfo { gain_db: gain, peak }.multiplier();
            prop_assert!(m.is_finite(), "multiplier {} is not finite for gain {:?}, peak {:?}", m, gain, peak);
            prop_assert!(m > 0.0, "multiplier {} would silence the track (gain {:?}, peak {:?})", m, gain, peak);
            prop_assert!(m <= 4.0, "multiplier {} exceeds the amplification ceiling", m);
        }

        /// Text that is not a finite number is never accepted as a gain
        /// or peak, whatever it looks like.
        #[test]
        fn parsed_tag_values_are_always_finite(raw in "\\PC{0,24}") {
            if let Some(v) = parse_gain_db(&raw) {
                prop_assert!(v.is_finite(), "parsed {:?} as non-finite gain {}", raw, v);
            }
            if let Some(v) = parse_peak(&raw) {
                prop_assert!(v.is_finite() && v > 0.0, "parsed {:?} as unusable peak {}", raw, v);
            }
        }
    }
}
