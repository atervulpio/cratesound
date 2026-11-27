# Building from source

## System dependencies (Ubuntu / Pop!_OS / Debian)

```sh
sudo apt-get update
sudo apt-get install -y \
    build-essential pkg-config \
    libgtk-4-dev libglib2.0-dev \
    libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev \
    gstreamer1.0-plugins-good gstreamer1.0-plugins-bad \
    gstreamer1.0-plugins-ugly gstreamer1.0-libav
```

The `gstreamer1.0-plugins-*` packages provide MP3/AAC/ALAC/Opus
decoding. Without them only formats whose decoders are already present
will play, usually FLAC, Ogg and WAV.

HTTPS is handled by `rustls`, a pure-Rust implementation, so no OpenSSL
development package is needed.

## Rust

```sh
cargo build --release
./target/release/cratesound
```

The project builds on Rust 1.75; several dependency versions are pinned
in `Cargo.lock` to keep it building on distribution toolchains without
`rustup`.

## Checking

Nothing beyond the packages above needs installing to check this
project. Everything the project checks, in one command:

```sh
cargo xtask verify
```

## Verifying MPRIS

With the player running:

```sh
gdbus introspect --session --dest org.mpris.MediaPlayer2.cratesound \
    --object-path /org/mpris/MediaPlayer2
```

## Troubleshooting

```sh
CRATESOUND_TRACE=1 ./cratesound   # prints each startup stage and
                                  # detailed cover/tag/advance tracing
GSK_RENDERER=cairo ./cratesound   # forces GTK's software renderer
```

Session state lives in `~/.config/cratesound/state.json` — plain JSON,
safe to delete, never affects your music files.
