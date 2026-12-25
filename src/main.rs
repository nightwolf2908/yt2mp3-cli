mod link;
mod ytdlp;

use std::{
    fmt,
    path::{Path, PathBuf},
    process::ExitCode,
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use clap::Parser;
use indicatif::{ProgressBar, ProgressStyle};
use inquire::{Confirm, InquireError, Select, Text, validator::Validation};

use link::{Link, video_url};
use ytdlp::{Event, Format, Playlist, Video};

const SEARCH_RESULTS: usize = 15;
/// Links looked up at the same time; more could trip YouTube's bot checks.
const PARALLEL_LOOKUPS: usize = 4;

/// Download music and videos from YouTube, step by step.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Video or playlist links (if omitted, you can search or paste them)
    links: Vec<String>,
}

/// A menu option: what is shown and what it stands for.
struct Choice<T>(String, T);

impl<T> Choice<T> {
    fn new(label: impl Into<String>, value: T) -> Self {
        Self(label.into(), value)
    }
}

impl<T> fmt::Display for Choice<T> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Copy)]
enum Source {
    Search,
    Link,
    Links,
}

/// What a link turned out to contain.
enum Found {
    Video(Video),
    Playlist(Playlist),
}

/// A pending download and the folder it goes to.
struct Job<'a> {
    video: &'a Video,
    dir: PathBuf,
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => match error.downcast_ref::<InquireError>() {
            Some(InquireError::OperationCanceled | InquireError::OperationInterrupted) => {
                println!("Cancelled.");
                ExitCode::from(130)
            }
            Some(InquireError::NotTTY) => {
                eprintln!("✗ yt2mp3 is interactive: run it in a terminal");
                ExitCode::FAILURE
            }
            _ => {
                eprintln!("✗ {error:#}");
                ExitCode::FAILURE
            }
        },
    }
}

fn run(cli: Cli) -> Result<()> {
    ytdlp::check_dependencies()?;

    if !cli.links.is_empty() {
        let mut links = Vec::new();
        for text in &cli.links {
            add_links(&mut links, text)?;
        }
        return download_links(links);
    }

    let source = ask(
        "What do you want to do?",
        vec![
            Choice::new("Search by name", Source::Search),
            Choice::new("Paste a link", Source::Link),
            Choice::new("Paste several links", Source::Links),
        ],
    )?;
    match source {
        Source::Search => save_video(&search()?),
        Source::Link => download_link(ask_link()?),
        Source::Links => download_links(ask_links()?),
    }
}

fn search() -> Result<Video> {
    loop {
        let text = Text::new("Search YouTube:")
            .with_validator(|text: &str| {
                Ok(if text.trim().is_empty() {
                    Validation::Invalid("Type a song, artist or video name".into())
                } else {
                    Validation::Valid
                })
            })
            .prompt()?;
        let videos = with_spinner("Searching...", || {
            ytdlp::search(text.trim(), SEARCH_RESULTS)
        })?;
        if videos.is_empty() {
            println!("No results, try another name.");
            continue;
        }

        let mut choices: Vec<_> = videos
            .into_iter()
            .map(|video| Choice(describe(&video), Some(video)))
            .collect();
        choices.push(Choice::new("Search again", None));
        if let Some(video) = ask("Which one?", choices)? {
            return Ok(video);
        }
    }
}

fn download_link(link: Link) -> Result<()> {
    let playlist_url = match (&link.video, link.playlist_url()) {
        (Some(_), Some(url)) => ask(
            "The link includes a playlist. What should I download?",
            vec![
                Choice::new("Just this video", None),
                Choice::new("The whole playlist", Some(url)),
            ],
        )?,
        (_, url) => url,
    };

    match (playlist_url, link.video) {
        (Some(url), _) => download_playlist(&url),
        (None, Some(id)) => download_video(&id),
        (None, None) => unreachable!("Link::parse requires a video or a playlist"),
    }
}

fn download_video(id: &str) -> Result<()> {
    let video = with_spinner("Looking up the video...", || find_video(id))?;

    println!("\n  Title:    {}", video.title());
    println!(
        "  Channel:  {}",
        video.channel.as_deref().unwrap_or("unknown")
    );
    println!(
        "  Duration: {}\n",
        video.duration.map_or("unknown".into(), clock)
    );
    if !confirm("Is this the right one?", true)? {
        println!("Cancelled.");
        return Ok(());
    }
    save_video(&video)
}

fn save_video(video: &Video) -> Result<()> {
    let format = ask_format()?;
    let dir = ask_dir(format)?;

    let mut overwrite = false;
    if let Some(existing) = ytdlp::find_existing(&dir, &video.id, format) {
        println!("You already have it at {}", existing.display());
        overwrite = confirm("Download it again and replace it?", false)?;
        if !overwrite {
            return Ok(());
        }
    }

    let file = download_with_bar(&video_url(&video.id), &dir, format, overwrite)?;
    println!("✓ Saved to {}", file.display());
    Ok(())
}

fn download_playlist(url: &str) -> Result<()> {
    let playlist = with_spinner("Reading the playlist...", || find_playlist(url))?;
    let total = playlist.entries.len();

    println!("\n  Playlist: {}", playlist_name(&playlist));
    if let Some(channel) = &playlist.channel {
        println!("  Channel:  {channel}");
    }
    println!("  Videos:   {total}");
    println!("  Duration: {}\n", clock(total_duration(&playlist)));
    if !confirm(&format!("Download {}?", count_videos(total)), true)? {
        println!("Cancelled.");
        return Ok(());
    }

    let format = ask_format()?;
    let dir = ask_dir(format)?;
    let failed = download_all(&jobs(&[Found::Playlist(playlist)], &dir), format)?;
    report_failures(failed)
}

fn download_links(mut links: Vec<Link>) -> Result<()> {
    if links.len() == 1 {
        return download_link(links.remove(0));
    }

    let (mut found, mut failed) = (Vec::new(), Vec::new());
    let results = with_spinner("Looking up the links...", || Ok(look_up_all(&links)))?;
    println!();
    for (link, result) in links.iter().zip(results) {
        match result {
            Ok(item) => {
                match &item {
                    Found::Video(video) => println!("  • {}", describe(video)),
                    Found::Playlist(playlist) => println!(
                        "  • Playlist: {} ({}, {})",
                        playlist_name(playlist),
                        count_videos(playlist.entries.len()),
                        clock(total_duration(playlist))
                    ),
                }
                found.push(item);
            }
            Err(error) => {
                let url = link.url();
                eprintln!("  ✗ {url}\n    {error:#}");
                failed.push(url);
            }
        }
    }
    println!();
    if found.is_empty() {
        bail!("None of the links can be downloaded");
    }

    let total = jobs(&found, Path::new("")).len();
    if !confirm(&format!("Download {}?", count_videos(total)), true)? {
        println!("Cancelled.");
        return Ok(());
    }

    let format = ask_format()?;
    let dir = ask_dir(format)?;
    failed.extend(download_all(&jobs(&found, &dir), format)?);
    report_failures(failed)
}

/// Looks up every link, keeping the order. In a batch, a link to a video
/// inside a playlist means just that video.
fn look_up_all(links: &[Link]) -> Vec<Result<Found>> {
    let look_up = |link: &Link| match (&link.video, link.playlist_url()) {
        (None, Some(url)) => find_playlist(&url).map(Found::Playlist),
        (Some(id), _) => find_video(id).map(Found::Video),
        (None, None) => unreachable!("Link::parse requires a video or a playlist"),
    };
    links
        .chunks(PARALLEL_LOOKUPS)
        .flat_map(|chunk| {
            thread::scope(|scope| {
                let lookups: Vec<_> = chunk
                    .iter()
                    .map(|link| scope.spawn(move || look_up(link)))
                    .collect();
                lookups
                    .into_iter()
                    .map(|lookup| lookup.join().expect("lookup thread panicked"))
                    .collect::<Vec<_>>()
            })
        })
        .collect()
}

fn find_video(id: &str) -> Result<Video> {
    let video = ytdlp::video_info(&video_url(id))?;
    match video.unavailable_reason() {
        Some(reason) => bail!(reason),
        None => Ok(video),
    }
}

fn find_playlist(url: &str) -> Result<Playlist> {
    let playlist = ytdlp::playlist_info(url)?;
    if playlist.entries.is_empty() {
        bail!("The playlist is empty");
    }
    Ok(playlist)
}

/// Flattens everything into single downloads. Playlists get their own subfolder.
fn jobs<'a>(found: &'a [Found], dir: &Path) -> Vec<Job<'a>> {
    let mut jobs = Vec::new();
    for item in found {
        match item {
            Found::Video(video) => jobs.push(Job {
                video,
                dir: dir.to_path_buf(),
            }),
            Found::Playlist(playlist) => {
                let dir = dir.join(folder_name(playlist_name(playlist)));
                jobs.extend(playlist.entries.iter().map(|video| Job {
                    video,
                    dir: dir.clone(),
                }));
            }
        }
    }
    jobs
}

/// Downloads the jobs one by one and returns the titles of the failed ones.
fn download_all(jobs: &[Job], format: Format) -> Result<Vec<String>> {
    let (mut saved, mut skipped) = (0, 0);
    let mut failed = Vec::new();
    for (index, Job { video, dir }) in jobs.iter().enumerate() {
        println!("[{}/{}] {}", index + 1, jobs.len(), video.title());
        create_dir(dir)?;
        if ytdlp::find_existing(dir, &video.id, format).is_some() {
            println!("  Already downloaded, skipping");
            skipped += 1;
            continue;
        }
        // One broken video shouldn't stop the rest.
        match download_with_bar(&video_url(&video.id), dir, format, false) {
            Ok(file) => {
                println!("  ✓ {}", file.display());
                saved += 1;
            }
            Err(error) => {
                eprintln!("  ✗ {error:#}");
                failed.push(video.title().to_string());
            }
        }
    }
    println!(
        "\nDone: {saved} downloaded, {skipped} already there, {} failed",
        failed.len()
    );
    Ok(failed)
}

fn report_failures(failed: Vec<String>) -> Result<()> {
    if !failed.is_empty() {
        bail!("Could not download:\n  - {}", failed.join("\n  - "));
    }
    Ok(())
}

fn ask_link() -> Result<Link> {
    let text = Text::new("YouTube link:")
        .with_validator(|text: &str| {
            Ok(match Link::parse(text) {
                Ok(_) => Validation::Valid,
                Err(error) => Validation::Invalid(error.to_string().into()),
            })
        })
        .prompt()?;
    Link::parse(&text)
}

fn ask_links() -> Result<Vec<Link>> {
    println!("Paste one link per line. Press Enter on an empty line to finish.");
    let mut links = Vec::new();
    loop {
        let is_first = links.is_empty();
        let text = Text::new(&format!("Link {}:", links.len() + 1))
            .with_validator(move |text: &str| {
                Ok(if text.trim().is_empty() && is_first {
                    Validation::Invalid("Paste at least one link".into())
                } else {
                    match add_links(&mut Vec::new(), text) {
                        Ok(()) => Validation::Valid,
                        Err(error) => Validation::Invalid(error.to_string().into()),
                    }
                })
            })
            .prompt()?;
        if text.trim().is_empty() {
            return Ok(links);
        }
        add_links(&mut links, &text)?;
    }
}

/// Adds the links in `text`, separated by spaces, ignoring repeated ones.
fn add_links(links: &mut Vec<Link>, text: &str) -> Result<()> {
    for word in text.split_whitespace() {
        let link = Link::parse(word).with_context(|| word.to_string())?;
        if !links.contains(&link) {
            links.push(link);
        }
    }
    Ok(())
}

fn ask<T>(question: &str, choices: Vec<Choice<T>>) -> Result<T> {
    Ok(Select::new(question, choices)
        .with_help_message("↑↓ to move, Enter to select, type to filter")
        .prompt()?
        .1)
}

fn confirm(question: &str, default: bool) -> Result<bool> {
    Ok(Confirm::new(question).with_default(default).prompt()?)
}

fn ask_format() -> Result<Format> {
    let is_audio = ask(
        "Which format?",
        vec![
            Choice::new("MP3 (audio only)", true),
            Choice::new("MP4 (video)", false),
        ],
    )?;
    if is_audio {
        ask(
            "Which quality?",
            vec![
                Choice::new("192 kbps (recommended)", Format::Mp3(192)),
                Choice::new("320 kbps (larger file)", Format::Mp3(320)),
                Choice::new("128 kbps (smaller file)", Format::Mp3(128)),
            ],
        )
    } else {
        ask(
            "Which quality?",
            vec![
                Choice::new("Up to 1080p (recommended)", Format::Mp4(Some(1080))),
                Choice::new("Up to 720p (smaller file)", Format::Mp4(Some(720))),
                Choice::new("Best available", Format::Mp4(None)),
            ],
        )
    }
}

fn ask_dir(format: Format) -> Result<PathBuf> {
    let default = match format {
        Format::Mp3(_) => dirs::audio_dir(),
        Format::Mp4(_) => dirs::video_dir(),
    }
    .or_else(dirs::download_dir)
    .unwrap_or_else(|| PathBuf::from("."));

    let answer = Text::new("Where should I save it?")
        .with_default(&default.to_string_lossy())
        .prompt()?;
    let dir = expand_home(answer.trim());
    create_dir(&dir)?;
    dir.canonicalize()
        .with_context(|| format!("Could not open {}", dir.display()))
}

fn create_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("Could not create the folder {}", dir.display()))
}

fn expand_home(path: &str) -> PathBuf {
    match (path.strip_prefix('~'), dirs::home_dir()) {
        (Some(""), Some(home)) => home,
        (Some(rest), Some(home)) if rest.starts_with('/') => home.join(&rest[1..]),
        _ => PathBuf::from(path),
    }
}

fn with_spinner<T>(message: &'static str, work: impl FnOnce() -> Result<T>) -> Result<T> {
    let spinner = ProgressBar::new_spinner().with_message(message);
    spinner.enable_steady_tick(Duration::from_millis(100));
    let result = work();
    spinner.finish_and_clear();
    result
}

fn download_with_bar(url: &str, dir: &Path, format: Format, overwrite: bool) -> Result<PathBuf> {
    let spinner_style = ProgressStyle::with_template("  {spinner} {msg}")?;
    let bar_style = ProgressStyle::with_template(
        "  [{bar:30}] {percent:>3}%  {bytes}/{total_bytes}  {bytes_per_sec}  {eta} left",
    )?
    .progress_chars("=> ");

    let bar = ProgressBar::new_spinner()
        .with_style(spinner_style.clone())
        .with_message("Preparing...");
    bar.enable_steady_tick(Duration::from_millis(100));

    let mut downloading = false;
    let result = ytdlp::download(url, dir, format, overwrite, |event| match event {
        Event::Progress {
            done,
            total: Some(total),
        } => {
            if !downloading {
                downloading = true;
                bar.set_style(bar_style.clone());
                bar.reset();
            }
            bar.set_length(total);
            bar.set_position(done);
        }
        Event::Progress { total: None, .. } => bar.set_message("Downloading..."),
        Event::Downloaded => {
            downloading = false;
            bar.set_style(spinner_style.clone());
            bar.set_message("Processing...");
        }
    });
    bar.finish_and_clear();
    result
}

fn playlist_name(playlist: &Playlist) -> &str {
    playlist.title.as_deref().unwrap_or("Playlist")
}

fn total_duration(playlist: &Playlist) -> f64 {
    playlist.entries.iter().filter_map(|v| v.duration).sum()
}

fn count_videos(count: usize) -> String {
    format!("{count} video{}", if count == 1 { "" } else { "s" })
}

/// One-line summary: title, channel and duration.
fn describe(video: &Video) -> String {
    let mut line = shorten(video.title(), 60);
    if let Some(channel) = &video.channel {
        line += &format!(" - {}", shorten(channel, 25));
    }
    if let Some(duration) = video.duration {
        line += &format!(" ({})", clock(duration));
    }
    line
}

fn shorten(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.into();
    }
    let start: String = text.chars().take(max - 1).collect();
    format!("{}…", start.trim_end())
}

fn clock(seconds: f64) -> String {
    let s = seconds.round() as u64;
    let (hours, minutes, seconds) = (s / 3600, s / 60 % 60, s % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// Turns a playlist title into a safe folder name.
fn folder_name(title: &str) -> String {
    let clean: String = title
        .chars()
        .map(|c| {
            if c.is_control() || r#"/\:*?"<>|"#.contains(c) {
                '_'
            } else {
                c
            }
        })
        .take(60)
        .collect();
    let clean = clean.trim().trim_matches('.');
    if clean.is_empty() {
        "Playlist".into()
    } else {
        clean.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_several_links() {
        let mut links = Vec::new();
        add_links(
            &mut links,
            "youtu.be/jNQXAC9IVRw  youtu.be/aqz-KE-bpKQ youtu.be/jNQXAC9IVRw",
        )
        .unwrap();
        assert_eq!(links.len(), 2);
        assert!(add_links(&mut links, "youtu.be/jNQXAC9IVRw nope").is_err());
    }

    #[test]
    fn shortens_long_titles() {
        assert_eq!(shorten("Beyoncé", 7), "Beyoncé");
        assert_eq!(shorten("Metallica", 7), "Metall…");
    }

    #[test]
    fn formats_durations() {
        assert_eq!(clock(19.0), "0:19");
        assert_eq!(clock(3725.0), "1:02:05");
    }

    #[test]
    fn folder_names_stay_inside_the_chosen_dir() {
        assert_eq!(folder_name("Rock / Pop"), "Rock _ Pop");
        assert_eq!(folder_name(".."), "Playlist");
        assert_eq!(folder_name("../../etc"), "_.._etc");
    }
}
