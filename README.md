# watch-rs 🎬

A tiny, zero-dependency Rust media player that supervises **VLC** over its
local HTTP interface and remembers exactly where you left off — file, timestamp,
and audio level — so a folder of episodes or movies just resumes.

> No external crates. Single self-contained binary. Starts in single-digit
> milliseconds.

## Features

- **True resume** — restores the last file, position, and volume.
- **Folder-aware** — plays everything in a directory, in order.
- **VLC-driven** — uses your installed VLC; no bundled player.
- **Locking** — prevents two instances fighting over the same folder.
- **Zero dependencies** — nothing to download, resolve, or audit.

## Build

```sh
cargo build --release
```

The binary lands at `target/release/watch` (or `watch.exe` on Windows).

## Usage

```
watch            # play / resume the current folder
watch menu       # interactive picker
watch status     # show saved place
watch from E03   # jump to an episode
watch next       # next item
watch prev       # previous item
watch help       # full command & config reference
```

## Project layout

```
src/
  main.rs        entry point
  config.rs      configuration
  library.rs     media discovery & ordering
  session.rs     playback session control
  state.rs       persisted resume state
  vlc.rs         VLC HTTP interface
  ...
```

## License

MIT — see [LICENSE](LICENSE).