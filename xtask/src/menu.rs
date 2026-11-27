//! **`cargo xtask menu`: the finished player in the desktop's menu, and
//! `--take-it-out` to take it out again.**
//!
//! It is a command and not part of the build because an AppImage's whole
//! promise is that nothing installs into the system: one file, made runnable,
//! run. A menu entry *is* an installation, two files outside the project, so
//! it is a separate act, asked for out loud, and it says what it put where:
//!
//!     ~/.local/share/applications/org.cratesound.Player.desktop
//!     ~/.local/share/icons/hicolor/256x256/apps/cratesound.png
//!
//! **It points at a name without a version in it**: `~/Applications/`
//! `CrateSound.AppImage`, or the file `CRATESOUND_APPIMAGE` names. A new
//! version is built under the same name, so nothing in the menu has to be
//! touched, the icon least of all. A menu entry naming a versioned file
//! would have to be rewritten every release.
//!
//! **A step that fails stops it and says so**, with the command that takes
//! out what was already put, rather than saying "Done" over a menu entry
//! that was never written.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

/// The application's own id, and so the entry's name. A Wayland compositor
/// knows a window only by its `app_id`, which GTK takes from the
/// application, and it looks for a desktop entry of that very name to find
/// what the window is called and what it looks like. Named
/// `cratesound.desktop`, the entry would be found by the menu and never by
/// the task bar, which would draw a blank. MPRIS names the same entry (`mpris.rs`,
/// whose test reads this line).
pub const DESKTOP_ID: &str = "org.cratesound.Player";

/// Where the entry and the icon go, under one data folder.
pub struct Places {
    pub apps: PathBuf,
    pub entry: PathBuf,
    pub icon: PathBuf,
}

impl Places {
    pub fn under(data: &Path) -> Places {
        let apps = data.join("applications");
        Places { entry: apps.join(format!("{DESKTOP_ID}.desktop")), icon: data.join("icons/hicolor/256x256/apps/cratesound.png"), apps }
    }
}

pub fn run(args: &[String]) -> ExitCode {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let file = std::env::var_os("CRATESOUND_APPIMAGE").map(PathBuf::from).unwrap_or_else(|| home.join("Applications").join(crate::APPIMAGE_NAME));
    let data = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".local/share"));
    let places = Places::under(&data);

    if args.first().map(String::as_str) == Some("--take-it-out") {
        println!("  taking it out of the menu:");
        take_out(&places);
        println!();
        println!("  Done. The player's file itself is where it was: {}", file.display());
        return ExitCode::SUCCESS;
    }
    if !file.exists() {
        println!("  There is no built player under its lasting name:");
        println!("      {}", file.display());
        println!();
        println!("  Build it there:");
        println!("      cargo xtask appimage ~/Applications");
        return ExitCode::FAILURE;
    }
    println!();
    println!("  putting the icon and the entry in:");
    if let Err(e) = put_in(&file, &places) {
        println!();
        println!("  It failed: {e}. The menu may be half made.");
        println!("  To take out what was already put:  cargo xtask menu --take-it-out");
        return ExitCode::FAILURE;
    }
    println!();
    println!("  Done. CrateSound is in the applications menu.");
    println!();
    println!("  The entry points at the lasting name:");
    println!("      {}", file.display());
    println!("  A new version is built under the same name, and neither the entry");
    println!("  nor the icon has to be touched.");
    println!();
    println!("  Outside the project there are exactly two files, and one command takes both out:");
    println!("      {}", places.entry.display());
    println!("      {}", places.icon.display());
    println!("      cargo xtask menu --take-it-out");
    ExitCode::SUCCESS
}

/// Writes the icon and the entry, saying each step as it takes it.
pub fn put_in(file: &Path, places: &Places) -> Result<(), String> {
    let icon = crate::root().join(crate::ICON);
    if !icon.is_file() {
        return Err(format!("there is no icon at {}", icon.display()));
    }
    let icons = places.icon.parent().expect("the icon has a folder");
    println!("      mkdir -p {} {}", icons.display(), places.apps.display());
    std::fs::create_dir_all(icons).map_err(failed("could not make", icons))?;
    std::fs::create_dir_all(&places.apps).map_err(failed("could not make", &places.apps))?;
    println!("      cp {} {}", icon.display(), places.icon.display());
    std::fs::copy(&icon, &places.icon).map_err(failed("could not write", &places.icon))?;
    // `Exec` is the file itself and nothing else: a link beside a versioned
    // file would make one folder look like it held two players.
    let entry = format!(
        "[Desktop Entry]\nType=Application\nName=CrateSound\nGenericName=Music Player\nComment=A music player whose library is the filesystem\nExec=\"{}\"\nIcon=cratesound\nCategories=AudioVideo;Audio;Player;\nTerminal=false\nStartupNotify=true\nStartupWMClass={DESKTOP_ID}\n",
        file.display()
    );
    std::fs::write(&places.entry, entry).map_err(failed("could not write", &places.entry))?;
    println!("      wrote {}", places.entry.display());
    refresh(&places.apps);
    Ok(())
}

/// The words for a step that failed: what it was, where, and why.
fn failed<'a>(what: &'a str, path: &'a Path) -> impl Fn(std::io::Error) -> String + 'a {
    move |e| format!("{what} {}: {e}", path.display())
}

/// Removes the two files, whether or not they were there.
pub fn take_out(places: &Places) {
    for path in [&places.entry, &places.icon] {
        println!("      rm -f {}", path.display());
        let _ = std::fs::remove_file(path);
    }
    refresh(&places.apps);
}

/// Tells the desktop the menu changed, where it has the tool for it.
fn refresh(apps: &Path) {
    if crate::on_path("update-desktop-database") {
        println!("      update-desktop-database {}", apps.display());
        let _ = Command::new("update-desktop-database").arg(apps).status();
    }
}
