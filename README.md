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

For running prebuilt release binaries:

- [`ffmpeg`](https://ffmpeg.org/download.html) available on `PATH`

For building from source:

- Rust toolchain
- [`ffmpeg`](https://ffmpeg.org/download.html) available on `PATH`

Notes:

- Local video and some non-direct audio formats are converted through [`ffmpeg`](https://ffmpeg.org/download.html).
- [`yt-dlp`](https://github.com/yt-dlp/yt-dlp) is not bundled in release archives; the app installs a local copy into its cache directory automatically on first YouTube use.
- [`ffmpeg`](https://ffmpeg.org/download.html) is not bundled in release archives; users should install it themselves because shipping per-platform `ffmpeg` binaries would make releases much heavier and more fragile.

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

Direct playback is used where possible. Formats outside the direct-play set are prepared in the background while the UI shows a loading spinner.

## Playlists

The app supports standard M3U playlists.

- Local media entries are loaded from absolute paths, or from paths relative to the playlist file.
- YouTube URLs inside playlist files are supported and will be fetched when playback reaches them.
- `m` exports a playlist from the current selection.
- `M` saves the current queue to a new playlist file in the current directory.

## YouTube

Press `y`, paste a YouTube URL, and press `Enter`.

The app fetches video metadata, downloads the best available audio stream with [`yt-dlp`](https://github.com/yt-dlp/yt-dlp), converts it to a cached MP3, and then plays it through the same queue system as local media.
