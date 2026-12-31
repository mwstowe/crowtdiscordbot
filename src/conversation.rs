//! Recognising when someone is answering the bot without using its name.
//!
//! "Crow, are you ok?" is plainly addressed to the bot, but the reply to its
//! answer ("I already told you, dingus.") is just as plainly addressed to it,
//! and nobody wants to type its name every turn. The bias is toward silence:
//! a message counts as a reply to the bot only if it passes two checks.
//!
//! 1. A cheap, deterministic gate ([`ConversationTracker`]): the bot spoke
//!    last in the channel, within the last [`FOLLOWUP_WINDOW`], while talking to
//!    this same person, and nobody else has spoken since.
//! 2. A strict model judgment ([`judge_followup`]) that must call it obvious.
//!    Any doubt, timeout or error means "not a reply".
//!
//! A Discord reply to one of the bot's own messages needs no judgment: it is
//! addressed to the bot by construction.

use crate::gemini_api::GeminiClient;
use serenity::model::id::{ChannelId, MessageId};
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// How long after the bot speaks a reply can still count as part of the exchange.
pub const FOLLOWUP_WINDOW: Duration = Duration::from_secs(90);

/// The bot's reply must follow being addressed by at most this long (typing
/// delays and model latency); otherwise it spoke for some other reason.
const REPLY_LATENCY: Duration = Duration::from_secs(60);

/// Time allowed for the model's judgment before giving up (and saying no).
const JUDGE_TIMEOUT: Duration = Duration::from_secs(12);

/// Bounded memory of per-message decisions.
const REMEMBERED_MESSAGES: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Speaker {
    Bot,
    Human(String),
}

#[derive(Debug)]
struct ChannelState {
    last_speaker: Speaker,
    bot_spoke_at: Option<Instant>,
    /// Who the bot last decided to answer, and when.
    partner: Option<(String, Instant)>,
}

#[derive(Default)]
struct Inner {
    channels: HashMap<ChannelId, ChannelState>,
    candidates: VecDeque<MessageId>,
    verdicts: HashMap<MessageId, bool>,
    verdict_order: VecDeque<MessageId>,
}

/// Tracks, per channel, whether the latest message could be a reply to the bot.
#[derive(Default)]
pub struct ConversationTracker {
    inner: Mutex<Inner>,
}

/// A stable identity for whoever wrote a message. IRC users arrive through a
/// gateway bot and share its Discord ID, so they are told apart by name.
pub fn speaker_key(gateway_username: Option<&str>, user_id: u64) -> String {
    match gateway_username {
        Some(name) if !name.trim().is_empty() => format!("gw:{}", name.trim().to_lowercase()),
        _ => format!("user:{user_id}"),
    }
}

impl ConversationTracker {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The bot just sent a message in `channel`.
    pub fn note_bot_message(&self, channel: ChannelId, now: Instant) {
        let mut inner = self.lock();
        let state = inner.channels.entry(channel).or_insert(ChannelState {
            last_speaker: Speaker::Bot,
            bot_spoke_at: None,
            partner: None,
        });
        state.last_speaker = Speaker::Bot;
        state.bot_spoke_at = Some(now);
    }

    /// The bot decided to answer `speaker` (they addressed it, or were judged
    /// to be replying to it).
    pub fn note_addressed(&self, channel: ChannelId, speaker: &str, now: Instant) {
        let mut inner = self.lock();
        if let Some(state) = inner.channels.get_mut(&channel) {
            state.partner = Some((speaker.to_string(), now));
        } else {
            inner.channels.insert(
                channel,
                ChannelState {
                    last_speaker: Speaker::Human(speaker.to_string()),
                    bot_spoke_at: None,
                    partner: Some((speaker.to_string(), now)),
                },
            );
        }
    }

    /// Someone other than the bot spoke. Records them as the latest speaker and
    /// remembers whether the message passes the gate above. Call exactly once
    /// per message, in order.
    pub fn note_human_message(
        &self,
        channel: ChannelId,
        message: MessageId,
        speaker: &str,
        now: Instant,
    ) -> bool {
        let mut inner = self.lock();
        let candidate = match inner.channels.get(&channel) {
            Some(state) => could_be_reply(state, speaker, now),
            None => false,
        };

        match inner.channels.get_mut(&channel) {
            Some(state) => state.last_speaker = Speaker::Human(speaker.to_string()),
            None => {
                inner.channels.insert(
                    channel,
                    ChannelState {
                        last_speaker: Speaker::Human(speaker.to_string()),
                        bot_spoke_at: None,
                        partner: None,
                    },
                );
            }
        }

        if candidate {
            inner.candidates.push_back(message);
            while inner.candidates.len() > REMEMBERED_MESSAGES {
                inner.candidates.pop_front();
            }
        }
        candidate
    }

    /// Did [`note_human_message`] mark this message as a possible reply?
    pub fn is_candidate(&self, message: MessageId) -> bool {
        self.lock().candidates.contains(&message)
    }

    /// A previously recorded judgment for this message, if any.
    pub fn verdict(&self, message: MessageId) -> Option<bool> {
        self.lock().verdicts.get(&message).copied()
    }

    pub fn record_verdict(&self, message: MessageId, is_reply: bool) {
        let mut inner = self.lock();
        if inner.verdicts.insert(message, is_reply).is_none() {
            inner.verdict_order.push_back(message);
        }
        while inner.verdict_order.len() > REMEMBERED_MESSAGES {
            if let Some(old) = inner.verdict_order.pop_front() {
                inner.verdicts.remove(&old);
            }
        }
    }
}

/// The deterministic gate: the bot spoke last, recently, to this person.
fn could_be_reply(state: &ChannelState, speaker: &str, now: Instant) -> bool {
    if state.last_speaker != Speaker::Bot {
        return false; // someone else spoke since, or the bot never has
    }
    let Some(spoke) = state.bot_spoke_at else {
        return false;
    };
    if now.saturating_duration_since(spoke) > FOLLOWUP_WINDOW {
        return false;
    }
    let Some((partner, addressed_at)) = &state.partner else {
        return false; // the bot spoke on its own initiative: nobody to answer
    };
    if partner != speaker {
        return false;
    }
    // The bot's message must be the answer to being addressed, not a later,
    // unrelated remark.
    match spoke.checked_duration_since(*addressed_at) {
        Some(latency) => latency <= REPLY_LATENCY,
        None => false,
    }
}

/// Messages not worth asking the model about: commands, empty text, a bare
/// link, or nothing resembling words.
pub fn worth_judging(content: &str) -> bool {
    let text = content.trim();
    if text.is_empty() || text.starts_with('!') || text.starts_with(".s/") || text.starts_with("./")
    {
        return false;
    }
    let is_bare_link = !text.contains(char::is_whitespace)
        && (text.starts_with("http://") || text.starts_with("https://"));
    if is_bare_link {
        return false;
    }
    text.chars().filter(|c| c.is_alphabetic()).count() >= 2
}

/// One line of conversation context for the judge.
#[derive(Debug, Clone)]
pub struct ContextLine {
    pub speaker: String,
    pub is_bot: bool,
    pub text: String,
}

/// The judge's instructions and the conversation to judge.
pub fn judge_prompt(
    bot_name: &str,
    speaker: &str,
    context: &[ContextLine],
    bot_last: &str,
    new_message: &str,
) -> String {
    let mut conversation = String::new();
    for line in context {
        let who = if line.is_bot {
            format!("{bot_name} (the bot)")
        } else {
            line.speaker.clone()
        };
        conversation.push_str(&format!("{who}: {}\n", line.text.replace('\n', " ")));
    }
    format!(
        "You are watching a group chat that includes a bot named {bot_name}. {bot_name} just said \
         something to {speaker}, and {speaker} then wrote the next message with nobody else speaking \
         in between. Decide whether {speaker}'s new message is directed at {bot_name}, answering or \
         continuing their exchange, rather than being said to the room, to someone else, or about \
         something new.\n\n\
         Be strict. Answer true only when it is obvious from the words alone: a direct answer to \
         {bot_name}'s question, a rebuttal or reaction aimed at what {bot_name} said (\"I already told \
         you\", \"that's not what I meant\", \"no, the other one\"), or a clear follow-up question. \
         Answer false when it could just as well be general chatter, is addressed to or about another \
         person, changes the subject, or is a bare reaction that invites no answer (\"lol\", \"nice\", \
         \"thanks\"). When unsure, answer false.\n\n\
         Recent conversation, oldest first:\n{conversation}\n\
         {bot_name}'s last message: {bot_last}\n\
         {speaker}'s new message: {new_message}\n\n\
         Give a short reason, then your answer."
    )
}

fn judge_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "OBJECT",
        "properties": {
            "reason": { "type": "STRING" },
            "directed_at_bot": { "type": "BOOLEAN" }
        },
        "required": ["reason", "directed_at_bot"],
        "propertyOrdering": ["reason", "directed_at_bot"]
    })
}

/// Read the judge's answer. Anything other than an explicit `true` is `false`.
pub fn parse_verdict(answer: &serde_json::Value) -> bool {
    answer.get("directed_at_bot").and_then(|v| v.as_bool()) == Some(true)
}

/// Ask the model whether `new_message` is directed at the bot. Fails closed:
/// an error, timeout or unusable answer means "not a reply".
pub async fn judge_followup(
    gemini: &GeminiClient,
    bot_name: &str,
    speaker: &str,
    context: &[ContextLine],
    new_message: &str,
) -> bool {
    let bot_last = context
        .iter()
        .rev()
        .find(|line| line.is_bot)
        .map(|line| line.text.as_str())
        .unwrap_or("");
    let prompt = judge_prompt(bot_name, speaker, context, bot_last, new_message);
    match gemini
        .generate_structured_json(&prompt, judge_schema(), JUDGE_TIMEOUT)
        .await
    {
        Ok(answer) => {
            let verdict = parse_verdict(&answer);
            info!(
                "Follow-up judgment for {speaker}: {verdict} ({})",
                answer.get("reason").and_then(|r| r.as_str()).unwrap_or("")
            );
            verdict
        }
        Err(e) => {
            warn!("Follow-up judgment unavailable ({e}); treating as not a reply");
            false
        }
    }
}

/// Keep only the lines the judge needs: recent history ending at the new message.
pub fn trim_context(lines: Vec<ContextLine>, keep: usize) -> Vec<ContextLine> {
    let skip = lines.len().saturating_sub(keep);
    lines.into_iter().skip(skip).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PYTHAGORAS: &str = "gw:pythagoras";
    const DEL: &str = "user:222";

    fn ch(n: u64) -> ChannelId {
        ChannelId::new(n)
    }

    fn msg(n: u64) -> MessageId {
        MessageId::new(n)
    }

    fn at(base: Instant, secs: u64) -> Instant {
        base + Duration::from_secs(secs)
    }

    /// `who` addresses the bot at +0s and the bot answers at +`reply_after`s.
    fn exchange(t: &ConversationTracker, base: Instant, who: &str, reply_after: u64) {
        t.note_human_message(ch(1), msg(1), who, base);
        t.note_addressed(ch(1), who, at(base, 1));
        t.note_bot_message(ch(1), at(base, reply_after));
    }

    #[test]
    fn the_reported_exchange_is_recognised() {
        // 13:41:03 Pythagoras: "Crow, I'm ok, are you ok?"
        // 13:41:07 Crow answers him; 13:41:31 "I already told you, dingus."
        let (t, base) = (ConversationTracker::default(), Instant::now());
        exchange(&t, base, PYTHAGORAS, 4);
        assert!(t.note_human_message(ch(1), msg(2), PYTHAGORAS, at(base, 28)));
        assert!(t.is_candidate(msg(2)));
        assert!(
            !t.is_candidate(msg(1)),
            "his first message was a plain address"
        );
    }

    #[test]
    fn a_conversation_can_keep_going_while_each_turn_follows_the_last() {
        let (t, base) = (ConversationTracker::default(), Instant::now());
        exchange(&t, base, PYTHAGORAS, 4);
        assert!(t.note_human_message(ch(1), msg(2), PYTHAGORAS, at(base, 20)));
        // The bot decides to answer, and does.
        t.note_addressed(ch(1), PYTHAGORAS, at(base, 20));
        t.note_bot_message(ch(1), at(base, 26));
        assert!(t.note_human_message(ch(1), msg(3), PYTHAGORAS, at(base, 50)));
    }

    #[test]
    fn someone_else_speaking_ends_the_exchange() {
        let (t, base) = (ConversationTracker::default(), Instant::now());
        exchange(&t, base, PYTHAGORAS, 4);
        assert!(!t.note_human_message(ch(1), msg(2), DEL, at(base, 10)));
        // Even the original partner no longer counts: the room moved on.
        assert!(!t.note_human_message(ch(1), msg(3), PYTHAGORAS, at(base, 15)));
    }

    #[test]
    fn a_different_person_right_after_the_bot_is_not_the_partner() {
        let (t, base) = (ConversationTracker::default(), Instant::now());
        exchange(&t, base, PYTHAGORAS, 4);
        assert!(!t.note_human_message(ch(1), msg(2), DEL, at(base, 10)));
    }

    #[test]
    fn the_window_is_ninety_seconds_after_the_bot_spoke() {
        for (delay, expected) in [(89, true), (90, true), (91, false), (600, false)] {
            let (t, base) = (ConversationTracker::default(), Instant::now());
            exchange(&t, base, PYTHAGORAS, 4);
            let reply = t.note_human_message(ch(1), msg(2), PYTHAGORAS, at(base, 4 + delay));
            assert_eq!(reply, expected, "{delay}s after the bot spoke");
        }
    }

    #[test]
    fn a_remark_the_bot_made_on_its_own_has_no_one_to_answer_it() {
        let (t, base) = (ConversationTracker::default(), Instant::now());
        t.note_human_message(ch(1), msg(1), PYTHAGORAS, base);
        t.note_bot_message(ch(1), at(base, 5)); // spontaneous interjection
        assert!(!t.note_human_message(ch(1), msg(2), PYTHAGORAS, at(base, 15)));
    }

    #[test]
    fn a_later_unrelated_remark_is_not_the_answer_to_being_addressed() {
        // The bot answered long after being addressed, so this isn't that reply.
        let (t, base) = (ConversationTracker::default(), Instant::now());
        t.note_human_message(ch(1), msg(1), PYTHAGORAS, base);
        t.note_addressed(ch(1), PYTHAGORAS, at(base, 1));
        t.note_bot_message(ch(1), at(base, 120));
        assert!(!t.note_human_message(ch(1), msg(2), PYTHAGORAS, at(base, 130)));
        // Nor is a remark the bot made *before* it was addressed.
        let (t, base) = (ConversationTracker::default(), Instant::now());
        t.note_bot_message(ch(1), base);
        t.note_addressed(ch(1), PYTHAGORAS, at(base, 5));
        assert!(!t.note_human_message(ch(1), msg(2), PYTHAGORAS, at(base, 10)));
    }

    #[test]
    fn only_the_first_message_after_the_bot_is_a_candidate() {
        let (t, base) = (ConversationTracker::default(), Instant::now());
        exchange(&t, base, PYTHAGORAS, 4);
        assert!(t.note_human_message(ch(1), msg(2), PYTHAGORAS, at(base, 20)));
        assert!(!t.note_human_message(ch(1), msg(3), PYTHAGORAS, at(base, 22)));
    }

    #[test]
    fn channels_are_independent() {
        let (t, base) = (ConversationTracker::default(), Instant::now());
        exchange(&t, base, PYTHAGORAS, 4);
        assert!(!t.note_human_message(ch(2), msg(2), PYTHAGORAS, at(base, 10)));
        assert!(t.note_human_message(ch(1), msg(3), PYTHAGORAS, at(base, 10)));
    }

    #[test]
    fn a_silent_start_has_nothing_to_reply_to() {
        let t = ConversationTracker::default();
        assert!(!t.note_human_message(ch(1), msg(1), PYTHAGORAS, Instant::now()));
        assert!(!t.is_candidate(msg(1)));
    }

    #[test]
    fn remembered_messages_are_bounded() {
        let (t, base) = (ConversationTracker::default(), Instant::now());
        t.note_human_message(ch(1), msg(1000), PYTHAGORAS, base);
        // Message ids start at 1; each of these 100 turns is a candidate.
        for id in 1..=100u64 {
            let start = id * 10;
            t.note_addressed(ch(1), PYTHAGORAS, at(base, start));
            t.note_bot_message(ch(1), at(base, start + 2));
            assert!(t.note_human_message(ch(1), msg(id), PYTHAGORAS, at(base, start + 5)));
            t.record_verdict(msg(id), id % 2 == 0);
        }
        assert!(!t.is_candidate(msg(1)) && t.is_candidate(msg(100)));
        assert_eq!(t.verdict(msg(1)), None);
        assert_eq!(t.verdict(msg(99)), Some(false));
        assert_eq!(t.verdict(msg(100)), Some(true));
    }

    #[test]
    fn speakers_are_told_apart_by_gateway_name_or_discord_id() {
        assert_eq!(speaker_key(Some(" Pythagoras "), 7), "gw:pythagoras");
        assert_eq!(speaker_key(Some("PYTHAGORAS"), 8), "gw:pythagoras");
        assert_ne!(
            speaker_key(Some("pythagoras"), 7),
            speaker_key(Some("plato"), 7)
        );
        assert_eq!(speaker_key(None, 222), "user:222");
        assert_eq!(speaker_key(Some("  "), 222), "user:222");
    }

    #[test]
    fn only_messages_that_look_like_speech_are_judged() {
        for yes in [
            "I already told you, dingus.",
            "no",
            "ok",
            "lol",
            "Why would you say that?",
        ] {
            assert!(worth_judging(yes), "{yes}");
        }
        for no in [
            "",
            "   ",
            "!quote -id",
            ".s/a/b/",
            "./a/b/",
            "k",
            "🙂",
            "12345",
            "https://example.com/some/page",
        ] {
            assert!(!worth_judging(no), "{no:?}");
        }
        // A link with words around it is still speech.
        assert!(worth_judging("see https://example.com for details"));
    }

    #[test]
    fn the_judge_is_told_to_be_strict_and_sees_the_exchange() {
        let context = [
            ContextLine {
                speaker: "Pythagoras".into(),
                is_bot: false,
                text: "Crow, I'm ok, are you ok?".into(),
            },
            ContextLine {
                speaker: "Crow".into(),
                is_bot: true,
                text: "We're all fine here,\nhow are you?".into(),
            },
        ];
        let prompt = judge_prompt(
            "Crow",
            "Pythagoras",
            &context,
            "We're all fine here, how are you?",
            "I already told you, dingus.",
        );
        for expected in [
            "Pythagoras: Crow, I'm ok, are you ok?",
            "Crow (the bot): We're all fine here, how are you?",
            "Crow's last message: We're all fine here, how are you?",
            "Pythagoras's new message: I already told you, dingus.",
            "Be strict.",
            "When unsure, answer false.",
            "\"lol\"",
        ] {
            assert!(
                prompt.contains(expected),
                "missing {expected:?} in:\n{prompt}"
            );
        }
        assert!(
            !prompt.contains("here,\nhow"),
            "newlines inside a line must be flattened"
        );
    }

    #[test]
    fn only_an_explicit_yes_counts() {
        assert!(parse_verdict(
            &serde_json::json!({ "reason": "x", "directed_at_bot": true })
        ));
        for no in [
            serde_json::json!({ "directed_at_bot": false }),
            serde_json::json!({ "directed_at_bot": "true" }),
            serde_json::json!({ "directed_at_bot": null }),
            serde_json::json!({ "reason": "unsure" }),
            serde_json::json!("true"),
            serde_json::json!(null),
        ] {
            assert!(!parse_verdict(&no), "{no}");
        }
    }

    #[test]
    fn context_is_trimmed_to_the_most_recent_lines() {
        let lines: Vec<ContextLine> = (0..10)
            .map(|i| ContextLine {
                speaker: format!("s{i}"),
                is_bot: false,
                text: format!("t{i}"),
            })
            .collect();
        let kept = trim_context(lines.clone(), 4);
        assert_eq!(
            kept.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(),
            ["t6", "t7", "t8", "t9"]
        );
        assert_eq!(trim_context(lines, 50).len(), 10);
    }
}
