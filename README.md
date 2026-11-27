# CrateSound

A native Linux music player built on one idea: **your library is your
folder structure**. `Artist/Album/Track` on disk is what you see in the
application. Nothing is copied, moved or renamed, and no separate
database is ever built.

## What it does

**Library.** Tree straight from your folders, natural sort, per-track
durations and album cover thumbnails resolved in the background. A
multi-disc release — tracks in `CD1/`, `CD2/`, `Disc 1/` — is read as
one album, in disc order. Live filesystem watching, search (`Ctrl+F`).
"Remove from Library" hides tracks from view without touching a single
file, and remembers that across restarts; **Library Folders…** lists
the folders the library is built from and takes one back out again. Optional chronological album ordering, taking the year
from the folder name. Optional tidying of display names — `2004 - Album
[XLLP 183]` shown as `Album`, with the folder on disk untouched.

**Playback.** Gapless, shuffle, repeat (track/album/playlist), seeking.
Double-clicking a track plays it with Next/Previous browsing the rest of
its album, leaving the Queue alone. Full `.cue` support, including
multi-file (two-sided vinyl) sheets, UTF-16 sheets from Windows
rippers, and sheets written in Windows-1251. ReplayGain volume normalisation from tags the files already
carry, album gain by default, with clipping protection. MPRIS2 for lock
screen and media keys. Optional close-to-tray. Clicking the cover art
reveals the playing track in the library.

**Metadata.** Cover art read from the album folder first, the file's own
embedded picture second. Lyrics from a `.lrc` file beside the track, in UTF-8 or
Windows-1251.
Optional, always-confirmed tag and cover fill-in from MusicBrainz with
an iTunes fallback — never overwriting anything already present, and
reporting every failure with its specific reason instead of failing
quietly.

**Interface.** Dark, deliberately restrained, on a consistent 8px grid.
Three languages: English, Russian and Spanish.

## Reliability

The library reads what is really on disk: a multi-disc release is one
album in the tree, a folder-level cue sheet covering a subfolder lists
its audio once, and adding a folder that sits inside one already in the
library scans nothing a second time. Names in Cyrillic sort as one
alphabet rather than two blocks; cue sheets and lyrics in Windows-1251
keep their words.

The window follows the library: removing a track, or deleting a file on
disk, updates an album that is already open, without it being collapsed
and reopened. Running times past an hour read as hours. Album artwork
is decoded to the size it is drawn at, so a large library's covers take
a few megabytes of memory rather than over a gigabyte.

Failures are not silent: the session file is replaced whole rather
than written into, so a crash cannot leave it half written; a filename
that is not valid UTF-8 does not stop the session being saved; an
unplugged drive does not stop every other folder being watched; a
nonsense number in the session file, or an MPRIS client sending an
absurd position, does not take the application down. Repeat Track
repeats indefinitely, also on machines where the player's completion
fallback does the work.

## Privacy

No telemetry, no analytics, no phone-home, no API keys. Two functions in
the entire codebase make network requests, to three named services
(MusicBrainz, the Cover Art Archive, iTunes), sending nothing but
artist and album text, and only when you explicitly ask. Lyrics and
cover art are read from disk and never fetched implicitly. The full
audit is in `docs/VERIFICATION.md`.

## Formal verification

**There is none.** No part of the player carries a machine-checked
proof. The play queue's index arithmetic, the part most easily got
wrong, is held by property tests over random queues and random
sequences of transport commands. `docs/VERIFICATION.md` says what each
check holds and what nothing checks; read it before relying on any of
it.

## Layout

    src/                    the player
    xtask/                  the project's own commands, in Rust like the player
    docs/                   VERIFICATION.md and BUILDING.md
    design/                 the icon

## Building

    cargo build --release                       # needs GTK4 and GStreamer dev packages
    cargo xtask verify                          # build, tests and lints
    cargo xtask appimage <folder>               # the one-file AppImage
    cargo xtask check-appimage [<file>]         # the suite for the AppImage and the menu entry
    cargo xtask menu [--take-it-out]            # the installed AppImage in the desktop's menu

See `docs/BUILDING.md` for the full dependency list.

## The AppImage

`cargo xtask menu` expects the installed player at
`~/Applications/CrateSound.AppImage`, or the file `CRATESOUND_APPIMAGE`
names. `cargo xtask appimage` needs `mksquashfs` and the AppImage
runtime; name the runtime with `APPIMAGE_RUNTIME=<the file>`.

## Licence

MIT, see `LICENSE`.
