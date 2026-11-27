//! **`cargo xtask check-appimage [<file>]`: what holds the one file a
//! person is actually handed, and the menu entry that launches it.**
//!
//! **It does not build.** Building is a release build of the whole player,
//! minutes on a machine somebody is using; making a file is
//! `cargo xtask appimage`'s job, out loud.
//!
//! **And it does not open the installed player.** The checks that ask the file
//! itself run only on a file named on the command line, one built into a
//! folder here such as `target/appimage`, and without one they say `not run`
//! with that reason. The menu's checks are asked with a stand-in.
//!
//! The name the recipe writes and the name the menu points at are one
//! constant, `APPIMAGE_NAME`, and the icon is a PNG: both are held by the
//! tests in `main.rs`, where the compiler and `cargo test` keep them.

use crate::{menu, output_of, root, succeeds, Yard, APPIMAGE_NAME, ICON};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

/// What held, what was wrong, and what could not be asked: said when the
/// suite ends however it ends.
struct Tally {
    held: u32,
    wrong: u32,
    not_run: u32,
}

impl Tally {
    fn held(&mut self) {
        self.held += 1;
    }
    fn fell(&mut self, why: impl AsRef<str>) {
        self.wrong += 1;
        println!("  APPIMAGE  {}", why.as_ref());
    }
    fn not_run(&mut self, why: impl AsRef<str>) {
        self.not_run += 1;
        println!("  NOT RUN  {}", why.as_ref());
    }
    fn holds(&mut self, true_: bool, why: impl AsRef<str>) {
        if true_ {
            self.held()
        } else {
            self.fell(why)
        }
    }
}

impl Drop for Tally {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.wrong += 1;
        }
        println!();
        println!("the one file, and the menu entry that launches it, held: {}          wrong: {}          not run: {}", self.held, self.wrong, self.not_run);
    }
}

pub fn run(args: &[String]) -> ExitCode {
    let mut tally = Tally { held: 0, wrong: 0, not_run: 0 };
    let Ok(yard) = Yard::new("appimage-check") else {
        tally.fell("could not make a yard under target/");
        return ExitCode::FAILURE;
    };
    let file = match args.first() {
        Some(named) => match Path::new(named).canonicalize() {
            Ok(file) if file.is_file() => Some(file),
            _ => {
                tally.fell(format!("there is no file at {named}"));
                return ExitCode::FAILURE;
            }
        },
        None => {
            println!("  (the installed player is outside this project and is not opened; to ask");
            println!("   a file, build one here and name it: cargo xtask appimage target/appimage");
            println!("   && cargo xtask check-appimage target/appimage/{APPIMAGE_NAME})");
            None
        }
    };

    match &file {
        Some(file) => the_file(file, &yard.0, &mut tally),
        None => {
            for arm in ["it says of itself that it is an AppImage", "the sum beside it", "its icon in both places", "its entry names an icon inside it", "it opens the formats it lists", "the player inside the file is this source", "the file's own theme can find its icon"] {
                tally.not_run(format!("{arm}: no built file was named"));
            }
        }
    }
    the_menu(&yard.0, &mut tally);

    if tally.wrong == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn the_file(file: &Path, yard: &Path, tally: &mut Tally) {
    let bytes = std::fs::read(file).unwrap_or_default();

    // --- it says of itself that it is an AppImage: an ELF whose ninth, tenth
    // and eleventh bytes are the type 2 AppImage magic, asked of the bytes,
    // not the name.
    tally.holds(bytes.starts_with(b"\x7fELF") && bytes.get(8..11) == Some(b"AI\x02"), "the file does not say it is an AppImage");

    // --- the sum written beside it is the sum of it.
    let dir = file.parent().unwrap_or(Path::new("."));
    let sum = file.with_file_name(format!("{}.sha256", file.file_name().unwrap_or_default().to_string_lossy()));
    if !sum.is_file() {
        tally.fell("there is no sum beside the file");
    } else {
        tally.holds(succeeds(Command::new("sha256sum").arg("-c").arg(&sum).current_dir(dir).stdout(Stdio::null()).stderr(Stdio::null())), "the sum beside the file is not the sum of the file");
    }

    let unpacked = succeeds(Command::new(file).arg("--appimage-extract").current_dir(yard).stdout(Stdio::null()).stderr(Stdio::null()));
    let app = yard.join("squashfs-root");
    if !unpacked || !app.is_dir() {
        for arm in ["its icon in both places", "its entry names an icon inside it", "it opens the formats it lists", "the player inside the file is this source", "the file's own theme can find its icon"] {
            tally.not_run(format!("{arm}: the file would not unpack here"));
        }
        return;
    }

    // --- it carries its own icon in both places an AppImage is read from:
    // `.DirIcon` for a file manager, the theme for a desktop that unpacks it.
    let icon = std::fs::read(root().join(ICON)).ok();
    let theme = app.join("usr/share/icons/hicolor");
    let themed = theme.join("256x256/apps/cratesound.png");
    tally.holds(icon.is_some() && std::fs::read(app.join(".DirIcon")).ok() == icon && std::fs::read(&themed).ok() == icon, format!("the file does not carry {ICON} in both places"));

    // --- and its own entry names an icon that is really in it.
    let named = std::fs::read_dir(&app).into_iter().flatten().flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x == "desktop")).and_then(|entry| std::fs::read_to_string(entry).ok()).and_then(|text| text.lines().find_map(|l| l.strip_prefix("Icon=").map(str::to_string))).unwrap_or_default();
    tally.holds(!named.is_empty() && theme.join(format!("256x256/apps/{named}.png")).is_file(), format!("the entry inside the file names an icon that is not inside it: '{named}'"));

    the_formats(&app, yard, tally);
    the_player_is_this_source(&app, tally);

    // --- the file's own theme can find its icon. GTK trusts a theme's
    // `icon-theme.cache` over its folder, and a cache copied from the
    // building machine may never have heard of `cratesound`: the window's
    // icon and the tray's would resolve to nothing everywhere but there. No cache at all is
    // the other right answer: GTK then scans, slower and correct.
    let cache = theme.join("icon-theme.cache");
    if !themed.is_file() {
        tally.fell("the file carries no icon at hicolor/256x256/apps/cratesound.png");
    } else if !cache.is_file() {
        tally.held();
    } else {
        let cache = std::fs::read(&cache).unwrap_or_default();
        tally.holds(cache.windows(10).any(|w| w == b"cratesound"), "the file's own icon theme cache does not know 'cratesound': the icon is carried and cannot be found");
    }
}

/// **It opens the formats the library lists, with what it carries.** The
/// library can list a format the bundle carries nothing to open while
/// every other check here is green. A short file of
/// each format this machine can write is opened by GStreamer with the
/// bundle's plugins and libraries only, as `AppRun` sets them. Musepack has
/// no encoder here and is not asked; APE, ALAC and DSD are libav's and not
/// carried.
fn the_formats(app: &Path, yard: &Path, tally: &mut Tally) {
    let formats = yard.join("formats");
    let _ = std::fs::create_dir_all(&formats);
    let (mut opened, mut refused) = (Vec::new(), Vec::new());
    for (ext, chain) in [("wav", &["wavenc"][..]), ("aiff", &["aiffmux"]), ("flac", &["flacenc"]), ("opus", &["opusenc", "!", "oggmux"]), ("ogg", &["vorbisenc", "!", "oggmux"]), ("mp3", &["lamemp3enc"]), ("wv", &["wavpackenc"])] {
        let sample = formats.join(format!("sample.{ext}"));
        let wrote = succeeds(Command::new("gst-launch-1.0").args(["-q", "audiotestsrc", "num-buffers=20", "!", "audioconvert", "!", "audioresample", "!"]).args(chain).args(["!", "filesink"]).arg(format!("location={}", sample.display())).stdout(Stdio::null()).stderr(Stdio::null()));
        if !wrote {
            continue;
        }
        let read = succeeds(
            Command::new("gst-launch-1.0")
                .env_clear()
                .env("HOME", yard)
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("LD_LIBRARY_PATH", app.join("usr/lib"))
                .env("GST_PLUGIN_SYSTEM_PATH_1_0", app.join("usr/lib/gstreamer-1.0"))
                .env("GST_PLUGIN_PATH_1_0", "")
                .env("GST_PLUGIN_SCANNER_1_0", app.join("usr/lib/gstreamer-1.0/gst-plugin-scanner"))
                .env("GST_REGISTRY_1_0", yard.join("registry.bin"))
                .args(["-q", "filesrc"])
                .arg(format!("location={}", sample.display()))
                .args(["!", "decodebin", "!", "audioconvert", "!", "fakesink"])
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
        );
        if read { opened.push(ext) } else { refused.push(ext) }
    }
    if !refused.is_empty() {
        tally.fell(format!("the file's own GStreamer could not open: {} (it opened: {})", refused.join(" "), opened.join(" ")));
    } else if !opened.is_empty() {
        println!("  (the file's own GStreamer opened: {})", opened.join(" "));
        tally.held();
    } else {
        tally.not_run("it opens the formats it lists: this machine could write none of them");
    }
}

/// **The file carries this source, and not whatever was lying about.** A
/// recipe that asks only whether a binary *exists* can carry one a week
/// old. What is
/// inside the file must be byte for byte what this source builds, and the
/// comparison is only worth making against a build that is current, so with
/// a stale `target/release` it says it cannot tell.
fn the_player_is_this_source(app: &Path, tally: &mut Tally) {
    let built = root().join("target/release/cratesound");
    let Ok(built_at) = std::fs::metadata(&built).and_then(|m| m.modified()) else {
        tally.not_run("there is no local release build to compare the file against");
        return;
    };
    if let Some(newer) = newer_than(&[root().join("src"), root().join("Cargo.toml"), root().join("Cargo.lock")], built_at) {
        tally.not_run(format!("the local release build is older than {}: nothing here can say what the file carries", newer.display()));
        return;
    }
    let inside = app.join("usr/bin/cratesound");
    match (std::fs::read(&inside), std::fs::read(&built)) {
        (Err(_), _) => tally.fell("the file carries no player at usr/bin/cratesound"),
        (Ok(a), Ok(b)) if a == b => tally.held(),
        _ => {
            let sum = |p: &Path| output_of(Command::new("sha256sum").arg(p)).map(|s| s[..12].to_string()).unwrap_or_default();
            tally.fell(format!("the player inside the file is not the one this source builds: {} against {}", sum(&inside), sum(&built)));
        }
    }
}

/// The first file under these paths changed after `than`.
fn newer_than(paths: &[PathBuf], than: std::time::SystemTime) -> Option<PathBuf> {
    paths.iter().find_map(|path| {
        let meta = std::fs::metadata(path).ok()?;
        if meta.is_dir() {
            let inner: Vec<PathBuf> = std::fs::read_dir(path).ok()?.flatten().map(|e| e.path()).collect();
            newer_than(&inner, than)
        } else {
            meta.modified().ok().filter(|m| *m > than).map(|_| path.clone())
        }
    })
}

/// **The menu entry launches the file it was given, carries the icon, and
/// goes away**, asked against a data folder of its own and a stand-in file,
/// so the suite never writes into whoever's menu is running it.
fn the_menu(yard: &Path, tally: &mut Tally) {
    let standin = yard.join("Applications").join(APPIMAGE_NAME);
    let _ = std::fs::create_dir_all(standin.parent().unwrap_or(yard));
    let _ = std::fs::write(&standin, b"");
    let places = menu::Places::under(&yard.join("data"));
    if let Err(e) = menu::put_in(&standin, &places) {
        tally.fell(format!("the menu entry was not written: {e}"));
    }
    let exec = std::fs::read_to_string(&places.entry).ok().and_then(|text| text.lines().find_map(|l| l.strip_prefix("Exec=").map(str::to_string))).unwrap_or_default();
    tally.holds(exec == format!("\"{}\"", standin.display()), format!("the menu entry does not launch the file it was given: '{exec}'"));
    tally.holds(std::fs::read(&places.icon).ok().is_some_and(|icon| Some(icon) == std::fs::read(root().join(ICON)).ok()), format!("the menu entry was written and the icon was not, or is not {ICON}"));
    menu::take_out(&places);
    tally.holds(!places.entry.exists() && !places.icon.exists(), "taking it out of the menu left something behind");
}
