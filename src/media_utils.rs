use anyhow::Result;
use base64::Engine;
use lazy_static::lazy_static;
use regex::Regex;
use serenity::model::channel::{Embed, Message};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::{error, info};

/// Media in conversation context older than this is not attached to Gemini
/// requests. Without a limit, an image posted hours ago (e.g. a command
/// response) gets re-sent and commented on as if it were current.
pub const CONTEXT_MEDIA_MAX_AGE: Duration = Duration::from_secs(30 * 60);

/// Discord snowflake epoch (2015-01-01T00:00:00Z) in Unix milliseconds.
const DISCORD_EPOCH_MS: u64 = 1_420_070_400_000;

/// Upper bound on base64 data kept in the download cache.
const MAX_CACHE_BYTES: usize = 48_000_000;

lazy_static! {
    /// Discord CDN attachment URLs embed the attachment's snowflake ID, which
    /// encodes its creation time: .../attachments/<channel>/<attachment>/<file>
    static ref ATTACHMENT_ID_REGEX: Regex = Regex::new(r"/attachments/\d+/(\d+)/").unwrap();
    static ref YOUTUBE_URL_REGEX: Regex = Regex::new(
        r"(?:https?://)?(?:www\.)?(?:youtube\.com/watch\?v=|youtu\.be/|youtube\.com/shorts/)[\w\-]+"
    )
    .unwrap();
    static ref MEDIA_URL_REGEX: Regex =
        Regex::new(r"\[(Image|Video|GIF): [^|]+ \| ([^|]+) \| (https?://[^\]]+)\]").unwrap();
    static ref MEDIA_STRIP_REGEX: Regex =
        Regex::new(r"\[(Image|Video|GIF): ([^|]+) \| [^|]+ \| https?://[^\]]+\]").unwrap();
}

/// A media item extracted from a Discord message
#[derive(Debug, Clone)]
pub struct MediaItem {
    pub mime_type: String,
    pub data: String, // base64-encoded
    /// Display name of the person who posted this media, if known from context.
    pub author: Option<String>,
}

/// A YouTube URL found in message text
#[derive(Debug, Clone)]
pub struct YouTubeUrl {
    pub url: String,
}

const MAX_INLINE_SIZE: usize = 15_000_000; // ~15MB before base64

const IMAGE_TYPES: &[&str] = &["image/png", "image/jpeg", "image/webp", "image/gif"];
const VIDEO_TYPES: &[&str] = &[
    "video/mp4",
    "video/webm",
    "video/quicktime",
    "video/mpeg",
    "video/x-flv",
];

/// Extract downloadable image/video attachments from a message
pub async fn extract_media_from_message(
    http_client: &reqwest::Client,
    msg: &Message,
) -> Vec<MediaItem> {
    let mut items = Vec::new();

    for attachment in &msg.attachments {
        let content_type = attachment.content_type.as_deref().unwrap_or("");

        let is_image = IMAGE_TYPES.iter().any(|t| content_type.starts_with(t));
        let is_video = VIDEO_TYPES.iter().any(|t| content_type.starts_with(t));

        if !is_image && !is_video {
            continue;
        }

        if attachment.size as usize > MAX_INLINE_SIZE {
            info!(
                "Skipping attachment {} ({} bytes) - too large for inline",
                attachment.filename, attachment.size
            );
            continue;
        }

        match download_attachment(http_client, &attachment.url, content_type).await {
            Ok((mime_type, data)) => {
                items.push(MediaItem {
                    mime_type,
                    data,
                    author: None,
                });
                info!(
                    "Extracted media: {} ({}, {} bytes)",
                    attachment.filename, content_type, attachment.size
                );
            }
            Err(e) => {
                error!(
                    "Failed to download attachment {}: {:?}",
                    attachment.filename, e
                );
            }
        }
    }

    // Also check referenced message (reply-to) for attachments
    if let Some(ref referenced) = msg.referenced_message {
        for attachment in &referenced.attachments {
            let content_type = attachment.content_type.as_deref().unwrap_or("");

            let is_image = IMAGE_TYPES.iter().any(|t| content_type.starts_with(t));
            let is_video = VIDEO_TYPES.iter().any(|t| content_type.starts_with(t));

            if !is_image && !is_video {
                continue;
            }

            if attachment.size as usize > MAX_INLINE_SIZE {
                continue;
            }

            match download_attachment(http_client, &attachment.url, content_type).await {
                Ok((mime_type, data)) => {
                    items.push(MediaItem {
                        mime_type,
                        data,
                        author: None,
                    });
                    info!(
                        "Extracted media from referenced message: {} ({})",
                        attachment.filename, content_type
                    );
                }
                Err(e) => {
                    error!(
                        "Failed to download referenced attachment {}: {:?}",
                        attachment.filename, e
                    );
                }
            }
        }
    }

    items
}

/// Extract YouTube URLs from message text
pub fn extract_youtube_urls(text: &str) -> Vec<YouTubeUrl> {
    YOUTUBE_URL_REGEX
        .find_iter(text)
        .map(|m| YouTubeUrl {
            url: m.as_str().to_string(),
        })
        .collect()
}

/// Describe attachments, stickers, and embeds as text tags for context storage
/// (image/video attachments include the URL for later retrieval).
pub fn describe_attachments(msg: &Message) -> String {
    let mut tags = Vec::new();

    // File attachments (images, videos, other files)
    for attachment in &msg.attachments {
        let content_type = attachment.content_type.as_deref().unwrap_or("unknown");
        if IMAGE_TYPES.iter().any(|t| content_type.starts_with(t)) {
            tags.push(format!(
                "[Image: {} | {} | {}]",
                attachment.filename, content_type, attachment.url
            ));
        } else if VIDEO_TYPES.iter().any(|t| content_type.starts_with(t)) {
            tags.push(format!(
                "[Video: {} | {} | {}]",
                attachment.filename, content_type, attachment.url
            ));
        } else {
            tags.push(format!("[File: {}]", attachment.filename));
        }
    }

    // Stickers (posted with no text, otherwise stored as empty content)
    for sticker in &msg.sticker_items {
        tags.push(format!("[Sticker: {}]", sticker.name));
    }

    // Embeds (GIFs from Tenor/Giphy/Klipy, unfurled links, etc.)
    tags.extend(msg.embeds.iter().filter_map(describe_embed));

    tags.join(" ")
}

fn is_youtube(embed: &Embed) -> bool {
    let provider = embed
        .provider
        .as_ref()
        .and_then(|p| p.name.as_deref())
        .unwrap_or("");
    let url = embed.url.as_deref().unwrap_or("");
    provider.eq_ignore_ascii_case("YouTube")
        || url.contains("youtube.com/")
        || url.contains("youtu.be/")
}

/// The URL of an embed's still image, preferring Discord's proxy copy (the
/// original host often refuses bots). An embed's own `url` is usually the web
/// page it unfurls, not media, so it is never used as the media URL.
fn embed_image_url(embed: &Embed) -> Option<&str> {
    let thumbnail = embed
        .thumbnail
        .as_ref()
        .map(|t| t.proxy_url.as_deref().unwrap_or(&t.url));
    let image = embed
        .image
        .as_ref()
        .map(|i| i.proxy_url.as_deref().unwrap_or(&i.url));
    thumbnail.or(image).filter(|u| !u.is_empty())
}

/// A context tag for one embed. Animated and image embeds point at their still
/// image so it can be shown to the model; YouTube videos and anything without
/// an image become links with their titles.
pub fn describe_embed(embed: &Embed) -> Option<String> {
    let kind = embed.kind.as_deref().unwrap_or("");
    let link = || {
        let url = embed.url.as_deref()?;
        Some(match &embed.title {
            Some(title) => format!("[Link: {title} | {url}]"),
            None => format!("[Link: {url}]"),
        })
    };
    if matches!(kind, "gifv" | "video" | "image") && !is_youtube(embed) {
        if let Some(media) = embed_image_url(embed) {
            // The type is a hint; the downloaded bytes decide.
            return Some(if kind == "image" {
                format!("[Image: embed | image | {media}]")
            } else {
                format!("[GIF: animated | image | {media}]")
            });
        }
    }
    link()
}

/// Rules for which media in the conversation context may be attached to a request.
#[derive(Debug, Clone, Default)]
pub struct MediaContextPolicy {
    /// The bot's own name. Media posted by the bot (including command
    /// responses like `!frinkiac`) is never attached from context: the model
    /// ends up commenting on the bot's own output as though it were new.
    pub bot_name: String,
    /// Skip media older than this. Only applies to media whose age can be
    /// determined (Discord CDN attachments); other URLs are left eligible.
    pub max_age: Option<Duration>,
}

impl MediaContextPolicy {
    /// Standard policy: exclude the bot's own media and anything stale.
    pub fn standard(bot_name: &str) -> Self {
        Self {
            bot_name: bot_name.to_string(),
            max_age: Some(CONTEXT_MEDIA_MAX_AGE),
        }
    }
}

/// True if a context-line author is the bot itself. Context lines label the
/// bot as "Crow", "Crow (you)" or "Crow (you) [command response]".
pub(crate) fn is_bot_author(author: &str, bot_name: &str) -> bool {
    let bot = bot_name.trim().to_lowercase();
    if bot.is_empty() {
        return false;
    }
    let author = author.trim().to_lowercase();
    author == bot || author.starts_with(&format!("{bot} (you)"))
}

/// Creation time (Unix ms) of a Discord CDN attachment, decoded from the
/// snowflake ID in its URL. None for URLs that aren't Discord attachments.
fn attachment_timestamp_ms(url: &str) -> Option<u64> {
    let id: u64 = ATTACHMENT_ID_REGEX
        .captures(url)?
        .get(1)?
        .as_str()
        .parse()
        .ok()?;
    Some((id >> 22) + DISCORD_EPOCH_MS)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Extract image/video URLs from context text along with the posting author.
/// Context lines are formatted "DisplayName: content...[Image: ...]", so the
/// author is the text before the first ": " on the line containing the media tag.
/// Media excluded by `policy` is dropped first, then the `max_items` most
/// recent remaining items are returned.
pub fn extract_media_urls_from_context(
    text: &str,
    max_items: usize,
    policy: &MediaContextPolicy,
    now_ms: u64,
) -> Vec<(String, String, Option<String>)> {
    let mut items: Vec<(String, String, Option<String>)> = Vec::new();

    for line in text.lines() {
        // Author is the segment before the first ": " on the line, if present.
        let author = line
            .find(": ")
            .map(|idx| line[..idx].trim().to_string())
            .filter(|a| !a.is_empty());

        if let Some(a) = &author {
            if is_bot_author(a, &policy.bot_name) {
                continue;
            }
        }

        for cap in MEDIA_URL_REGEX.captures_iter(line) {
            let mime = cap[2].trim().to_string();
            let url = cap[3].trim().to_string();

            if let (Some(max_age), Some(posted_ms)) =
                (policy.max_age, attachment_timestamp_ms(&url))
            {
                if now_ms.saturating_sub(posted_ms) > max_age.as_millis() as u64 {
                    continue;
                }
            }

            items.push((mime, url, author.clone()));
        }
    }

    // Keep only the most recent items
    if items.len() > max_items {
        items = items.split_off(items.len() - max_items);
    }
    items
}

/// Strip media URLs from context text for display (keep just filename)
pub fn strip_media_urls_from_context(text: &str) -> String {
    MEDIA_STRIP_REGEX
        .replace_all(text, |caps: &regex::Captures| {
            let kind = &caps[1];
            let name = caps[2].trim();
            format!("[{kind}: {name}]")
        })
        .to_string()
}

/// Download media items from URLs found in context text.
/// Returns up to max_items MediaItems that pass `policy`, silently skipping
/// failures. Downloads are served from `cache` when possible, so the same
/// image isn't re-fetched on every request while it stays in context.
pub async fn fetch_media_from_context(
    http_client: &reqwest::Client,
    cache: &MediaCache,
    text: &str,
    max_items: usize,
    policy: &MediaContextPolicy,
) -> Vec<MediaItem> {
    let urls = extract_media_urls_from_context(text, max_items, policy, now_ms());
    let mut items = Vec::new();
    // The tag's type is only a hint; the downloaded bytes decide.
    for (_tagged_mime, url, author) in urls {
        if let Some((mime, data)) = cache.get(&url) {
            info!("Context media cache hit: {} posted by {:?}", url, author);
            items.push(MediaItem {
                mime_type: mime,
                data,
                author,
            });
            continue;
        }
        match download_context_media(http_client, &url).await {
            Ok((mime, data)) => {
                info!(
                    "Fetched context media: {} ({}) posted by {:?}",
                    url, mime, author
                );
                cache.insert(&url, &mime, data.clone());
                items.push(MediaItem {
                    mime_type: mime,
                    data,
                    author,
                });
            }
            Err(e) => {
                info!(
                    "Failed to fetch context media {}: {:?} (may be expired)",
                    url, e
                );
            }
        }
    }
    items
}

/// Small in-memory cache of downloaded (base64) media, bounded by total size.
/// Keyed by URL without its query string: Discord's signed CDN parameters
/// change when links are refreshed, but the attachment ID in the path doesn't.
#[derive(Clone, Default)]
pub struct MediaCache {
    inner: Arc<Mutex<CacheState>>,
}

#[derive(Default)]
struct CacheState {
    /// (key, (media type, base64 data)), oldest first.
    entries: VecDeque<(String, (String, String))>,
    bytes: usize,
}

impl MediaCache {
    fn key(url: &str) -> &str {
        url.split('?').next().unwrap_or(url)
    }

    /// The cached (media type, base64 data) for `url`.
    pub fn get(&self, url: &str) -> Option<(String, String)> {
        let key = Self::key(url);
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state
            .entries
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, entry)| entry.clone())
    }

    pub fn insert(&self, url: &str, mime: &str, data: String) {
        if data.len() > MAX_CACHE_BYTES {
            return;
        }
        let key = Self::key(url).to_string();
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());

        if let Some(pos) = state.entries.iter().position(|(k, _)| *k == key) {
            if let Some((_, (_, old))) = state.entries.remove(pos) {
                state.bytes -= old.len();
            }
        }
        state.bytes += data.len();
        state.entries.push_back((key, (mime.to_string(), data)));

        // Evict oldest entries until back under the size cap.
        while state.bytes > MAX_CACHE_BYTES {
            match state.entries.pop_front() {
                Some((_, (_, evicted))) => state.bytes -= evicted.len(),
                None => break,
            }
        }
    }
}

/// Download a URL and return base64-encoded content
/// The media type of a file, from its first bytes. `None` for anything that
/// isn't an image or video Gemini accepts (an HTML page, for one). Tags in the
/// stored context can name the wrong type, and a web page sent as an image
/// makes Gemini reject the whole request, so downloads are checked this way.
pub fn sniff_media_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        // ISO media: MP4, or QuickTime when the brand says so.
        if &bytes[8..12] == b"qt  " {
            Some("video/quicktime")
        } else {
            Some("video/mp4")
        }
    } else if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        Some("video/webm")
    } else {
        None
    }
}

/// Download a file: its bytes and the Content-Type it was served with.
async fn download(http_client: &reqwest::Client, url: &str) -> Result<(Vec<u8>, String)> {
    let response = http_client.get(url).send().await?;
    if !response.status().is_success() {
        return Err(anyhow::anyhow!("HTTP {}", response.status()));
    }
    let served_as = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("unknown")
        .to_string();
    let bytes = response.bytes().await?;
    if bytes.len() > MAX_INLINE_SIZE {
        return Err(anyhow::anyhow!("Too large: {} bytes", bytes.len()));
    }
    Ok((bytes.to_vec(), served_as))
}

fn encode(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Download media named in the stored context, where the tagged type can be
/// wrong (embed tags have pointed at web pages). Only files whose bytes are an
/// image or video are accepted; returns their real type and base64 data.
async fn download_context_media(
    http_client: &reqwest::Client,
    url: &str,
) -> Result<(String, String)> {
    let (bytes, served_as) = download(http_client, url).await?;
    let Some(mime) = sniff_media_type(&bytes) else {
        return Err(anyhow::anyhow!(
            "not an image or video (served as {served_as})"
        ));
    };
    Ok((mime.to_string(), encode(&bytes)))
}

/// Download a file uploaded to Discord. Discord's declared type is used unless
/// the bytes say otherwise (it may list types the sniffer doesn't know, like MPEG).
async fn download_attachment(
    http_client: &reqwest::Client,
    url: &str,
    declared: &str,
) -> Result<(String, String)> {
    let (bytes, _) = download(http_client, url).await?;
    let mime = sniff_media_type(&bytes).unwrap_or(declared);
    Ok((mime.to_string(), encode(&bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No filtering: isolates attribution/capping behavior from the policy.
    fn open() -> MediaContextPolicy {
        MediaContextPolicy::default()
    }

    /// Build a Discord attachment snowflake for a given creation time.
    fn snowflake_at(ms: u64) -> u64 {
        (ms - DISCORD_EPOCH_MS) << 22
    }

    fn cdn_url(ms: u64, file: &str) -> String {
        format!(
            "https://cdn.discordapp.com/attachments/390158211082354691/{}/{}?ex=1&is=2&hm=3&",
            snowflake_at(ms),
            file
        )
    }

    #[test]
    fn attributes_image_to_the_line_author() {
        // Mirrors the Chuck E. Cheese incident: Rumm posts the image, Raccoon
        // posts an empty message afterward.
        let context = "Rumm: I liked this one: [Image: img.png | image/png | https://cdn.example.com/a.png]\n\
                       del23: i knew she looked familiar\n\
                       Raccoon: ";
        let items = extract_media_urls_from_context(context, 3, &open(), 0);
        assert_eq!(items.len(), 1);
        let (mime, url, author) = &items[0];
        assert_eq!(mime, "image/png");
        assert_eq!(url, "https://cdn.example.com/a.png");
        assert_eq!(author.as_deref(), Some("Rumm"));
    }

    #[test]
    fn caps_to_most_recent_items() {
        let context = "a: [Image: 1 | image/png | https://e.com/1.png]\n\
                       b: [Image: 2 | image/png | https://e.com/2.png]\n\
                       c: [Image: 3 | image/png | https://e.com/3.png]\n\
                       d: [Image: 4 | image/png | https://e.com/4.png]";
        let items = extract_media_urls_from_context(context, 2, &open(), 0);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].2.as_deref(), Some("c"));
        assert_eq!(items[1].2.as_deref(), Some("d"));
    }

    #[test]
    fn gif_tag_is_extracted_and_stripped() {
        let context = "Rumm: [GIF: animated | image/gif | https://tenor.com/x.gif]";
        let items = extract_media_urls_from_context(context, 3, &open(), 0);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].2.as_deref(), Some("Rumm"));

        let stripped = strip_media_urls_from_context(context);
        assert!(!stripped.contains("https://"));
        assert!(stripped.contains("[GIF:"));
    }

    #[test]
    fn strip_removes_url_keeps_name() {
        let context = "x: [Image: photo.jpg | image/jpeg | https://cdn.example.com/p.jpg]";
        let stripped = strip_media_urls_from_context(context);
        assert_eq!(stripped, "x: [Image: photo.jpg]");
    }

    #[test]
    fn bot_authors_are_recognized_in_all_context_labels() {
        assert!(is_bot_author("Crow", "Crow"));
        assert!(is_bot_author("crow", "Crow"));
        assert!(is_bot_author("Crow (you)", "Crow"));
        assert!(is_bot_author("Crow (you) [command response]", "Crow"));
        assert!(!is_bot_author("Crowbar", "Crow"));
        assert!(!is_bot_author("Rumm", "Crow"));
        assert!(!is_bot_author("Crow", ""));
    }

    #[test]
    fn bot_posted_media_is_excluded() {
        // The 2026-11-12 incident: the bot's own !frinkiac GIF was re-attached
        // and commented on after hours of silence.
        let now = 1_800_000_000_000;
        let context = format!(
            "Queued: !frinkiac first you get the sugar\n\
             Crow: Lisa's Rival (Season 6, Episode 2) [Image: frinkiac.gif | image/gif | {}]\n\
             Rumm: look at this [Image: p.png | image/png | {}]",
            cdn_url(now - 60_000, "frinkiac.gif"),
            cdn_url(now - 60_000, "p.png"),
        );
        let policy = MediaContextPolicy::standard("Crow");
        let items = extract_media_urls_from_context(&context, 3, &policy, now);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].2.as_deref(), Some("Rumm"));
    }

    #[test]
    fn stale_discord_attachments_are_excluded() {
        let now = 1_800_000_000_000;
        let two_hours = 2 * 60 * 60 * 1000;
        let context = format!(
            "Rumm: old [Image: old.png | image/png | {}]\n\
             Rumm: new [Image: new.png | image/png | {}]",
            cdn_url(now - two_hours, "old.png"),
            cdn_url(now - 5 * 60 * 1000, "new.png"),
        );
        let policy = MediaContextPolicy::standard("Crow");
        let items = extract_media_urls_from_context(&context, 3, &policy, now);
        assert_eq!(items.len(), 1);
        assert!(items[0].1.contains("new.png"));
    }

    #[test]
    fn media_with_unknown_age_stays_eligible() {
        // Non-Discord URLs carry no timestamp; behavior is unchanged for them.
        let context = "Rumm: [Image: embed | image/gif | https://i.imgur.com/x.gif]";
        let policy = MediaContextPolicy::standard("Crow");
        let items = extract_media_urls_from_context(context, 3, &policy, 1_800_000_000_000);
        assert_eq!(items.len(), 1);
    }

    #[test]
    fn cap_applies_after_filtering() {
        // Excluded items must not use up the cap and crowd out eligible ones.
        let now = 1_800_000_000_000;
        let context = format!(
            "Rumm: [Image: a.png | image/png | {}]\n\
             Crow: [Image: b.png | image/png | {}]\n\
             Crow: [Image: c.png | image/png | {}]",
            cdn_url(now - 1000, "a.png"),
            cdn_url(now - 1000, "b.png"),
            cdn_url(now - 1000, "c.png"),
        );
        let policy = MediaContextPolicy::standard("Crow");
        let items = extract_media_urls_from_context(&context, 1, &policy, now);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].2.as_deref(), Some("Rumm"));
    }

    #[test]
    fn attachment_age_is_decoded_from_snowflake() {
        let ms = 1_794_000_000_000;
        assert_eq!(attachment_timestamp_ms(&cdn_url(ms, "x.gif")), Some(ms));
        assert_eq!(attachment_timestamp_ms("https://i.imgur.com/x.gif"), None);
    }

    #[test]
    fn media_type_comes_from_the_bytes() {
        assert_eq!(
            sniff_media_type(b"\x89PNG\r\n\x1a\n...."),
            Some("image/png")
        );
        assert_eq!(
            sniff_media_type(&[0xFF, 0xD8, 0xFF, 0xE0, 0]),
            Some("image/jpeg")
        );
        assert_eq!(sniff_media_type(b"GIF89a...."), Some("image/gif"));
        assert_eq!(
            sniff_media_type(b"RIFF\0\0\0\0WEBPVP8 "),
            Some("image/webp")
        );
        assert_eq!(sniff_media_type(b"\0\0\0\x18ftypmp42"), Some("video/mp4"));
        assert_eq!(
            sniff_media_type(b"\0\0\0\x14ftypqt  "),
            Some("video/quicktime")
        );
        assert_eq!(
            sniff_media_type(&[0x1A, 0x45, 0xDF, 0xA3, 1]),
            Some("video/webm")
        );
        // The 2026-11-28 failure: a YouTube page tagged as a GIF.
        assert_eq!(sniff_media_type(b"<!DOCTYPE html><html lang=\"en\">"), None);
        assert_eq!(sniff_media_type(b"RIFF\0\0\0\0WAVE"), None);
        assert_eq!(sniff_media_type(b""), None);
    }

    fn embed(json: serde_json::Value) -> Embed {
        serde_json::from_value(json).expect("valid embed JSON")
    }

    #[test]
    fn embeds_are_tagged_by_their_image_not_their_page() {
        // A YouTube link unfurls as a "video" embed whose url is the watch page.
        let youtube = embed(serde_json::json!({
            "type": "video",
            "url": "https://www.youtube.com/watch?v=Rc7_lCfbQP0",
            "title": "Swing tune",
            "provider": {"name": "YouTube", "url": "https://www.youtube.com"},
            "thumbnail": {"url": "https://i.ytimg.com/vi/Rc7_lCfbQP0/hq.jpg",
                          "proxy_url": "https://images-ext-1.discordapp.net/yt.jpg",
                          "width": 480, "height": 360},
            "video": {"url": "https://www.youtube.com/embed/Rc7_lCfbQP0", "width": 1280, "height": 720}
        }));
        assert_eq!(
            describe_embed(&youtube).as_deref(),
            Some("[Link: Swing tune | https://www.youtube.com/watch?v=Rc7_lCfbQP0]")
        );

        // A GIF site embed: the url is a web page; the still image is the proxied thumbnail.
        let gif = embed(serde_json::json!({
            "type": "gifv",
            "url": "https://klipy.com/gifs/rick-and-morty-staring",
            "provider": {"name": "Klipy"},
            "thumbnail": {"url": "https://static.klipy.com/a.png",
                          "proxy_url": "https://images-ext-1.discordapp.net/a.png",
                          "width": 498, "height": 280},
            "video": {"url": "https://static.klipy.com/a.mp4", "width": 498, "height": 280}
        }));
        assert_eq!(
            describe_embed(&gif).as_deref(),
            Some("[GIF: animated | image | https://images-ext-1.discordapp.net/a.png]")
        );

        // Without a proxy copy the original thumbnail is used; image embeds likewise.
        let image = embed(serde_json::json!({
            "type": "image",
            "url": "https://i.imgur.com/x.jpg",
            "thumbnail": {"url": "https://i.imgur.com/x.jpg", "width": 10, "height": 10}
        }));
        assert_eq!(
            describe_embed(&image).as_deref(),
            Some("[Image: embed | image | https://i.imgur.com/x.jpg]")
        );

        // An animated embed with no image falls back to a link; articles are links.
        let bare = embed(serde_json::json!({"type": "gifv", "url": "https://tenor.com/view/x"}));
        assert_eq!(
            describe_embed(&bare).as_deref(),
            Some("[Link: https://tenor.com/view/x]")
        );
        let article = embed(serde_json::json!({
            "type": "article", "url": "https://hightimes.com/news/x", "title": "GTA VI",
            "thumbnail": {"url": "https://hightimes.com/x.jpg", "width": 1, "height": 1}
        }));
        assert_eq!(
            describe_embed(&article).as_deref(),
            Some("[Link: GTA VI | https://hightimes.com/news/x]")
        );
        assert_eq!(
            describe_embed(&embed(serde_json::json!({"type": "rich"}))),
            None
        );

        // The new tags are picked up as context media; links are not.
        let context = format!(
            "Queued: {}\nFemme: {}",
            describe_embed(&gif).unwrap(),
            describe_embed(&youtube).unwrap()
        );
        let found = extract_media_urls_from_context(&context, 3, &open(), now_ms());
        let urls: Vec<&str> = found.iter().map(|(_, url, _)| url.as_str()).collect();
        assert_eq!(urls, vec!["https://images-ext-1.discordapp.net/a.png"]);
    }

    #[test]
    fn cache_ignores_query_string_and_evicts_oldest() {
        let cache = MediaCache::default();
        cache.insert(
            "https://cdn.example.com/attachments/1/2/a.png?ex=1",
            "image/png",
            "AAA".into(),
        );
        assert_eq!(
            cache.get("https://cdn.example.com/attachments/1/2/a.png?ex=999&hm=z"),
            Some(("image/png".to_string(), "AAA".to_string()))
        );
        assert_eq!(
            cache.get("https://cdn.example.com/attachments/1/3/b.png"),
            None
        );

        // Fill past the cap with large entries; the oldest must go first.
        let big = "x".repeat(MAX_CACHE_BYTES / 2 + 1);
        cache.insert("https://e.com/1", "image/png", big.clone());
        cache.insert("https://e.com/2", "image/png", big);
        assert_eq!(cache.get("https://e.com/1"), None);
        assert!(cache.get("https://e.com/2").is_some());
    }
}
