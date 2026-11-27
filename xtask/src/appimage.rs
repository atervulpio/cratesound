//! **`cargo xtask appimage <folder>`: one file that becomes theirs on
//! another machine.**
//!
//! The shape: walk what the program reaches for, carry it, leave the lowest
//! layer to the machine, plus what a GTK4 program needs beyond its
//! libraries and could not be guessed at: settings schemas, the network and
//! TLS modules, and an icon theme to resolve names out of.
//!
//! **Where it goes is a word you have to say, and there is no default.** The
//! installed player is `~/Applications/CrateSound.AppImage`, and replacing it
//! is the user's decision; a tool whose default overwrote it would be
//! deciding that for them. A build for checking goes into a folder of its
//! own, such as `target/appimage`, and `cargo xtask check-appimage` asks
//! about it there.
//!
//! **The version is the one in `Cargo.toml`**, compiled into the player and
//! shown in its About window: one number, in one place, never in the file's
//! name (`APPIMAGE_NAME`).
//!
//! **What is carried, and why:**
//!
//!   the program itself ......... built here first, so the file is this source
//!   what it reaches for ........ every library `ldd` names, less the lowest
//!                                layer, which comes from the machine by design
//!   gio modules ................ without them nothing resolves a proxy or TLS
//!   glib schemas ............... GTK reads its own settings out of them and
//!                                aborts, loudly, where they are missing
//!   the Adwaita icon theme ..... every icon in the window is a *name*, and a
//!                                name with no theme behind it draws nothing
//!   GStreamer and its plugins .. named one by one rather than swept up
//!
//! **`gst-libav` is not carried, by decision**: 219.5 MB against 31.3 for
//! every format GStreamer decodes on its own, and what is lost is ALAC (and
//! APE and DSD). WAV, AIFF and Musepack are GStreamer's own and are carried.
//!
//! **Image loaders are not carried.** gdk-pixbuf
//! 2.44 decodes through glycin, whose loaders are separate programs under
//! /usr/lib/glycin-loaders, found through absolute paths in their own
//! configuration. What is missing: carrying them and their configuration so
//! they resolve inside the bundle. Without it a cover decodes on a machine
//! that has glycin's loaders and not on one that lacks them; the music plays
//! either way.

use crate::{copy_tree, make_runnable, on_path, output_of, root, succeeds, Yard, APPIMAGE_NAME, ICON};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

const PLUGINS: &[&str] = &[
    "coreelements", "playback", "typefindfunctions", "audioconvert", "audioresample", "volume", "autodetect", "pulseaudio", "alsa", "flac", "ogg", "opus", "vorbis", "wavpack", "faad", "mpg123", "audioparsers", "isomp4", "matroska", "id3demux", "apetag", "wavparse", "aiff", "musepack",
];

/// **The lowest layer is not carried.** A program bringing its own C library
/// is a program refusing to run on the machine it was put on.
const THEIRS: &[&str] = &["ld-linux-x86-64.so.2", "libc.so.6", "libm.so.6", "libpthread.so.0", "libdl.so.2", "librt.so.1", "libgcc_s.so.1", "libstdc++.so.6", "libresolv.so.2"];

/// **The bundle's launcher, and the one piece of shell this project
/// keeps.** An AppImage runs whatever is called `AppRun` at its root, and
/// before the player starts, the loader has to be told where the carried
/// libraries are (`LD_LIBRARY_PATH`), which a program cannot do for itself
/// once it is running. It prints the line it runs before running it.
const APP_RUN: &str = r#"#!/bin/sh
here=$(dirname "$(readlink -f "$0")")
export LD_LIBRARY_PATH="$here/usr/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
export GST_PLUGIN_SYSTEM_PATH_1_0="$here/usr/lib/gstreamer-1.0"
export GST_PLUGIN_PATH_1_0="$here/usr/lib/gstreamer-1.0"
export GST_PLUGIN_SCANNER_1_0="$here/usr/lib/gstreamer-1.0/gst-plugin-scanner"
export GST_REGISTRY_1_0="${XDG_CACHE_HOME:-$HOME/.cache}/cratesound-gst-registry.bin"
export GIO_MODULE_DIR="$here/usr/lib/gio/modules"
export XDG_DATA_DIRS="$here/usr/share:${XDG_DATA_DIRS:-/usr/local/share:/usr/share}"
export PATH="$here/usr/bin:$PATH"
echo "  starting:"
echo "      $here/usr/bin/cratesound $*"
echo
exec "$here/usr/bin/cratesound" "$@"
"#;

const DESKTOP: &str = "[Desktop Entry]\nType=Application\nName=CrateSound\nComment=A music player whose library is the filesystem\nExec=AppRun\nIcon=cratesound\nCategories=AudioVideo;Audio;Player;\nTerminal=false\n";

fn say(line: impl AsRef<str>) {
    println!("  {}", line.as_ref());
}

pub fn run(args: &[String]) -> ExitCode {
    let Some(folder) = args.first() else {
        say("Say where it goes:");
        say("    cargo xtask appimage <folder>");
        println!();
        say("The installed player is ~/Applications/CrateSound.AppImage;");
        say("only what its owner has called ready goes there.");
        return ExitCode::FAILURE;
    };
    match make(Path::new(folder)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            say(e);
            ExitCode::FAILURE
        }
    }
}

fn make(folder: &Path) -> Result<(), String> {
    // The folder is read from where it was named, before anything moves.
    std::fs::create_dir_all(folder).map_err(|e| format!("could not make {}: {e}", folder.display()))?;
    let out = folder.canonicalize().map_err(|e| e.to_string())?;
    let here = root();
    let version = std::fs::read_to_string(here.join("Cargo.toml")).ok().and_then(|toml| toml.lines().find_map(|l| l.strip_prefix("version = \"")?.strip_suffix('"').map(str::to_string))).ok_or("Cargo.toml says no version")?;

    // **The recipe builds it, and that is not a convenience.** Asking only
    // whether a file is there could ship a stale binary: `cargo test
    // --release` does not build the plain binary. Building costs nothing when it is already current.
    say("building the player, so that what goes in the file is this source:");
    if !succeeds(Command::new("cargo").args(["build", "--release", "--package", "cratesound"]).current_dir(&here)) {
        return Err("the player did not build".into());
    }
    let program = here.join("target/release/cratesound");
    if !program.is_file() {
        return Err(format!("the player did not build and left nothing at {}", program.display()));
    }

    // **Somebody else's, and fetched rather than read where it lies.** The
    // AppImage runtime is the little program that mounts the rest of the file
    // and runs what is inside it; every AppImage begins with the same one.
    let Some(carrier) = std::env::var_os("APPIMAGE_RUNTIME").map(|p| std::path::absolute(PathBuf::from(p)).unwrap_or_default()).filter(|p| p.is_file()) else {
        return Err("no AppImage runtime: name the file with APPIMAGE_RUNTIME=<the file>, fetched once by\n      wget -O <the file> https://github.com/AppImage/type2-runtime/releases/download/continuous/runtime-x86_64".into());
    };
    if !on_path("mksquashfs") {
        return Err("no `mksquashfs`, and an AppImage is a runtime with a squashfs after it.".into());
    }

    let yard = Yard::new("appimage-yard").map_err(|e| e.to_string())?;
    let app = yard.0.join("AppDir");
    for dir in ["usr/bin", "usr/lib/gstreamer-1.0", "usr/lib/gio/modules", "usr/share/glib-2.0/schemas", "usr/share/icons/hicolor/256x256/apps"] {
        std::fs::create_dir_all(app.join(dir)).map_err(|e| e.to_string())?;
    }

    let bundle = Bundle { lib: app.join("usr/lib") };
    bundle.carry(&program, &app.join("usr/bin"))?;
    for plugin in PLUGINS {
        let found = output_of(Command::new("gst-inspect-1.0").arg(plugin)).and_then(|text| text.lines().find_map(|l| l.strip_prefix("  Filename").map(|rest| rest.trim().to_string())));
        let Some(path) = found else { return Err(format!("this machine has no GStreamer plugin called `{plugin}`")) };
        bundle.carry(Path::new(&path), &app.join("usr/lib/gstreamer-1.0"))?;
    }
    if let Some(scanner) = ["/usr/lib/gstreamer-1.0/gst-plugin-scanner", "/usr/libexec/gstreamer-1.0/gst-plugin-scanner"].iter().map(Path::new).find(|p| p.is_file()) {
        bundle.carry(scanner, &app.join("usr/lib/gstreamer-1.0"))?;
    }
    // What a GTK4 program needs that is not a library, each put here because
    // leaving it out breaks something visible.
    for module in std::fs::read_dir("/usr/lib/gio/modules").into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "so")) {
        bundle.carry(&module, &app.join("usr/lib/gio/modules"))?;
    }
    std::fs::copy("/usr/share/glib-2.0/schemas/gschemas.compiled", app.join("usr/share/glib-2.0/schemas/gschemas.compiled")).map_err(|_| "no compiled glib schemas at /usr/share/glib-2.0/schemas")?;
    for theme in ["Adwaita", "hicolor"] {
        copy_tree(&Path::new("/usr/share/icons").join(theme), &app.join("usr/share/icons").join(theme)).map_err(|_| format!("no {theme} icon theme at /usr/share/icons"))?;
    }

    std::fs::write(app.join("AppRun"), APP_RUN).map_err(|e| e.to_string())?;
    make_runnable(&app.join("AppRun")).map_err(|e| e.to_string())?;

    // **The icon, in three places, because an AppImage is read three ways**:
    // `.DirIcon` and the root picture for a file manager, and the theme inside
    // the bundle, so `Icon=cratesound` resolves for the window and the tray.
    let icon = here.join(ICON);
    let themed = app.join("usr/share/icons/hicolor/256x256/apps/cratesound.png");
    for to in [&themed, &app.join("cratesound.png"), &app.join(".DirIcon")] {
        std::fs::copy(&icon, to).map_err(|_| format!("the icon is not here: {}", icon.display()))?;
    }
    // **And the theme has to be told, or the icon is in the file and
    // invisible.** `hicolor` comes whole from the building machine, its
    // `icon-theme.cache` with it, and GTK trusts that cache over the folder:
    // a cache that has never heard of `cratesound` resolves the name to
    // nothing on every machine but the one it was made on. Rebuilt, the cache
    // knows the name; where the tool is missing the stale cache is removed,
    // and a scan is slower than a cache and right.
    let theme = app.join("usr/share/icons/hicolor");
    match ["gtk4-update-icon-cache", "gtk-update-icon-cache"].into_iter().find(|tool| on_path(tool)) {
        Some(tool) => {
            if !succeeds(Command::new(tool).args(["-q", "-f", "-t"]).arg(&theme)) {
                return Err("the icon theme cache did not rebuild".into());
            }
        }
        None => {
            let _ = std::fs::remove_file(theme.join("icon-theme.cache"));
        }
    }
    std::fs::write(app.join("cratesound.desktop"), DESKTOP).map_err(|e| e.to_string())?;

    // --- and it becomes one file: `mksquashfs` takes every core it
    // can see by default.
    let squashfs = yard.0.join("inside.squashfs");
    let squashed = Command::new("mksquashfs").arg(&app).arg(&squashfs).args(["-root-owned", "-noappend", "-comp", "zstd", "-Xcompression-level", "19", "-all-time", "0", "-mkfs-time", "0", "-no-progress", "-quiet"]).status();
    if !squashed.is_ok_and(|s| s.success()) {
        return Err("mksquashfs did not make the file system".into());
    }
    // **Written beside, then put in place.** Written straight into the old
    // name, a player running from that very file would have it rewritten
    // under it.
    // A rename swaps the name and leaves the running one its own file.
    let fresh = out.join(format!(".{APPIMAGE_NAME}.new"));
    let mut whole = std::fs::read(&carrier).map_err(|e| e.to_string())?;
    whole.extend(std::fs::read(&squashfs).map_err(|e| e.to_string())?);
    std::fs::write(&fresh, &whole).map_err(|e| e.to_string())?;
    make_runnable(&fresh).map_err(|e| e.to_string())?;
    let file = out.join(APPIMAGE_NAME);
    std::fs::rename(&fresh, &file).map_err(|e| e.to_string())?;
    let sum = output_of(Command::new("sha256sum").arg(APPIMAGE_NAME).current_dir(&out)).ok_or("sha256sum could not sum the file")?;
    std::fs::write(out.join(format!("{APPIMAGE_NAME}.sha256")), &sum).map_err(|e| e.to_string())?;

    say(file.display().to_string());
    say(format!("version {version}, from Cargo.toml; the About window shows it, the file's name does not carry it"));
    say(format!("{:.0} MB, {} files inside", whole.len() as f64 / 1e6, crate::count_files(&app)));
    say(format!("{}…", &sum[..16]));
    Ok(())
}

/// The bundle's library folder, where everything a carried file reaches
/// for goes.
struct Bundle {
    lib: PathBuf,
}

impl Bundle {
    /// One file into `to`, and every library it reaches for into `usr/lib`.
    /// `ldd` names them all, the libraries of libraries too, so one asking
    /// is the whole walk: asking each carried library again would find every
    /// file already there.
    fn carry(&self, file: &Path, to: &Path) -> Result<(), String> {
        let name = file.file_name().ok_or("a file with no name")?;
        let target = to.join(name);
        if target.exists() {
            return Ok(());
        }
        std::fs::copy(file, &target).map_err(|e| format!("could not carry {}: {e}", file.display()))?;
        for line in output_of(Command::new("ldd").arg(file)).unwrap_or_default().lines() {
            let Some((_, rest)) = line.split_once("=> ") else { continue };
            let path = PathBuf::from(rest.split(" (0x").next().unwrap_or(rest).trim());
            let Some(base) = path.file_name().and_then(|n| n.to_str()) else { continue };
            if !path.is_file() || THEIRS.contains(&base) || self.lib.join(base).exists() {
                continue;
            }
            std::fs::copy(&path, self.lib.join(base)).map_err(|e| format!("could not carry {}: {e}", path.display()))?;
        }
        Ok(())
    }
}
