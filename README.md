# music-player-rs

A terminal music player built with `ratatui`.

![music-player-rs screenshot](./screenshot.png)

It can:

- browse local folders and media files
- browse and play `.m3u` and `.m3u8` playlist files
- play audio files directly
- extract audio from local video files before playback
- accept YouTube links and queue them for playback
- export playlist files from a selected item or the active queue
- show a colored TUI with progress, status, and loading overlays
- use vim-style navigation and playback keys
- support mouse selection, wheel scrolling, and click-to-seek

## Requirements

- Rust toolchain
- `ffmpeg` available on `PATH`
- an audio output device

Notes:

- Local video and some non-direct audio formats are converted through `ffmpeg`.
- On first YouTube use, the app installs a local `yt-dlp` binary into its cache directory automatically.

## Run

```bash
cargo run -- /path/to/music
```

If no path is given, the app uses the current directory:

```bash
cargo run
```

You can also point it at a file path; the app will use that file's parent directory as the browser root.

## Controls

- `j` / `k`: move selection
- `gg` / `G`: jump to top or bottom
- `h`: go to parent directory
- `l` or `Enter`: open directory or play selected file
- `p`: play selection, or recursively play a directory
- `Space`: pause or resume
- `n` / `b`: next or previous track in queue
- `H` / `L`: seek backward or forward 5 seconds
- `m`: make a playlist file from the selected directory, media file, or playlist
- `M`: save the active queue as a playlist file
- `+` / `-`: volume up or down
- `y`: open YouTube URL prompt
- `r`: rescan current directory
- `q`: quit
- left click: select a browser row, click the selected row again to open or play it, or click the Now Playing panel to play or pause
- right click: play the clicked browser selection immediately, or click the Now Playing panel to stop playback
- mouse wheel: move the browser selection
- click or drag the progress bar: seek within the current track

## Supported Media

The browser includes both audio and common video containers, including:

- `mp3`
- `flac`
- `wav`
- `m4a`
- `ogg`
- `opus`
- `aac`
- `mp4`
- `mkv`
- `webm`
- `mov`
- `avi`
- `mpeg`
- `mpg`
- `m3u`
- `m3u8`

Direct playback is used where possible. Formats outside the direct-play set are prepared in the background while the UI shows a loading spinner.

## Playlists

The app supports standard M3U playlists.

- Local media entries are loaded from absolute paths, or from paths relative to the playlist file.
- YouTube URLs inside playlist files are supported and will be fetched when playback reaches them.
- `m` exports a playlist from the current selection.
- `M` saves the current queue to a new playlist file in the current directory.

## YouTube

Press `y`, paste a YouTube URL, and press `Enter`.

The app fetches video metadata, downloads the best available audio stream with `yt-dlp`, converts it to a cached MP3, and then plays it through the same queue system as local media.

## GitHub Actions

The repo includes two GitHub Actions workflows:

- `.github/workflows/ci.yml`: runs `cargo fmt --check`, `cargo check`, and `cargo test` on pushes and pull requests
- `.github/workflows/release.yml`: on pushes to `master` or `main`, creates the next `vX.Y.Z` tag, builds release binaries for Linux, macOS, and Windows, and publishes them to a GitHub release

Tag behavior:

- If the pushed commit already has a `v*` tag, that tag is reused.
- If no release tags exist yet, the first release tag is `v` plus the Cargo package version.
- After that, each new push increments the patch version automatically.
