# What is checked, and what is not

Every claim here names what checks it. A check that cannot run says so and is never counted as passed.

## `cargo xtask verify`

One line at its end: `CrateSound, held: N          wrong: N          not run: N`.

- `cargo check`, the tests in debug and in release, `clippy -D warnings`, over the player and `xtask`.
- **No `unsafe` code** in `src/`, counted line by line: so miri has nothing of the project's to check, and is not run.
  What lies beyond the project's Rust is the C libraries (GTK, GStreamer), which miri cannot see either.

## What the tests hold

- **The queue and the transport**: property tests (`player.rs`, `queue_properties`, `transport_properties`) over
  random queues and random sequences of transport commands (`arbitrary_transport_sequences_leave_a_usable_state`).
- **What is heard**: a real `playbin3` into a fake sink (`player.rs`, `what_is_heard`): gapless hand-offs, repeat,
  short tracks, a file that fails mid-queue, cue tracks. No sound device is used.
- **The music files, written safely**: tags go into a copy, which is read back for its tags and decoded for its sound before
  it is renamed over the file (`tag_fill.rs`); a write that changes the sound is refused and the file is left to the
  byte. Playlists and the session are replaced whole (`whole_file.rs`).
- **The readers**: cue sheets, `.lrc` lyrics, ReplayGain tags and names, with property tests over arbitrary input;
  playlists by examples; text in UTF-8, UTF-16 and Windows-1251.
- **The online lookup's choice**, offline: an answer is taken only when its artist and title are the ones asked for, by
  whole words; no thumbnail is taken for a cover; MusicBrainz's first-release date is kept. The lookup asked of the
  services themselves is a test of its own, ignored, run only by hand (it reaches the network).
- **MPRIS and the tray** against a `dbus-daemon` of the tests' own, never the session's bus.
- **The translations**: every key in all three languages, the same placeholders in each.

## `cargo xtask check-appimage [<file>]`

The bundle and the menu entry: the icon, the `.desktop` file, and, with a file named, the player inside it equal to
what this source builds, byte for byte, the icon theme able to find its own icon, and the formats the bundle's own
GStreamer opens. Without a file named, the checks that ask the file say `not run`.

**Check the file, not only the source.** A bundle can be wrong while every test is green: it can carry a stale release
binary, or an icon theme whose cache cannot find its own icon. Only the built file shows either, which is why the
recipe builds before it carries and `check-appimage` asks the file itself.

## Not checked

- GStreamer's own validation (`gst-validate`) and its leak tracer over a play of a generated corpus of every container
  and odd tag.
- **lofty 0.21.1 breaks a FLAC with no PADDING block** when any tag is written into it (the first byte of the first
  audio frame, 0xFF, becomes 0x04). The fill refuses such a write by its sound check;
  `lofty_writes_a_flac_with_no_room_whole` holds the fault itself and is not run until lofty is updated.
- The tray and the media widget on each desktop: by hand only.
