//! `!interpret`: Crow's best guess at what a chat message means.
//!
//! `!interpret` takes the last thing anyone said in this channel, and
//! `!interpret <name>` (or an @mention) the last thing that person said. Replying
//! to a message with `!interpret` picks that message instead.
//! Name matching is a substring match on username and display name, so one
//! person's similarly named accounts (`shining`, `shining_teh_`, `shining|work`)
//! are all found.
//!
//! The guess uses the few messages before the target, because chat messages are
//! usually reactions to something just said. YouTube links are described by
//! their titles (fetched from YouTube's fixed oEmbed endpoint, never from the
//! user's URL), and attached images reach the model through the usual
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

/// Messages of conversation given to the model before the target.
const CONTEXT_MESSAGES: usize = 8;
/// Longest excerpt of the interpreted message quoted back in the reply.
const QUOTE_SNIPPET: usize = 300;
/// Longest guess accepted from the model.
const MAX_GUESS: usize = 900;
/// Messages scanned for the names of people active in the channel.
const PARTICIPANT_WINDOW: usize = 150;
/// Most participant names given to the model.
const MAX_PARTICIPANTS: usize = 30;
/// YouTube links looked up per message.
const MAX_LINK_TITLES: usize = 3;

lazy_static::lazy_static! {
    static ref MENTION_REGEX: Regex = Regex::new(r"^<@!?(\d+)>$").unwrap();
    static ref URL_REGEX: Regex = Regex::new(r"https?://[^\s<>]+").unwrap();
}

// ---------------------------------------------------------------------------
// Target selection
// ---------------------------------------------------------------------------

/// Whose latest message to interpret when the command isn't a reply.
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
    pub name: String,
    pub content: String,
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

fn row_to_message(row: &rusqlite::Row) -> rusqlite::Result<ChatMessage> {
    let author: String = row.get(1)?;
    let display: Option<String> = row.get(2)?;
    Ok(ChatMessage {
        row_id: row.get(0)?,
        name: display.filter(|d| !d.trim().is_empty()).unwrap_or(author),
        content: row.get(3)?,
    })
}

/// A message by its Discord id, if the bot stored it.
pub async fn find_by_message_id(
    db: &Connection,
    message_id: String,
) -> Result<Option<ChatMessage>> {
    Ok(db
        .call(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, author, display_name, content FROM messages WHERE message_id = ?1",
            )?;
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
                "SELECT id, author, display_name, content FROM messages \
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

/// The non-blank messages in `channel_id` stored just before row `before_row`, oldest first.
pub async fn context_before(
    db: &Connection,
    channel_id: String,
    before_row: i64,
    limit: usize,
) -> Result<Vec<ChatMessage>> {
    Ok(db
        .call(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, author, display_name, content FROM messages \
                  WHERE channel_id = ?1 AND id < ?2 AND trim(content) != '' ORDER BY id DESC LIMIT ?3",
            )?;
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
            let mut stmt = conn.prepare(
                "SELECT id, author, display_name, content FROM messages \
                  WHERE channel_id = ?1 ORDER BY id DESC LIMIT ?2",
            )?;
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

pub fn build_prompt(
    personality: &str,
    target: &ChatMessage,
    context: &[ChatMessage],
    link_titles: &[(String, String)],
    participants: &[String],
) -> String {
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
        The message from {name}:\n{content}{links}",
        name = target.name,
        content = target.content,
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

pub fn format_reply(target: &ChatMessage, guess: &str) -> String {
    // The stored text carries attachment tags with signed CDN URLs; show only names.
    let shown = media_utils::strip_media_urls_from_context(&target.content);
    let quoted = truncate(shown.trim(), QUOTE_SNIPPET).replace('\n', " ");
    format!(
        "{}: \u{201c}{}\u{201d}\nBest guess: {}",
        display_name::escape_markdown(&target.name),
        suppress_embeds(&quoted),
        guess
    )
}

// ---------------------------------------------------------------------------
// Command
// ---------------------------------------------------------------------------

/// The message to interpret and what the model is told about its surroundings.
struct Resolved {
    target: ChatMessage,
    context: Vec<ChatMessage>,
    participants: Vec<String>,
}

/// Work out the target message and its context. `Err` holds the message for the user.
async fn resolve_target(
    db: Option<&Arc<Connection>>,
    msg: &Message,
    args: &str,
    bot_id: String,
    bot_name: &str,
) -> std::result::Result<Resolved, String> {
    let channel_id = msg.channel_id.to_string();

    let target = if let Some(replied) = &msg.referenced_message {
        let stored = match db {
            Some(db) => find_by_message_id(db, replied.id.to_string())
                .await
                .unwrap_or_else(|e| {
                    error!("Failed to look up the replied-to message: {:?}", e);
                    None
                }),
            None => None,
        };
        // Not stored (too old, or the database is off): use the message itself.
        stored.unwrap_or_else(|| {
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
                name,
                content: format!("{} {tags}", replied.content).trim().to_string(),
            }
        })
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
            Ok(Some(found)) => found,
            Ok(None) => return Err(not_found),
            Err(e) => {
                error!("Failed to look up messages for !interpret: {:?}", e);
                return Err("I couldn't search the message history.".to_string());
            }
        }
    };

    if target.content.trim().is_empty() {
        return Err("That message has no text or media for me to interpret.".to_string());
    }

    let context = match db {
        Some(db) if target.row_id > 0 => {
            context_before(db, channel_id.clone(), target.row_id, CONTEXT_MESSAGES)
                .await
                .unwrap_or_else(|e| {
                    error!("Failed to load context for !interpret: {:?}", e);
                    Vec::new()
                })
        }
        _ => Vec::new(),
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
        target,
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
        Some(gemini) => match resolve_target(db, msg, args, bot_id, bot_name).await {
            Err(message) => message,
            Ok(Resolved {
                target,
                context,
                participants,
            }) => {
                if let Err(e) = msg.channel_id.broadcast_typing(http).await {
                    error!("Failed to send typing indicator: {:?}", e);
                }
                let titles = youtube_titles(gemini.http_client(), &target.content).await;
                let prompt = build_prompt(
                    gemini.prompt_templates().personality(),
                    &target,
                    &context,
                    &titles,
                    &participants,
                );
                info!(
                    "Interpreting message from {} ({} context messages, {} link titles)",
                    target.name,
                    context.len(),
                    titles.len()
                );
                match gemini.generate_content(&prompt).await {
                    Ok(raw) => {
                        let guess = display_name::escape_names_in_text(
                            &clean_guess(&raw),
                            std::slice::from_ref(&target.name),
                        );
                        format_reply(&target, &guess)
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

    fn chat(name: &str, content: &str) -> ChatMessage {
        ChatMessage {
            row_id: 1,
            name: name.into(),
            content: content.into(),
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

    async fn test_db() -> Connection {
        let db = Connection::open_in_memory().await.unwrap();
        db.call(|conn| {
            conn.execute_batch(
                "CREATE TABLE messages (
                    id INTEGER PRIMARY KEY, message_id TEXT NOT NULL, channel_id TEXT NOT NULL,
                    guild_id TEXT, author_id TEXT NOT NULL, author TEXT NOT NULL,
                    display_name TEXT, content TEXT NOT NULL, timestamp INTEGER NOT NULL,
                    referenced_message_id TEXT);",
            )
        })
        .await
        .unwrap();
        // (message id, channel, author id, username, display name, text)
        let rows = [
            (
                "m1",
                "c1",
                "u1",
                "shining_59727",
                "shining",
                "old account message",
            ),
            ("m9", "c1", "u5", "shiningxteh", "shiningXteh", "not him"),
            ("m2", "c1", "2", "queued", "Queued", "what are we watching"),
            (
                "m3",
                "c1",
                "u3",
                "shining_teh_6813",
                "shining_teh_",
                "Richa! dal-X may fly",
            ),
            (
                "m4",
                "c2",
                "u3",
                "shining_teh_6813",
                "shining_teh_",
                "other channel",
            ),
            (
                "m5",
                "c1",
                "u3",
                "shining_teh_6813",
                "shining_teh_",
                "!quote clown",
            ),
            ("m6", "c1", "u3", "shining_teh_6813", "shining_teh_", "   "),
            ("m7", "c1", "bot", "Crow", "Crow", "shining_teh_ meant: ..."),
            (
                "m8",
                "c1",
                "u4",
                "shiningwork_42456",
                "shining|work",
                "pOTE SmOT",
            ),
        ];
        for (i, (mid, ch, aid, author, display, content)) in rows.iter().enumerate() {
            let values = (
                mid.to_string(),
                ch.to_string(),
                aid.to_string(),
                author.to_string(),
                display.to_string(),
                content.to_string(),
                i as i64,
            );
            db.call(move |conn| {
                conn.execute(
                    "INSERT INTO messages (message_id, channel_id, author_id, author, display_name, \
                     content, timestamp) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    rusqlite::params![
                        values.0, values.1, values.2, values.3, values.4, values.5, values.6
                    ],
                )
            })
            .await
            .unwrap();
        }
        db
    }

    async fn latest(db: &Connection, who: Who) -> Option<ChatMessage> {
        find_latest_by(db, "c1".into(), who, "bot".into(), "Crow".into())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn finds_the_latest_real_message_from_any_of_a_persons_accounts() {
        let db = test_db().await;
        // "shining" covers all three of his accounts; the newest real message wins.
        let found = latest(&db, Who::Name("shining".into())).await.unwrap();
        assert_eq!(
            (found.name.as_str(), found.content.as_str()),
            ("shining|work", "pOTE SmOT")
        );

        // Commands, blank messages, other channels and the bot itself are skipped.
        let found = latest(&db, Who::Name("shining_teh_".into())).await.unwrap();
        assert_eq!(found.content, "Richa! dal-X may fly");
        assert!(latest(&db, Who::Name("crow".into())).await.is_none());

        // "_" is literal: "shining_teh" must not match "shiningXteh".
        let found = latest(&db, Who::Name("shining_teh".into())).await.unwrap();
        assert_eq!(found.name, "shining_teh_");
        let found = latest(&db, Who::Name("shiningXteh".into())).await.unwrap();
        assert_eq!(found.content, "not him");

        // Mentions match the account id; matching is case-insensitive by name.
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

        // Bare !interpret: the last real message from anyone, skipping the
        // bot's reply and any commands after it.
        assert_eq!(latest(&db, Who::Anyone).await.unwrap().content, "pOTE SmOT");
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
    async fn context_is_the_channels_messages_just_before_oldest_first() {
        let db = test_db().await;
        let target = find_by_message_id(&db, "m8".into()).await.unwrap().unwrap();
        let context = context_before(&db, "c1".into(), target.row_id, 3)
            .await
            .unwrap();
        let texts: Vec<&str> = context.iter().map(|m| m.content.as_str()).collect();
        // Blank messages are skipped; the bot's messages and commands stay as context.
        assert_eq!(
            texts,
            vec![
                "Richa! dal-X may fly",
                "!quote clown",
                "shining_teh_ meant: ..."
            ]
        );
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
    fn prompt_contains_the_message_context_and_link_titles() {
        let target = chat("shining_teh_", "https://youtu.be/abc dude");
        let context = vec![chat("Queued", "anyone remember Space Hulk?")];
        let titles = vec![(
            "https://youtu.be/abc".to_string(),
            "\"Space Hulk OST\" by Amiga".to_string(),
        )];
        let people = vec!["dal-X".to_string(), "Queued".to_string()];
        let p = build_prompt("PERSONALITY", &target, &context, &titles, &people);
        assert!(p.starts_with("PERSONALITY"));
        assert!(p.contains("what shining_teh_ meant"));
        assert!(p.contains("Queued: anyone remember Space Hulk?"));
        assert!(p.contains("The message from shining_teh_:\nhttps://youtu.be/abc dude"));
        assert!(p.contains("https://youtu.be/abc is the YouTube video \"Space Hulk OST\" by Amiga"));
        assert!(p.contains("People recently active in the chat: dal-X, Queued"));
        assert!(p.contains("strokes, seizures"));
        assert!(p.contains("Never invent titles or references"));
        let bare = build_prompt("P", &target, &[], &[], &[]);
        assert!(bare.contains("(none available)") && bare.contains("chat: (unknown)"));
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
    fn reply_quotes_the_message_without_reposting_embeds() {
        let target = chat(
            "shining_teh_",
            "look https://example.com/a_b\nsecond line [Image: cat.png | image/png | https://cdn.discordapp.com/x/cat.png]",
        );
        let r = format_reply(&target, "He found a cat picture.");
        assert_eq!(
            r,
            "shining\\_teh\\_: \u{201c}look <https://example.com/a_b> second line [Image: cat.png]\u{201d}\n\
             Best guess: He found a cat picture."
        );
        let long = chat("x", &"y".repeat(1000));
        assert!(format_reply(&long, "g").chars().count() < 400);
    }
}
