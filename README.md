# yt2mp3

Guided CLI to download audio (MP3) or video (MP4) from YouTube.

Requires [yt-dlp](https://github.com/yt-dlp/yt-dlp) and [ffmpeg](https://ffmpeg.org).

## Install

You need [Rust](https://rustup.rs) to build it. Clone the repo, then pick one option:

```sh
git clone https://github.com/nightwolf2908/yt2mp3-cli.git
cd yt2mp3-cli
```

**Option 1: `cargo install`.** The binary goes to `~/.cargo/bin`, which must be in
your `PATH`:

```sh
cargo install --path .

fish_add_path ~/.cargo/bin                                  # fish
echo 'export PATH="$HOME/.cargo/bin:$PATH"' >> ~/.bashrc    # bash
```

**Option 2: copy the binary** to `~/.local/bin`, which many distros already have in
the `PATH`:

```sh
cargo build --release
install -Dm755 target/release/yt2mp3 ~/.local/bin/yt2mp3
```

## Usage

```sh
yt2mp3                      # search by name, or paste one or several links
yt2mp3 '<link>'             # quote links: the shell interprets ? and &
yt2mp3 '<link>' '<link>'    # several links with the same format and quality
```

Playlists are saved in their own subfolder and videos you already have are skipped.
When downloading several links, a link to a video inside a playlist downloads only
that video; use the playlist's own link to get all of it.

If YouTube starts rejecting downloads, update yt-dlp.

Only download content that is yours, freely licensed, or that you have permission for.

## License

[MIT](LICENSE)
