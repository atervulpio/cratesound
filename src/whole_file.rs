//! **A file replaced whole.** The new contents are written beside the file under a scratch name, flushed to the disk,
//! and renamed over it; the folder is flushed after. A reader sees the old file or the new one, never a half-written
//! one, and a crash or a power cut in the middle leaves the old file as it was. Writing straight into the file
//! truncates it first, and everything from there to its last byte is a window in which it is broken.

use anyhow::Result;
use std::path::{Path, PathBuf};

/// `path` replaced by `bytes`.
pub fn replace(path: &Path, bytes: &[u8]) -> Result<()> {
    replace_with(path, |scratch| Ok(std::fs::write(scratch, bytes)?))
}

/// `path` replaced by what `make` writes into the scratch file it is given, the whole new file. When `make` fails,
/// or the flush or the rename does, the scratch file is removed and `path` is as it was.
pub fn replace_with(path: &Path, make: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let scratch = scratch_for(path);
    let done = make(&scratch).and_then(|()| {
        std::fs::File::open(&scratch)?.sync_all()?;
        std::fs::rename(&scratch, path)?;
        Ok(())
    });
    if done.is_err() {
        std::fs::remove_file(&scratch).ok();
        return done;
    }
    // The rename itself reaches the disk with the folder that holds it.
    if let Some(folder) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::File::open(folder)?.sync_all()?;
    }
    Ok(())
}

/// The scratch name beside `path`: in its own folder, since a rename is atomic only within one filesystem; hidden,
/// so the library's scan never takes it for a track; carrying the process id, so two running copies never write into
/// each other's; ending in the file's own extension, by which a tag reader knows its kind.
pub fn scratch_for(path: &Path) -> PathBuf {
    let mut name = std::ffi::OsString::from(".");
    name.push(path.file_stem().unwrap_or_else(|| std::ffi::OsStr::new("file")));
    name.push(format!(".{}.tmp", std::process::id()));
    if let Some(extension) = path.extension() {
        name.push(".");
        name.push(extension);
    }
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cratesound_whole_{label}_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// What `make` fails on is never seen: the old file stays whole and no scratch file is left.
    #[test]
    fn a_failed_write_leaves_the_old_file_and_nothing_beside_it() {
        let dir = folder("failed");
        let path = dir.join("a.txt");
        std::fs::write(&path, b"old").unwrap();
        let failed = replace_with(&path, |scratch| {
            std::fs::write(scratch, b"half")?;
            Err(anyhow::anyhow!("cut short"))
        });
        assert!(failed.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "a scratch file left beside it");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The scratch file sits beside the file, hidden, in the file's own extension.
    #[test]
    fn the_scratch_file_is_hidden_beside_the_file() {
        let s = scratch_for(Path::new("/music/list.m3u8"));
        assert_eq!(s.parent(), Some(Path::new("/music")));
        let name = s.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with(".list.") && name.ends_with(".tmp.m3u8"), "{name}");
    }
}
