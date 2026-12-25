//! Parses and validates YouTube links.

use anyhow::{Result, bail};
use url::Url;

#[derive(Debug, Clone, PartialEq)]
pub struct Link {
    pub video: Option<String>,
    pub playlist: Option<String>,
}

impl Link {
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        let parsed = if text.contains("://") {
            Url::parse(text)
        } else {
            Url::parse(&format!("https://{text}"))
        };
        let Ok(url) = parsed else {
            bail!("That doesn't look like a valid link");
        };
        if !matches!(url.scheme(), "http" | "https") {
            bail!("The link must start with http:// or https://");
        }

        let host = url.host_str().unwrap_or_default();
        let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
        let param = |name: &str| {
            url.query_pairs()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.into_owned())
        };

        let video = match host {
            "youtu.be" => segments.first().map(|s| s.to_string()),
            "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com" => {
                match segments.as_slice() {
                    ["watch"] => param("v"),
                    ["shorts" | "live" | "embed", id, ..] => Some(id.to_string()),
                    _ => None,
                }
            }
            _ => bail!("Only YouTube links are supported"),
        };
        let video = video.filter(|id| id.len() == 11 && is_id(id));
        let playlist = param("list").filter(|id| is_id(id));

        if video.is_none() && playlist.is_none() {
            bail!("The link doesn't point to a video or a playlist");
        }
        Ok(Self { video, playlist })
    }

    /// Canonical link to the video or, if there is none, to the playlist.
    pub fn url(&self) -> String {
        match &self.video {
            Some(video) => video_url(video),
            None => self.playlist_url().unwrap_or_default(),
        }
    }

    pub fn playlist_url(&self) -> Option<String> {
        let list = self.playlist.as_ref()?;
        // Mixes ("RD..." lists) can only be opened together with their video.
        Some(match &self.video {
            Some(video) => format!("{}&list={list}", video_url(video)),
            None => format!("https://www.youtube.com/playlist?list={list}"),
        })
    }
}

pub fn video_url(id: &str) -> String {
    format!("https://www.youtube.com/watch?v={id}")
}

fn is_id(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_video_links() {
        for text in [
            "https://www.youtube.com/watch?v=jNQXAC9IVRw",
            "  https://youtu.be/jNQXAC9IVRw?si=abc  ",
            "youtube.com/shorts/jNQXAC9IVRw",
            "https://music.youtube.com/watch?v=jNQXAC9IVRw",
        ] {
            let link = Link::parse(text).unwrap();
            assert_eq!(link.video.as_deref(), Some("jNQXAC9IVRw"), "{text}");
            assert_eq!(link.playlist, None, "{text}");
        }
    }

    #[test]
    fn detects_playlists() {
        let both = Link::parse("https://www.youtube.com/watch?v=jNQXAC9IVRw&list=PL123").unwrap();
        assert!(both.video.is_some());
        assert_eq!(both.playlist.as_deref(), Some("PL123"));

        let only = Link::parse("https://www.youtube.com/playlist?list=PL123").unwrap();
        assert_eq!(only.video, None);
        assert_eq!(
            only.playlist_url().unwrap(),
            "https://www.youtube.com/playlist?list=PL123"
        );
    }

    #[test]
    fn rejects_everything_else() {
        for text in [
            "",
            "hello world",
            "https://vimeo.com/123",
            "https://youtube.com.evil.com/watch?v=jNQXAC9IVRw",
            "https://www.youtube.com/@channel",
            "https://www.youtube.com/watch?v=short",
            "ftp://youtube.com/watch?v=jNQXAC9IVRw",
        ] {
            assert!(Link::parse(text).is_err(), "{text}");
        }
    }
}
