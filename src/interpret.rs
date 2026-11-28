//! `!interpret`: Crow's best guess at what someone meant.
//!
//! `!interpret` takes the last thing anyone said in this channel, and
//! `!interpret <name>` (or an @mention) the last thing that person said.
//! Replying to a message with `!interpret` picks the thing that message is part of.
//!
//! "The last thing someone said" is their latest uninterrupted run of messages:
//! people often say one thing across several lines. The run ends at anyone
//! else's message (the bot's included), at a long pause, or at a size limit.
//! The person's own commands and blank messages don't end it but aren't part of it.
//!
//! Name matching is a substring match on username and display name, so one
//! person's similarly named accounts (`shining`, `shining_teh_`, `shining|work`)
//! are all found.
//!
//! The guess uses the few messages before the run, because chat messages are
//! usually reactions to something just said. YouTube links are described by
//! their titles (fetched from YouTube's fixed oEmbed endpoint, never from the
//! user's URL), and recent images reach the model through the usual
//! context-media handling in `GeminiClient::generate_content`.

use crate::display_name;
use crate::gemini_api::GeminiClient;
use crate::media_utils;
use anyhow::Result;
use regex::Regex;
use serenity::all::{CreateAllowedMentions, CreateMessage, Http};
use serenity::model::channel::Message;
use std::sync::Arc;
use std::time::Duration;
use tokio_rusqlite::Connection;
use tracing::{error, info};

/// Messages of conversation given to the model before the run.
const CONTEXT_MESSAGES: usize = 8;
/// Most messages in one run.
pub const MAX_RUN: usize = 12;
/// A longer pause between two of someone's messages starts a new run.
pub const MAX_PAUSE_SECS: i64 = 15 * 60;
/// Neighbouring messages read when growing a run (the person's skipped
/// commands and blank messages count too, so this is more than `MAX_RUN`).
const RUN_SCAN: usize = 40;
/// Longest excerpt of the interpreted text quoted back in the reply.
const QUOTE_SNIPPET: usize = 400;
/// Longest guess accepted from the model.
const MAX_GUESS: usize = 900;
/// Messages scanned for the names of people active in the channel.
const PARTICIPANT_WINDOW: usize = 150;
/// Most participant names given to the model.
const MAX_PARTICIPANTS: usize = 30;
/// YouTube links looked up per run.
const MAX_LINK_TITLES: usize = 3;

lazy_static::lazy_static! {
    static ref MENTION_REGEX: Regex = Regex::new(r"^<@!?(\d+)>$").unwrap();
    static ref URL_REGEX: Regex = Regex::new(r"https?://[^\s<>]+").unwrap();
}

// ---------------------------------------------------------------------------
// Target selection
// ---------------------------------------------------------------------------

/// Whose latest run of messages to interpret when the command isn't a reply.
#[derive(Debug, PartialEq, Eq)]
pub enum Who {
    Anyone,
    Mention(u64),
    Name(String),
}

pub fn parse_who(args: &str) -> Who {
    let args = args.trim();
    if args.is_empty() {
        return Who::Anyone;
    }
    if let Some(id) = MENTION_REGEX.captures(args).and_then(|c| c[1].parse().ok()) {
        return Who::Mention(id);
    }
    Who::Name(args.trim_start_matches('@').to_string())
}

/// A stored chat message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMessage {
    pub row_id: i64,
    /// The stored username, which identifies the person (relayed gateway
    /// users all share one bot account, so the account id can't).
    pub author: String,
    /// The name shown in chat.
    pub name: String,
    pub content: String,
    /// Unix seconds.
    pub timestamp: i64,
}

impl ChatMessage {
    /// A command or an empty message: part of the person's turn, but not
    /// something they said.
    fn is_noise(&self) -> bool {
        let text = self.content.trim();
        text.is_empty() || text.starts_with('!')
    }
}

/// Escape `\`, `%` and `_` so a name is matched literally inside LIKE. Names
/// like `shining_teh_` contain `_`, which LIKE would otherwise treat as a wildcard.
fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

const COLUMNS: &str = "id, author, display_name, content, timestamp";

fn row_to_message(row: &rusqlite::Row) -> rusqlite::Result<ChatMessage> {
    let author: String = row.get(1)?;
    let display: Option<String> = row.get(2)?;
    Ok(ChatMessage {
        row_id: row.get(0)?,
        name: display
            .filter(|d| !d.trim().is_empty())
            .unwrap_or_else(|| author.clone()),
        author,
        content: row.get(3)?,
        timestamp: row.get(4)?,
    })
}

/// A message by its Discord id, if the bot stored it.
pub async fn find_by_message_id(
    db: &Connection,
    message_id: String,
) -> Result<Option<ChatMessage>> {
    Ok(db
        .call(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM messages WHERE message_id = ?1"
            ))?;
            let mut rows = stmt.query_map([message_id], row_to_message)?;
            rows.next().transpose()
        })
        .await?)
}

/// The latest message in `channel_id` from the person meant by `who`. Commands,
/// empty messages and the bot's own messages are skipped.
pub async fn find_latest_by(
    db: &Connection,
    channel_id: String,
    who: Who,
    bot_id: String,
    bot_name: String,
) -> Result<Option<ChatMessage>> {
    Ok(db
        .call(move |conn| {
            let (filter, value) = match who {
                // Always true; keeps the parameter numbering the same in every case.
                Who::Anyone => ("?2 IS NOT NULL", String::new()),
                Who::Mention(id) => ("author_id = ?2", id.to_string()),
                Who::Name(name) => (
                    "(author LIKE ?2 ESCAPE '\\' OR display_name LIKE ?2 ESCAPE '\\')",
                    format!("%{}%", escape_like(&name)),
                ),
            };
            let mut stmt = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM messages \
                  WHERE channel_id = ?1 AND {filter} \
                    AND author_id != ?3 AND lower(author) != lower(?4) \
                    AND trim(content) != '' AND content NOT LIKE '!%' \
                  ORDER BY id DESC LIMIT 1"
            ))?;
            let mut rows = stmt.query_map(
                rusqlite::params![channel_id, value, bot_id, bot_name],
                row_to_message,
            )?;
            rows.next().transpose()
        })
        .await?)
}

/// Up to `limit` messages in `channel_id` next to row `row_id`, nearest first:
/// the ones before it (`before = true`) or after it.
async fn neighbours(
    db: &Connection,
    channel_id: String,
    row_id: i64,
    before: bool,
    limit: usize,
) -> Result<Vec<ChatMessage>> {
    let (cmp, order) = if before { ("<", "DESC") } else { (">", "ASC") };
    Ok(db
        .call(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM messages \
                  WHERE channel_id = ?1 AND id {cmp} ?2 ORDER BY id {order} LIMIT ?3"
            ))?;
            let rows = stmt
                .query_map(
                    rusqlite::params![channel_id, row_id, limit as i64],
                    row_to_message,
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok::<_, rusqlite::Error>(rows)
        })
        .await?)
}

/// Grow `anchor`'s run of messages in one direction. `neighbours` are the
/// messages next to it, nearest first. Stops at someone else's message, at a
/// pause longer than [`MAX_PAUSE_SECS`], or after `room` messages. The person's
/// own commands and blank messages are stepped over but not kept. Returns the
/// kept messages, nearest first.
pub fn extend_run(
    anchor: &ChatMessage,
    neighbours: &[ChatMessage],
    room: usize,
) -> Vec<ChatMessage> {
    let mut kept = Vec::new();
    let mut last_time = anchor.timestamp;
    for message in neighbours {
        if kept.len() >= room
            || message.author != anchor.author
            || (message.timestamp - last_time).abs() > MAX_PAUSE_SECS
        {
            break;
        }
        last_time = message.timestamp;
        if !message.is_noise() {
            kept.push(message.clone());
        }
    }
    kept
}

/// The run `anchor` belongs to, oldest first. `both_ways` also takes what the
/// person said right after it (used for replies; the latest message has
/// nothing after it worth taking).
pub async fn run_around(
    db: &Connection,
    channel_id: String,
    anchor: ChatMessage,
    both_ways: bool,
) -> Result<Vec<ChatMessage>> {
    let before = neighbours(db, channel_id.clone(), anchor.row_id, true, RUN_SCAN).await?;
    let mut run = extend_run(&anchor, &before, MAX_RUN - 1);
    run.reverse();
    let room = MAX_RUN - 1 - run.len();
    run.push(anchor.clone());
    if both_ways && room > 0 {
        let after = neighbours(db, channel_id, anchor.row_id, false, RUN_SCAN).await?;
        run.extend(extend_run(&anchor, &after, room));
    }
    Ok(run)
}

/// The non-blank messages in `channel_id` stored just before row `before_row`,
/// oldest first.
pub async fn context_before(
    db: &Connection,
    channel_id: String,
    before_row: i64,
    limit: usize,
) -> Result<Vec<ChatMessage>> {
    Ok(db
        .call(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM messages \
                  WHERE channel_id = ?1 AND id < ?2 AND trim(content) != '' \
                  ORDER BY id DESC LIMIT ?3"
            ))?;
            let mut messages = stmt
                .query_map(
                    rusqlite::params![channel_id, before_row, limit as i64],
                    row_to_message,
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            messages.reverse();
            Ok::<_, rusqlite::Error>(messages)
        })
        .await?)
}

/// Distinct names of the people who wrote the last `window` messages in
/// `channel_id`, most recent first, at most `limit` of them.
pub async fn recent_participants(
    db: &Connection,
    channel_id: String,
    window: usize,
    limit: usize,
) -> Result<Vec<String>> {
    Ok(db
        .call(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM messages WHERE channel_id = ?1 ORDER BY id DESC LIMIT ?2"
            ))?;
            let rows = stmt
                .query_map(rusqlite::params![channel_id, window as i64], row_to_message)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut names: Vec<String> = Vec::new();
            for m in rows {
                if names.len() >= limit {
                    break;
                }
                if !names.contains(&m.name) {
                    names.push(m.name);
                }
            }
            Ok::<_, rusqlite::Error>(names)
        })
        .await?)
}

// ---------------------------------------------------------------------------
// Link titles
// ---------------------------------------------------------------------------

fn oembed_url(video_url: &str) -> String {
    let full = if video_url.starts_with("http") {
        video_url.to_string()
    } else {
        format!("https://{video_url}")
    };
    format!(
        "https://www.youtube.com/oembed?format=json&url={}",
        urlencoding::encode(&full)
    )
}

/// `"Title" by Channel` from a YouTube oEmbed response.
pub fn parse_oembed(json: &serde_json::Value) -> Option<String> {
    let title = json.get("title")?.as_str()?.trim();
    if title.is_empty() {
        return None;
    }
    Some(match json.get("author_name").and_then(|a| a.as_str()) {
        Some(author) if !author.trim().is_empty() => format!("\"{title}\" by {}", author.trim()),
        _ => format!("\"{title}\""),
    })
}

async fn youtube_titles(http: &reqwest::Client, text: &str) -> Vec<(String, String)> {
    let mut titles = Vec::new();
    for video in media_utils::extract_youtube_urls(text)
        .into_iter()
        .take(MAX_LINK_TITLES)
    {
        let response = http
            .get(oembed_url(&video.url))
            .timeout(Duration::from_secs(5))
            .send()
            .await;
        let json = match response {
            Ok(r) if r.status().is_success() => r.json::<serde_json::Value>().await.ok(),
            Ok(r) => {
                info!(
                    "YouTube oEmbed returned HTTP {} for {}",
                    r.status(),
                    video.url
                );
                None
            }
            Err(e) => {
                info!("YouTube oEmbed request failed for {}: {:?}", video.url, e);
                None
            }
        };
        if let Some(title) = json.as_ref().and_then(parse_oembed) {
            titles.push((video.url, title));
        }
    }
    titles
}

// ---------------------------------------------------------------------------
// Prompt and reply
// ---------------------------------------------------------------------------

/// The prompt for interpreting `run` (one person's messages, oldest first).
pub fn build_prompt(
    personality: &str,
    run: &[ChatMessage],
    context: &[ChatMessage],
    link_titles: &[(String, String)],
    participants: &[String],
) -> String {
    let name = run.last().map(|m| m.name.as_str()).unwrap_or("someone");
    let said = match run {
        [one] => format!("The message from {name}:\n{}", one.content),
        _ => format!(
            "{name} sent these {} messages in a row, oldest first. Treat them as one thing \
             they were saying:\n{}",
            run.len(),
            run.iter()
                .map(|m| m.content.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        ),
    };
    let conversation = if context.is_empty() {
        "(none available)".to_string()
    } else {
        context
            .iter()
            .map(|m| format!("{}: {}", m.name, m.content))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let links = if link_titles.is_empty() {
        String::new()
    } else {
        let lines: Vec<String> = link_titles
            .iter()
            .map(|(url, title)| format!("- {url} is the YouTube video {title}"))
            .collect();
        format!("\n\nWhat the links in it are:\n{}", lines.join("\n"))
    };
    let people = if participants.is_empty() {
        "(unknown)".to_string()
    } else {
        participants.join(", ")
    };
    format!(
        "{personality}\n\n\
        Someone asked you to interpret a chat message. Give your sincere best guess at what \
        {name} meant, in a very dry, deadpan voice. A brief dry aside is fine, but the guess \
        comes first and should be genuine.\n\n\
        Rules:\n\
        - One to three short sentences. No preamble, no label like \"Best guess:\", and don't \
        repeat the message back.\n\
        - It is a guess: hedge at most once (\"probably\", \"likely\") and never claim certainty.\n\
        - Use the conversation to work out what the message is reacting to.\n\
        - A name that matches someone in the chat (listed below) means that person.\n\
        - Only name a song, game, show, product or public figure if you are confident it is real \
        and actually what the message refers to. Never invent titles or references.\n\
        - If the message is already clear, restate it plainly in fewer words.\n\
        - If it really can't be decoded, say so in one dry sentence and still offer the likeliest reading.\n\
        - If it is only a link, say what the link is and why they probably posted it.\n\
        - Talk about the message, not the person. Never joke about or mention strokes, seizures, \
        illness, medication, drugs, alcohol, sanity or intelligence, not even as an aside, and \
        never diagnose anything.\n\
        - Don't invent facts about anyone in the chat, and don't put invented words in quotation marks.\n\n\
        People recently active in the chat: {people}\n\n\
        Conversation just before it, oldest first:\n{conversation}\n\n\
        {said}{links}"
    )
}

/// Wrap bare links in `<>` so quoting a message doesn't post its embeds again.
fn suppress_embeds(text: &str) -> String {
    URL_REGEX.replace_all(text, "<$0>").into_owned()
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let cut: String = text.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", cut.trim_end())
}

/// Tidy the model's answer: drop a label or wrapping quotes it added anyway.
pub fn clean_guess(raw: &str) -> String {
    let mut guess = raw.trim();
    for label in [
        "Best guess:",
        "best guess:",
        "Interpretation:",
        "Translation:",
    ] {
        if let Some(rest) = guess.strip_prefix(label) {
            guess = rest.trim();
        }
    }
    let guess = guess
        .strip_prefix('"')
        .and_then(|g| g.strip_suffix('"'))
        .unwrap_or(guess)
        .trim();
    if guess.is_empty() || guess.eq_ignore_ascii_case("pass") {
        return "I've got nothing. Even the context is shrugging.".to_string();
    }
    truncate(guess, MAX_GUESS)
}

/// The run quoted back (messages separated by " / "), then the guess.
pub fn format_reply(run: &[ChatMessage], guess: &str) -> String {
    let name = run.last().map(|m| m.name.as_str()).unwrap_or("someone");
    // Stored text carries attachment tags with signed CDN URLs; show only names.
    let quoted = run
        .iter()
        .map(|m| {
            media_utils::strip_media_urls_from_context(&m.content)
                .trim()
                .replace('\n', " ")
        })
        .collect::<Vec<_>>()
        .join(" / ");
    format!(
        "{}: \u{201c}{}\u{201d}\nBest guess: {}",
        display_name::escape_markdown(name),
        suppress_embeds(&truncate(&quoted, QUOTE_SNIPPET)),
        guess
    )
}

// ---------------------------------------------------------------------------
// Command
// ---------------------------------------------------------------------------

/// What to interpret and what the model is told about its surroundings.
struct Resolved {
    run: Vec<ChatMessage>,
    context: Vec<ChatMessage>,
    participants: Vec<String>,
}

/// The replied-to message when the bot never stored it (too old, or the
/// database is off). It is interpreted alone.
fn unstored_reply(replied: &Message) -> ChatMessage {
    let name = if replied.author.bot {
        display_name::extract_gateway_username(replied)
    } else {
        None
    }
    .or_else(|| replied.author.global_name.clone())
    .unwrap_or_else(|| replied.author.name.clone());
    let tags = media_utils::describe_attachments(replied);
    ChatMessage {
        row_id: 0,
        author: replied.author.name.clone(),
        name,
        content: format!("{} {tags}", replied.content).trim().to_string(),
        timestamp: replied.timestamp.unix_timestamp(),
    }
}

/// Work out what to interpret and its context. `Err` holds the message for the user.
async fn resolve(
    db: Option<&Arc<Connection>>,
    msg: &Message,
    args: &str,
    bot_id: String,
    bot_name: &str,
) -> std::result::Result<Resolved, String> {
    let channel_id = msg.channel_id.to_string();

    // The message the run is built around, and whether to look after it too.
    let (anchor, is_reply) = if let Some(replied) = &msg.referenced_message {
        let stored = match db {
            Some(db) => find_by_message_id(db, replied.id.to_string())
                .await
                .unwrap_or_else(|e| {
                    error!("Failed to look up the replied-to message: {:?}", e);
                    None
                }),
            None => None,
        };
        (stored.unwrap_or_else(|| unstored_reply(replied)), true)
    } else {
        let who = parse_who(args);
        let Some(db) = db else {
            return Err(
                "I can't look up recent messages without the message history database. \
                 Reply to the message with !interpret instead."
                    .to_string(),
            );
        };
        let not_found = match &who {
            Who::Anyone => "I don't have any recent messages in this channel.".to_string(),
            _ => format!(
                "I don't have any recent messages from '{}' in this channel.",
                args.trim()
            ),
        };
        match find_latest_by(db, channel_id.clone(), who, bot_id, bot_name.to_string()).await {
            Ok(Some(found)) => (found, false),
            Ok(None) => return Err(not_found),
            Err(e) => {
                error!("Failed to look up messages for !interpret: {:?}", e);
                return Err("I couldn't search the message history.".to_string());
            }
        }
    };

    if anchor.content.trim().is_empty() {
        return Err("That message has no text or media for me to interpret.".to_string());
    }

    let stored_db = db.filter(|_| anchor.row_id > 0);
    let run = match stored_db {
        Some(db) => run_around(db, channel_id.clone(), anchor.clone(), is_reply)
            .await
            .unwrap_or_else(|e| {
                error!("Failed to load the rest of the run for !interpret: {:?}", e);
                vec![anchor.clone()]
            }),
        None => vec![anchor],
    };
    let context = match stored_db {
        Some(db) => context_before(db, channel_id.clone(), run[0].row_id, CONTEXT_MESSAGES)
            .await
            .unwrap_or_else(|e| {
                error!("Failed to load context for !interpret: {:?}", e);
                Vec::new()
            }),
        None => Vec::new(),
    };
    let participants = match db {
        Some(db) => recent_participants(db, channel_id, PARTICIPANT_WINDOW, MAX_PARTICIPANTS)
            .await
            .unwrap_or_else(|e| {
                error!("Failed to load recent participants for !interpret: {:?}", e);
                Vec::new()
            }),
        None => Vec::new(),
    };
    Ok(Resolved {
        run,
        context,
        participants,
    })
}

/// Handle `!interpret`. `args` is the text after the command word.
pub async fn handle(
    http: &Http,
    msg: &Message,
    args: &str,
    gemini: Option<&GeminiClient>,
    db: Option<&Arc<Connection>>,
    bot_id: String,
    bot_name: &str,
) -> Result<()> {
    let reply = match gemini {
        None => "Interpreting needs the Gemini API, which isn't configured.".to_string(),
        Some(gemini) => match resolve(db, msg, args, bot_id, bot_name).await {
            Err(message) => message,
            Ok(Resolved {
                run,
                context,
                participants,
            }) => {
                if let Err(e) = msg.channel_id.broadcast_typing(http).await {
                    error!("Failed to send typing indicator: {:?}", e);
                }
                let all_text = run
                    .iter()
                    .map(|m| m.content.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                let titles = youtube_titles(gemini.http_client(), &all_text).await;
                let prompt = build_prompt(
                    gemini.prompt_templates().personality(),
                    &run,
                    &context,
                    &titles,
                    &participants,
                );
                let names: Vec<String> = run.iter().map(|m| m.name.clone()).collect();
                info!(
                    "Interpreting {} message(s) from {} ({} context messages, {} link titles)",
                    run.len(),
                    names.last().map(String::as_str).unwrap_or("?"),
                    context.len(),
                    titles.len()
                );
                match gemini.generate_content(&prompt).await {
                    Ok(raw) => {
                        let guess = display_name::escape_names_in_text(&clean_guess(&raw), &names);
                        format_reply(&run, &guess)
                    }
                    Err(e) => {
                        error!("Gemini call for !interpret failed: {:?}", e);
                        "I couldn't come up with an interpretation right now. Try again in a bit."
                            .to_string()
                    }
                }
            }
        },
    };

    // Quoted text is user-supplied: ping only the person who asked.
    let builder = CreateMessage::new()
        .content(truncate(&reply, 2000))
        .reference_message(msg)
        .allowed_mentions(CreateAllowedMentions::new().replied_user(true));
    msg.channel_id.send_message(http, builder).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat(author: &str, content: &str, timestamp: i64) -> ChatMessage {
        ChatMessage {
            row_id: 1,
            author: author.into(),
            name: author.into(),
            content: content.into(),
            timestamp,
        }
    }

    #[test]
    fn parses_who_to_interpret() {
        assert_eq!(parse_who(""), Who::Anyone);
        assert_eq!(parse_who("   "), Who::Anyone);
        assert_eq!(
            parse_who("<@345227534666956802>"),
            Who::Mention(345227534666956802)
        );
        assert_eq!(parse_who("<@!42>"), Who::Mention(42));
        assert_eq!(parse_who("@shining"), Who::Name("shining".into()));
        assert_eq!(
            parse_who(" Femme Transdango "),
            Who::Name("Femme Transdango".into())
        );
    }

    #[test]
    fn a_run_ends_at_someone_else_a_long_pause_or_the_size_limit() {
        let anchor = chat("sh", "last", 1000);
        let before = [
            chat("sh", "two", 990),
            chat("sh", "!quote clown", 980), // his command: stepped over
            chat("sh", "  ", 970),           // blank: stepped over
            chat("sh", "one", 960),
            chat("queued", "what?", 950), // someone else: ends the run
            chat("sh", "older", 940),
        ];
        let texts = |v: Vec<ChatMessage>| v.into_iter().map(|m| m.content).collect::<Vec<_>>();
        assert_eq!(texts(extend_run(&anchor, &before, 10)), vec!["two", "one"]);
        assert_eq!(texts(extend_run(&anchor, &before, 1)), vec!["two"]);

        // A pause longer than MAX_PAUSE_SECS between two of his messages ends it.
        let paused = [
            chat("sh", "soon after", 1000 - 60),
            chat("sh", "much earlier", 1000 - 60 - MAX_PAUSE_SECS - 1),
        ];
        assert_eq!(texts(extend_run(&anchor, &paused, 10)), vec!["soon after"]);
        // A different username is a different person, even with the same display name.
        let mut lookalike = chat("other", "x", 999);
        lookalike.name = "sh".into();
        assert!(extend_run(&anchor, &[lookalike], 10).is_empty());
    }

    /// Rows of the test channel, oldest first:
    /// (message id, channel, author id, username, display name, text, time).
    const ROWS: &[(&str, &str, &str, &str, &str, &str, i64)] = &[
        (
            "m1",
            "c1",
            "u1",
            "shining_59727",
            "shining",
            "old account message",
            0,
        ),
        (
            "m9",
            "c1",
            "u5",
            "shiningxteh",
            "shiningXteh",
            "not him",
            10,
        ),
        (
            "m2",
            "c1",
            "2",
            "queued",
            "Queued",
            "what are we watching",
            100,
        ),
        (
            "m3",
            "c1",
            "u3",
            "shining_teh_6813",
            "shining_teh_",
            "Richa!",
            110,
        ),
        (
            "m4",
            "c1",
            "u3",
            "shining_teh_6813",
            "shining_teh_",
            "dal-X may fly",
            120,
        ),
        (
            "m5",
            "c1",
            "u3",
            "shining_teh_6813",
            "shining_teh_",
            "!quote clown",
            130,
        ),
        (
            "m6",
            "c1",
            "u3",
            "shining_teh_6813",
            "shining_teh_",
            "   ",
            140,
        ),
        (
            "m7",
            "c1",
            "u3",
            "shining_teh_6813",
            "shining_teh_",
            "for a white guy.",
            150,
        ),
        (
            "m8",
            "c1",
            "bot",
            "Crow",
            "Crow",
            "shining_teh_ meant: ...",
            160,
        ),
        (
            "m10",
            "c1",
            "u4",
            "shiningwork_42456",
            "shining|work",
            "pOTE SmOT",
            170,
        ),
        (
            "m11",
            "c2",
            "u3",
            "shining_teh_6813",
            "shining_teh_",
            "other channel",
            200,
        ),
        // Long after his previous message: a separate run.
        (
            "m12",
            "c1",
            "u4",
            "shiningwork_42456",
            "shining|work",
            "SmOT again",
            5000,
        ),
    ];

    async fn test_db() -> Connection {
        let db = Connection::open_in_memory().await.unwrap();
        db.call(|conn| {
            conn.execute_batch(
                "CREATE TABLE messages (
                    id INTEGER PRIMARY KEY, message_id TEXT NOT NULL, channel_id TEXT NOT NULL,
                    guild_id TEXT, author_id TEXT NOT NULL, author TEXT NOT NULL,
                    display_name TEXT, content TEXT NOT NULL, timestamp INTEGER NOT NULL,
                    referenced_message_id TEXT);",
            )?;
            for (mid, ch, aid, author, display, content, ts) in ROWS {
                conn.execute(
                    "INSERT INTO messages (message_id, channel_id, author_id, author, display_name, \
                     content, timestamp) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    rusqlite::params![mid, ch, aid, author, display, content, ts],
                )?;
            }
            Ok::<_, rusqlite::Error>(())
        })
        .await
        .unwrap();
        db
    }

    async fn latest(db: &Connection, who: Who) -> Option<ChatMessage> {
        find_latest_by(db, "c1".into(), who, "bot".into(), "Crow".into())
            .await
            .unwrap()
    }

    fn texts(run: &[ChatMessage]) -> Vec<&str> {
        run.iter().map(|m| m.content.as_str()).collect()
    }

    #[tokio::test]
    async fn finds_the_latest_real_message_from_any_of_a_persons_accounts() {
        let db = test_db().await;
        // "shining" covers all of his accounts; the newest real message wins.
        let found = latest(&db, Who::Name("shining".into())).await.unwrap();
        assert_eq!(
            (found.name.as_str(), found.content.as_str()),
            ("shining|work", "SmOT again")
        );

        // Commands, blank messages, other channels and the bot are skipped.
        let found = latest(&db, Who::Name("shining_teh_".into())).await.unwrap();
        assert_eq!(found.content, "for a white guy.");
        assert!(latest(&db, Who::Name("crow".into())).await.is_none());

        // "_" is literal: "shining_teh" must not match "shiningXteh".
        assert_eq!(
            latest(&db, Who::Name("shining_teh".into()))
                .await
                .unwrap()
                .name,
            "shining_teh_"
        );
        assert_eq!(
            latest(&db, Who::Name("shiningXteh".into()))
                .await
                .unwrap()
                .content,
            "not him"
        );

        // Mentions match the account id; names are case-insensitive.
        assert_eq!(latest(&db, Who::Mention(2)).await.unwrap().name, "Queued");
        assert!(latest(&db, Who::Mention(99)).await.is_none());
        assert_eq!(
            latest(&db, Who::Name("QUEUED".into()))
                .await
                .unwrap()
                .content,
            "what are we watching"
        );
        assert!(latest(&db, Who::Name("nobody".into())).await.is_none());

        // Bare !interpret: the last real message from anyone.
        assert_eq!(
            latest(&db, Who::Anyone).await.unwrap().content,
            "SmOT again"
        );
        let in_c2 = find_latest_by(&db, "c2".into(), Who::Anyone, "bot".into(), "Crow".into())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(in_c2.content, "other channel");
        let none = find_latest_by(&db, "c9".into(), Who::Anyone, "bot".into(), "Crow".into())
            .await
            .unwrap();
        assert!(none.is_none());
    }

    #[tokio::test]
    async fn the_last_thing_said_is_the_whole_uninterrupted_run() {
        let db = test_db().await;
        // His latest message, plus what he said right before it. His own command
        // and blank message don't break it; Queued's message ends it.
        let anchor = latest(&db, Who::Name("shining_teh_".into())).await.unwrap();
        let run = run_around(&db, "c1".into(), anchor, false).await.unwrap();
        assert_eq!(
            texts(&run),
            vec!["Richa!", "dal-X may fly", "for a white guy."]
        );

        // Replying to the middle of the run takes the whole run, up to the bot's message.
        let middle = find_by_message_id(&db, "m4".into()).await.unwrap().unwrap();
        let run = run_around(&db, "c1".into(), middle, true).await.unwrap();
        assert_eq!(
            texts(&run),
            vec!["Richa!", "dal-X may fly", "for a white guy."]
        );

        // The context is what came before the run.
        let context = context_before(&db, "c1".into(), run[0].row_id, 2)
            .await
            .unwrap();
        assert_eq!(texts(&context), vec!["not him", "what are we watching"]);

        // A long pause separates runs.
        let anchor = latest(&db, Who::Name("shining|work".into())).await.unwrap();
        let run = run_around(&db, "c1".into(), anchor, false).await.unwrap();
        assert_eq!(texts(&run), vec!["SmOT again"]);
        assert!(find_by_message_id(&db, "missing".into())
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn participants_are_distinct_recent_names() {
        let db = test_db().await;
        let names = recent_participants(&db, "c1".into(), 100, 10)
            .await
            .unwrap();
        assert_eq!(
            names,
            vec![
                "shining|work",
                "Crow",
                "shining_teh_",
                "Queued",
                "shiningXteh",
                "shining"
            ]
        );
        let two = recent_participants(&db, "c1".into(), 100, 2).await.unwrap();
        assert_eq!(two, vec!["shining|work", "Crow"]);
    }

    #[test]
    fn prompt_presents_a_run_as_one_thing_said() {
        let context = vec![chat("Queued", "anyone remember Space Hulk?", 0)];
        let titles = vec![(
            "https://youtu.be/abc".to_string(),
            "\"Space Hulk OST\" by Amiga".to_string(),
        )];
        let people = vec!["dal-X".to_string(), "Queued".to_string()];
        let one = [chat("shining_teh_", "https://youtu.be/abc dude", 1)];
        let p = build_prompt("PERSONALITY", &one, &context, &titles, &people);
        assert!(p.starts_with("PERSONALITY"));
        assert!(p.contains("what shining_teh_ meant"));
        assert!(p.contains("Queued: anyone remember Space Hulk?"));
        assert!(p.ends_with(
            "The message from shining_teh_:\nhttps://youtu.be/abc dude\n\n\
             What the links in it are:\n\
             - https://youtu.be/abc is the YouTube video \"Space Hulk OST\" by Amiga"
        ));
        assert!(p.contains("People recently active in the chat: dal-X, Queued"));
        assert!(p.contains("strokes, seizures"));
        assert!(p.contains("Never invent titles or references"));

        let run = [chat("sh", "Richa!", 1), chat("sh", "dal-X may fly", 2)];
        let p = build_prompt("P", &run, &[], &[], &[]);
        assert!(p.ends_with(
            "sh sent these 2 messages in a row, oldest first. Treat them as one thing \
             they were saying:\nRicha!\ndal-X may fly"
        ));
        assert!(p.contains("(none available)") && p.contains("chat: (unknown)"));
    }

    #[test]
    fn oembed_titles() {
        let json = serde_json::json!({"title": "Paul's Blues", "author_name": "Porto"});
        assert_eq!(
            parse_oembed(&json).as_deref(),
            Some("\"Paul's Blues\" by Porto")
        );
        let json = serde_json::json!({"title": "Untitled"});
        assert_eq!(parse_oembed(&json).as_deref(), Some("\"Untitled\""));
        assert_eq!(parse_oembed(&serde_json::json!({"title": " "})), None);
        assert_eq!(parse_oembed(&serde_json::json!({})), None);
        // The video URL is encoded into YouTube's fixed endpoint, never fetched directly.
        assert_eq!(
            oembed_url("youtu.be/x?y=1&z"),
            "https://www.youtube.com/oembed?format=json&url=https%3A%2F%2Fyoutu.be%2Fx%3Fy%3D1%26z"
        );
    }

    #[test]
    fn cleans_up_the_models_answer() {
        assert_eq!(
            clean_guess("  Best guess: He liked the song. "),
            "He liked the song."
        );
        assert_eq!(clean_guess("\"He liked the song.\""), "He liked the song.");
        assert!(clean_guess("pass").starts_with("I've got nothing"));
        assert!(clean_guess("").starts_with("I've got nothing"));
        let long = clean_guess(&"word ".repeat(500));
        assert!(long.chars().count() <= MAX_GUESS && long.ends_with('…'));
    }

    #[test]
    fn reply_quotes_the_run_without_reposting_embeds() {
        let run = [
            chat("shining_teh_", "look https://example.com/a_b", 1),
            chat(
                "shining_teh_",
                "second\nline [Image: cat.png | image/png | https://cdn.discordapp.com/x/cat.png]",
                2,
            ),
        ];
        assert_eq!(
            format_reply(&run, "He found a cat picture."),
            "shining\\_teh\\_: \u{201c}look <https://example.com/a_b> / second line [Image: cat.png]\u{201d}\n\
             Best guess: He found a cat picture."
        );
        let long = [chat("x", &"y".repeat(1000), 1)];
        assert!(format_reply(&long, "g").chars().count() < 500);
    }
}
