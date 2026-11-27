//! Saving and loading filesystem paths in the session file.
//!
//! A Unix filename is a string of bytes; it does not have to be valid
//! UTF-8, and on a real collection it sometimes is not — an archive
//! unpacked with a legacy code page, or a drive mounted with the wrong
//! character set, leaves names that are perfectly good filenames and
//! not text.
//!
//! `serde`'s own implementation for `PathBuf` refuses those outright:
//! it serializes `path.to_str()` and fails the whole operation when
//! that is `None`. The failure is not local to the offending entry
//! either — `serde_json` gives up on the entire document, so a single
//! such name anywhere in the session, in the queue, the hidden-track
//! list or the library folders, would mean no session written at all.
//! Every folder, the queue, the playing position, the volume, the
//! chosen language: none of it would persist, for as long as that entry
//! was there, and the only sign would be one line on stderr.
//!
//! So paths are written as text when they are text, which is what every
//! existing session file and every ordinary library contains, and as a
//! list of bytes when they are not. Both forms read back, so a file
//! written by an older version, which holds strings only, still loads,
//! and a name that is not text
//! survives a round trip exactly as it is rather than being flattened
//! into something that no longer names the same file.

use serde::de::{SeqAccess, Visitor};
use serde::{Deserializer, Serializer};
use std::ffi::OsStr;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

/// For a single `PathBuf` field: `#[serde(with = "crate::serde_path")]`.
pub fn serialize<S: Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
    match path.to_str() {
        Some(text) => serializer.serialize_str(text),
        None => serializer.serialize_bytes(path.as_os_str().as_bytes()),
    }
}

pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<PathBuf, D::Error> {
    deserializer.deserialize_any(PathVisitor)
}

struct PathVisitor;

impl<'de> Visitor<'de> for PathVisitor {
    type Value = PathBuf;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a path, as a string or as a list of bytes")
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(PathBuf::from(value))
    }

    fn visit_bytes<E: serde::de::Error>(self, value: &[u8]) -> Result<Self::Value, E> {
        Ok(PathBuf::from(OsStr::from_bytes(value)))
    }

    fn visit_byte_buf<E: serde::de::Error>(self, value: Vec<u8>) -> Result<Self::Value, E> {
        Ok(PathBuf::from(std::ffi::OsString::from_vec(value)))
    }

    /// JSON has no byte string of its own, so `serialize_bytes` lands
    /// as an array of numbers and comes back as a sequence.
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut bytes = Vec::with_capacity(seq.size_hint().unwrap_or(0));
        while let Some(byte) = seq.next_element::<u8>()? {
            bytes.push(byte);
        }
        Ok(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
    }
}

/// The same, for a `Vec<PathBuf>` field.
pub mod list {
    use super::*;
    use serde::ser::SerializeSeq;

    pub fn serialize<S: Serializer>(paths: &[PathBuf], serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(paths.len()))?;
        for path in paths {
            // A newtype wrapper so each element goes through the rules
            // above rather than serde's own `PathBuf` implementation.
            seq.serialize_element(&One(path))?;
        }
        seq.end()
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<PathBuf>, D::Error> {
        let wrapped: Vec<OneOwned> = serde::Deserialize::deserialize(deserializer)?;
        Ok(wrapped.into_iter().map(|w| w.0).collect())
    }

    struct One<'a>(&'a PathBuf);

    impl serde::Serialize for One<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            super::serialize(self.0, serializer)
        }
    }

    struct OneOwned(PathBuf);

    impl<'de> serde::Deserialize<'de> for OneOwned {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            super::deserialize(deserializer).map(OneOwned)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
    struct Holder {
        #[serde(with = "crate::serde_path")]
        path: PathBuf,
        #[serde(with = "crate::serde_path::list")]
        paths: Vec<PathBuf>,
    }

    fn not_text() -> PathBuf {
        PathBuf::from(OsStr::from_bytes(b"/music/Bad\xffArtist/track.flac"))
    }

    /// An ordinary path is still written as a plain string, so a
    /// session file stays readable and one written by an older version
    /// still loads.
    #[test]
    fn a_path_that_is_text_is_written_as_text() {
        let holder = Holder { path: PathBuf::from("/music/one.flac"), paths: vec![PathBuf::from("/music")] };
        let json = serde_json::to_string(&holder).unwrap();
        assert_eq!(json, r#"{"path":"/music/one.flac","paths":["/music"]}"#);
        assert_eq!(serde_json::from_str::<Holder>(&json).unwrap(), holder);
    }

    /// And a name that is not text survives exactly as it is, rather
    /// than failing the whole document or being flattened into
    /// something that names a different file.
    #[test]
    fn a_path_that_is_not_text_round_trips_byte_for_byte() {
        assert!(not_text().to_str().is_none(), "test premise: this name is not UTF-8");
        let holder = Holder { path: not_text(), paths: vec![not_text(), PathBuf::from("/music")] };

        let json = serde_json::to_string(&holder).expect("a name that is not UTF-8 must not fail the save");
        let back: Holder = serde_json::from_str(&json).expect("and must load again");

        assert_eq!(back, holder);
        assert_eq!(back.path.as_os_str().as_bytes(), not_text().as_os_str().as_bytes());
    }

    /// serde's own implementation is what this replaces; the test above
    /// is only meaningful if that one really does fail.
    #[test]
    fn serdes_own_path_handling_is_what_could_not_do_this() {
        #[derive(serde::Serialize)]
        struct Plain {
            path: PathBuf,
        }
        assert!(serde_json::to_string(&Plain { path: not_text() }).is_err());
    }
}
