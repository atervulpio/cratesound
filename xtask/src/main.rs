//! **CrateSound's own commands, in Rust like the player.**
//!
//!     cargo xtask verify                  build, tests (debug and release), lints
//!     cargo xtask appimage <folder>       the one-file AppImage, into the folder named
//!     cargo xtask check-appimage [<file>] the suite for the bundle and the menu entry
//!     cargo xtask menu [--take-it-out]    the installed AppImage in the desktop's menu
//!
//! They are Rust so that the project is one language. What they run is named programs (`cargo`, `ldd`, `mksquashfs`,
//! `gst-launch-1.0` and the like), never a shell. The one piece of shell left
//! is the bundle's own launcher, `AppRun`, which `appimage.rs` writes into
//! the file it makes and says why.

mod appimage;
mod check;
mod menu;
mod verify;

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

/// The file the recipe writes and the menu entry points at: one name, with
/// no version in it, so that a new version replaces the file and nothing in
/// the menu has to change.
pub const APPIMAGE_NAME: &str = "CrateSound.AppImage";

/// The icon, 256 × 256: a crate of records, one pulled up. The one copy;
/// the bundle and the menu entry both take it from here.
pub const ICON: &str = "design/cratesound.png";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rest = args.get(1..).unwrap_or(&[]);
    match args.first().map(String::as_str) {
        Some("verify") => verify::run(),
        Some("appimage") => appimage::run(rest),
        Some("check-appimage") => check::run(rest),
        Some("menu") => menu::run(rest),
        _ => {
            eprintln!("  cargo xtask verify                  build, tests (debug and release), lints");
            eprintln!("  cargo xtask appimage <folder>       the one-file AppImage, into the folder named");
            eprintln!("  cargo xtask check-appimage [<file>] the suite for the bundle and the menu entry");
            eprintln!("  cargo xtask menu [--take-it-out]    the installed AppImage in the desktop's menu");
            ExitCode::FAILURE
        }
    }
}

/// The player's own folder, where `Cargo.toml` and `src/` are: wherever the
/// command was called from, it stands here.
pub fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("xtask sits inside the player's folder").to_path_buf()
}

/// Whether a program of that name is on the `PATH`.
pub fn on_path(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
}

/// Runs it, and says whether it ended well. A program that could not be
/// started at all counts as one that failed.
pub fn succeeds(command: &mut Command) -> bool {
    command.status().is_ok_and(|status| status.success())
}

/// What it printed on its standard output, or nothing when it failed.
pub fn output_of(command: &mut Command) -> Option<String> {
    let out = command.output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// A folder of its own under `target/`, removed however the command ends:
/// a run that is killed leaves it where the next `cargo clean` finds it,
/// inside the project rather than in /tmp.
pub struct Yard(pub PathBuf);

impl Yard {
    pub fn new(what: &str) -> std::io::Result<Yard> {
        let path = root().join("target").join(format!("{what}.{}", std::process::id()));
        if path.exists() {
            std::fs::remove_dir_all(&path)?;
        }
        std::fs::create_dir_all(&path)?;
        Ok(Yard(path))
    }
}

impl Drop for Yard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Copies a folder whole, its links kept as links, as `cp -r` does: an icon
/// theme is full of names that point at other names.
pub fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let (source, target) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            let _ = std::fs::remove_file(&target);
            std::os::unix::fs::symlink(std::fs::read_link(&source)?, &target)?;
        } else if kind.is_dir() {
            copy_tree(&source, &target)?;
        } else {
            std::fs::copy(&source, &target)?;
        }
    }
    Ok(())
}

/// Makes a file runnable by everybody and writable by its owner.
pub fn make_runnable(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
}

/// Every file under a folder, counted.
pub fn count_files(dir: &Path) -> usize {
    std::fs::read_dir(dir).into_iter().flatten().flatten().map(|entry| match entry.file_type() {
        Ok(kind) if kind.is_dir() => count_files(&entry.path()),
        Ok(kind) if kind.is_file() => 1,
        _ => 0,
    }).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **Will a new version mean changing the icon in the menu?** No, only
    /// while the file the menu points at has no version in
    /// its name. The recipe and the menu both take `APPIMAGE_NAME`, so they
    /// cannot disagree; what is left to hold is that the name has no number.
    #[test]
    fn the_file_s_name_carries_no_version() {
        assert!(!APPIMAGE_NAME.chars().any(|c| c.is_ascii_digit()), "{APPIMAGE_NAME} carries a number");
    }

    /// **The recipe builds the player before it carries it.** Carrying
    /// whatever lies in `target/release/` could ship a binary a week old in
    /// a bundle that claims the day's fixes.
    #[test]
    fn the_recipe_builds_before_it_carries() {
        let recipe = std::fs::read_to_string(root().join("xtask/src/appimage.rs")).unwrap();
        let (build, carry) = (recipe.find(r#"["build", "--release""#).expect("the recipe builds"), recipe.find("bundle.carry(&program").expect("the recipe carries the program"));
        assert!(build < carry, "the recipe carries the program before building it");
    }

    /// The icon is a PNG, asked of its bytes rather than of its name.
    #[test]
    fn the_icon_is_a_png() {
        let bytes = std::fs::read(root().join(ICON)).expect("the icon is there");
        assert_eq!(&bytes[..4], b"\x89PNG");
    }
}
