//! Everything that talks to yt-dlp.

use std::{
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
};

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;

const PROGRESS: &str = "@progress";
const FILE: &str = "@file ";

#[derive(Debug, Clone, Copy)]
pub enum Format {
    /// Bitrate in kbps.
    Mp3(u16),
    /// Maximum resolution; `None` means the best available.
    Mp4(Option<u16>),
}

impl Format {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Mp3(_) => "mp3",
            Self::Mp4(_) => "mp4",
        }
    }

    fn args(self) -> Vec<String> {
        let args: Vec<String> = match self {
            Self::Mp3(kbps) => vec![
                "--format=bestaudio/best".into(),
                "--extract-audio".into(),
                "--audio-format=mp3".into(),
                format!("--audio-quality={kbps}K"),
                "--embed-thumbnail".into(),
                "--convert-thumbnails=jpg".into(),
            ],
            Self::Mp4(height) => {
                let res = height.map_or("res".to_string(), |h| format!("res:{h}"));
                vec![
                    "--format=bv*+ba/b".into(),
                    // At the same resolution, H.264 and AAC play on more devices.
                    format!("--format-sort={res},vcodec:h264,acodec:aac"),
                    "--merge-output-format=mp4".into(),
                    "--remux-video=mp4".into(),
                ]
            }
        };
        args
    }
}

#[derive(Debug, Deserialize)]
pub struct Video {
    pub id: String,
    pub title: Option<String>,
    pub channel: Option<String>,
    pub duration: Option<f64>,
    pub live_status: Option<String>,
}

impl Video {
    pub fn title(&self) -> &str {
        self.title.as_deref().unwrap_or(&self.id)
    }

    /// Why the video can't be downloaded yet, if that's the case.
    pub fn unavailable_reason(&self) -> Option<&'static str> {
        match self.live_status.as_deref() {
            Some("is_live") => Some("It's a live stream; try again when it ends"),
            Some("is_upcoming") => Some("The video hasn't premiered yet"),
            _ => None,
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct Playlist {
    pub title: Option<String>,
    pub channel: Option<String>,
    #[serde(default)]
    pub entries: Vec<Video>,
}

#[derive(Debug, PartialEq)]
pub enum Event {
    Progress {
        done: u64,
        total: Option<u64>,
    },
    /// One file finished; another one or the conversion may follow.
    Downloaded,
}

fn command() -> Command {
    let mut cmd = Command::new("yt-dlp");
    // The user's config could change the output we parse.
    cmd.args(["--ignore-config", "--no-warnings", "--color=never"])
        .stdin(Stdio::null());
    cmd
}

pub fn check_dependencies() -> Result<()> {
    let missing: Vec<&str> = [
        ("yt-dlp", "--version"),
        ("ffmpeg", "-version"),
        ("ffprobe", "-version"),
    ]
    .into_iter()
    .filter(|(program, flag)| {
        !Command::new(program)
            .arg(flag)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    })
    .map(|(program, _)| program)
    .collect();

    if !missing.is_empty() {
        bail!(
            "Missing dependencies: {}\n\n  Arch:           sudo pacman -S yt-dlp ffmpeg\n  \
             Fedora:         sudo dnf install yt-dlp ffmpeg\n  \
             Debian/Ubuntu:  sudo apt install yt-dlp ffmpeg\n  \
             macOS:          brew install yt-dlp ffmpeg",
            missing.join(", ")
        );
    }
    Ok(())
}

pub fn video_info(url: &str) -> Result<Video> {
    query(url, "--no-playlist")
}

pub fn playlist_info(url: &str) -> Result<Playlist> {
    query(url, "--yes-playlist")
}

pub fn search(text: &str, limit: usize) -> Result<Vec<Video>> {
    // Channels and live streams share the results but can't be downloaded.
    let results: Playlist = query(&format!("ytsearch{limit}:{text}"), "--no-playlist")?;
    Ok(results
        .entries
        .into_iter()
        .filter(|video| video.id.len() == 11 && video.unavailable_reason().is_none())
        .collect())
}

fn query<T: serde::de::DeserializeOwned>(url: &str, mode: &str) -> Result<T> {
    let output = command()
        .args(["--dump-single-json", "--flat-playlist", mode, "--", url])
        .output()
        .context("Could not run yt-dlp")?;
    if !output.status.success() {
        return Err(explain(&String::from_utf8_lossy(&output.stderr)));
    }
    serde_json::from_slice(&output.stdout).context("yt-dlp returned an unexpected response")
}

/// Finds an earlier download of the same video and format.
pub fn find_existing(dir: &Path, id: &str, format: Format) -> Option<PathBuf> {
    let suffix = format!("[{id}].{}", format.extension());
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .find(|entry| entry.file_name().to_string_lossy().ends_with(&suffix))
        .map(|entry| entry.path())
}

pub fn download(
    url: &str,
    dir: &Path,
    format: Format,
    overwrite: bool,
    mut on_event: impl FnMut(Event),
) -> Result<PathBuf> {
    let mut cmd = command();
    cmd.args([
        "--no-playlist",
        "--newline",
        "--progress",
        "--embed-metadata",
    ])
    .arg(format!(
        "--progress-template=download:{PROGRESS} %(progress.status)s \
             %(progress.downloaded_bytes)s %(progress.total_bytes)s \
             %(progress.total_bytes_estimate)s"
    ))
    .arg(format!("--print=after_move:{FILE}%(filepath)s"))
    // Caps the title to stay under the 255-byte file name limit.
    .arg("--output=%(title).180B [%(id)s].%(ext)s")
    .arg("--paths")
    .arg(dir)
    .args(format.args());
    if overwrite {
        cmd.arg("--force-overwrites");
    }
    let mut child = cmd
        .args(["--", url])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Could not run yt-dlp")?;

    // Read separately so yt-dlp can't block on a full pipe.
    let mut stderr = child.stderr.take().expect("stderr is piped");
    let errors = thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stderr.read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    });

    let mut file = None;
    let stdout = child.stdout.take().expect("stdout is piped");
    for line in BufReader::new(stdout).lines() {
        let line = line.context("Could not read yt-dlp's output")?;
        if let Some(path) = line.strip_prefix(FILE) {
            file = Some(PathBuf::from(path));
        } else if let Some(event) = parse_progress(&line) {
            on_event(event);
        }
    }

    let status = child.wait()?;
    let errors = errors.join().unwrap_or_default();
    if !status.success() {
        return Err(explain(&errors));
    }
    file.ok_or_else(|| anyhow!("yt-dlp finished without reporting where it saved the file"))
}

fn parse_progress(line: &str) -> Option<Event> {
    let mut fields = line.trim().strip_prefix(PROGRESS)?.split_whitespace();
    let status = fields.next()?;
    if status == "finished" {
        return Some(Event::Downloaded);
    }
    // Unknown values arrive as "NA" and estimates have decimals.
    let mut number = || fields.next()?.parse::<f64>().ok().map(|n| n as u64);
    let done = number()?;
    let exact = number();
    let estimate = number();
    Some(Event::Progress {
        done,
        total: exact.or(estimate),
    })
}

/// Turns the most common yt-dlp errors into something readable.
fn explain(stderr: &str) -> anyhow::Error {
    let detail = stderr
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("ERROR: "))
        .unwrap_or(stderr.trim());
    let has = |needles: &[&str]| needles.iter().any(|needle| detail.contains(needle));

    let friendly = if has(&["Private video", "video is private"]) {
        "The video is private"
    } else if has(&["not a bot"]) {
        "YouTube wants to verify you're not a bot; wait a while and try again"
    } else if has(&["confirm your age", "age-restricted"]) {
        "The video is age-restricted and requires signing in"
    } else if has(&["members-only", "available to this channel's members"]) {
        "The video is for channel members only"
    } else if has(&["in your country", "in your location"]) {
        "The video is not available in your country"
    } else if has(&[
        "Failed to resolve",
        "name resolution",
        "Network is unreachable",
        "Connection refused",
        "timed out",
    ]) {
        "Could not reach YouTube; check your internet connection"
    } else if has(&[
        "HTTP Error 403",
        "Requested format is not available",
        "Unable to extract",
    ]) {
        "YouTube rejected the download; updating yt-dlp usually fixes it"
    } else if has(&["playlist does not exist", "unviewable"]) {
        "The playlist doesn't exist or is private"
    } else if has(&[
        "Video unavailable",
        "video is unavailable",
        "not available",
        "has been removed",
    ]) {
        "The video is unavailable"
    } else if has(&["No space left"]) {
        "No space left on the disk"
    } else {
        "yt-dlp could not complete the operation"
    };
    anyhow!("{friendly}\n  Details: {detail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_progress_lines() {
        assert_eq!(
            parse_progress("@progress downloading 1024 4096 NA"),
            Some(Event::Progress {
                done: 1024,
                total: Some(4096)
            })
        );
        assert_eq!(
            parse_progress("@progress downloading 1024 NA 5000.7"),
            Some(Event::Progress {
                done: 1024,
                total: Some(5000)
            })
        );
        assert_eq!(
            parse_progress("@progress downloading 1024 NA NA"),
            Some(Event::Progress {
                done: 1024,
                total: None
            })
        );
        assert_eq!(
            parse_progress("@progress finished 1 1 NA"),
            Some(Event::Downloaded)
        );
        assert_eq!(parse_progress("[youtube] something else"), None);
    }

    #[test]
    fn explains_known_errors() {
        let error = explain("ERROR: [youtube] abc: Private video. Sign in").to_string();
        assert!(error.starts_with("The video is private"));
    }
}
