use anyhow::Result;
use rand::RngExt;
use serenity::all::*;
use serenity::async_trait;
use serenity::builder::{CreateMessage, GetMessages};
use serenity::model::channel::Message;
use serenity::model::channel::MessageReference;
use serenity::model::gateway::Ready;
use serenity::model::id::{ChannelId, MessageId};
use serenity::prelude::*;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use tokio_rusqlite::Connection;
use tracing::{debug, error, info};

// Import modules
mod buzz;
mod caption_match;
mod clip_selection;
mod config;
mod conversation;
mod crime_fighting;
mod database;
mod db_utils;
mod display_name;
mod duckduckgo_search;
mod fact_interjection;
mod fill_silence;
mod frinkiac;
mod gemini_api;
mod giphy;
mod http_retry;
mod image_generation;
mod interpret;
mod lastseen;
mod masterlist;
mod media_utils;
mod morbotron;
mod multi_response_generator;
mod news_feed;
mod news_interjection;
mod news_verification;
mod prompt_templates;
mod quote_edit;
mod rate_limiter;
mod response_timing;
mod text_formatting;
mod trump_insult;
mod utils;
mod web_gif_search;

// Helper function to check if a response looks like a prompt
mod bandname;
mod celebrity_status;
mod mst3k_quotes;
mod regex_substitution;
mod unknown_command;

// Use our modules
use buzz::handle_buzz_command;
use celebrity_status::handle_aliveordead_command;
use config::{load_config, parse_config, ParsedConfig};
use crime_fighting::CrimeFightingGenerator;
use database::DatabaseManager;
use display_name::{clean_display_name, get_best_display_name};
use duckduckgo_search::DuckDuckGoSearchClient;
use frinkiac::{handle_frinkiac_command, FrinkiacClient};
use gemini_api::{GeminiClient, GeminiConfig};
use image_generation::handle_imagine_command;
use lastseen::handle_lastseen_command;
use morbotron::{handle_morbotron_command, MorbotronClient};
use multi_response_generator::{MultiResponseConfig, MultiResponseGenerator};
use news_interjection::handle_news_interjection;
use regex_substitution::handle_regex_substitution;
use response_timing::apply_realistic_delay;
use unknown_command::handle_unknown_command;

// Define keys for the client data
struct RecentSpeakersKey;
impl TypeMapKey for RecentSpeakersKey {
    type Value = Arc<RwLock<VecDeque<(String, String)>>>; // (username, display_name)
}

struct MessageHistoryKey;
impl TypeMapKey for MessageHistoryKey {
    type Value = Arc<RwLock<VecDeque<Message>>>;
}

/// Pre-compiled regex patterns for is_bot_addressed
struct BotAddressPatterns {
    name_boundary: regex::Regex,
    negative: Vec<regex::Regex>,
    positive: Vec<regex::Regex>,
}

impl BotAddressPatterns {
    fn new(bot_name: &str) -> Self {
        let name = bot_name.to_lowercase();
        let escaped = regex::escape(&name);

        let name_boundary = regex::Regex::new(&format!(r"\b{escaped}\b")).unwrap();

        let neg_strs = [
            format!(r"than {escaped}\b"),
            format!(r"like {escaped}\b"),
            format!(r"about {escaped}\b"),
            format!(r"with {escaped}\b"),
            format!(r"and {escaped}\b"),
            format!(r"or {escaped}\b"),
            format!(r"for {escaped}\b"),
            format!(r"the {escaped}\b"),
            format!(r"a {escaped}\b"),
            format!(r"an {escaped}\b"),
            format!(r"this {escaped}\b"),
            format!(r"that {escaped}\b"),
            format!(r"my {escaped}\b"),
            format!(r"your {escaped}\b"),
            format!(r"our {escaped}\b"),
            format!(r"their {escaped}\b"),
            format!(r"his {escaped}\b"),
            format!(r"her {escaped}\b"),
            format!(r"its {escaped}\b"),
            format!(r"picked {escaped}\b"),
            format!(r"chose {escaped}\b"),
            format!(r"selected {escaped}\b"),
            format!(r"named {escaped}\b"),
            format!(r"called {escaped}\b"),
            format!(r"{escaped} is\b"),
            format!(r"{escaped} was\b"),
            format!(r"{escaped} has\b"),
            format!(r"{escaped} isn't\b"),
            format!(r"{escaped} doesn't\b"),
            format!(r"{escaped} didn't\b"),
            format!(r"{escaped} won't\b"),
            format!(r"{escaped} can't\b"),
            format!(r"{escaped} rhymes"),
            format!(r"rhymes with {escaped}"),
            format!(r"{escaped} and"),
            format!(r"more of a {escaped}"),
            format!(r"less of a {escaped}"),
            format!(r"kind of {escaped}"),
            format!(r"sort of {escaped}"),
            format!(r"type of {escaped}"),
        ];
        let negative = neg_strs
            .iter()
            .filter_map(|p| regex::Regex::new(p).ok())
            .collect();

        let pos_strs = [
            format!(r"{escaped}\?"),
            format!(r"{escaped}!"),
            format!(r"{escaped},"),
            format!(r"{escaped}:"),
            format!(r"{escaped} can you"),
            format!(r"{escaped} could you"),
            format!(r"{escaped} will you"),
            format!(r"{escaped} would you"),
            format!(r"{escaped} please"),
            format!(r"ask {escaped}"),
            format!(r"tell {escaped}"),
            format!(r", {escaped}"),
            format!(r" {escaped}\."),
        ];
        let positive = pos_strs
            .iter()
            .filter_map(|p| regex::Regex::new(&format!(r"\b{p}\b")).ok())
            .collect();

        Self {
            name_boundary,
            negative,
            positive,
        }
    }
}

struct Bot {
    bot_user_id: Arc<RwLock<Option<UserId>>>,
    address_patterns: BotAddressPatterns,
    followed_channels: Vec<ChannelId>,
    db_manager: DatabaseManager,
    search_client: Option<DuckDuckGoSearchClient>,
    gemini_client: Option<GeminiClient>,
    multi_response_generator: Option<MultiResponseGenerator>,
    frinkiac_client: FrinkiacClient,
    morbotron_client: MorbotronClient,
    bot_name: String,
    message_db: Option<Arc<Connection>>,
    message_history_limit: usize,
    commands: HashMap<String, String>,
    keyword_triggers: Vec<(Vec<String>, String)>,
    crime_generator: CrimeFightingGenerator,
    trump_insult_generator: trump_insult::TrumpInsultGenerator,
    band_genre_generator: bandname::BandGenreGenerator,
    gateway_bot_ids: Vec<u64>,
    duckduckgo_search_enabled: bool,
    /// Answer replies to the bot that don't use its name (see conversation.rs).
    conversation_followups: bool,
    conversations: conversation::ConversationTracker,
    gemini_interjection_prompt: Option<String>,
    imagine_channels: Vec<String>,
    pollinations_api_key: Option<String>,
    together_api_key: Option<String>,
    cloudflare_account_id: Option<String>,
    cloudflare_api_token: Option<String>,
    image_rate_limiter: rate_limiter::RateLimiter,
    http_client: reqwest::Client,
    start_time: Instant,
    gemini_context_messages: usize,
    interjection_mst3k_probability: f64,
    interjection_pondering_probability: f64,
    interjection_ai_probability: f64,
    interjection_fact_probability: f64,
    interjection_news_probability: f64,
    fill_silence_manager: Arc<fill_silence::FillSilenceManager>,
    // Track the last seen message timestamp for each channel
    last_seen_message: Arc<RwLock<HashMap<ChannelId, (serenity::model::Timestamp, MessageId)>>>,
    // Track processed message IDs to prevent duplicate processing
    processed_messages: Arc<RwLock<VecDeque<MessageId>>>,
    quiet_channels: Vec<String>,
    giphy_client: Option<giphy::GiphyClient>,
    headline_cache: news_feed::HeadlineCache,
    news_feeds_config: Option<String>,
    /// Tracks URLs that have already been posted to avoid repeats
    posted_news_urls: Arc<RwLock<std::collections::HashSet<String>>>,
    /// Tracks when the last spontaneous interjection was sent
    last_interjection_time: Arc<RwLock<Option<Instant>>>,
}

/// Configuration for creating a Bot instance
#[derive(Debug, Clone)]
pub struct BotConfig {
    pub followed_channels: Vec<ChannelId>,
    pub mysql_host: Option<String>,
    pub mysql_db: Option<String>,
    pub mysql_user: Option<String>,
    pub mysql_password: Option<String>,
    pub gemini_api_key: Option<String>,
    pub gemini_api_endpoint: Option<String>,
    pub gemini_prompt_wrapper: Option<String>,
    pub gemini_interjection_prompt: Option<String>,
    pub message_db: Option<Arc<Connection>>,
    pub log_prompts: bool,
    pub interjection_fact_probability: f64,
    pub gemini_personality_description: Option<String>,
    pub pollinations_api_key: Option<String>,
    pub together_api_key: Option<String>,
    pub cloudflare_account_id: Option<String>,
    pub cloudflare_api_token: Option<String>,
    pub news_feeds: Option<String>,
    pub initial_posted_urls: std::collections::HashSet<String>,
}

/// The text for `!help`. Kept in one place so every command is listed once, and
/// short enough for a single Discord message (2000 characters).
fn build_help_message(include_imagine: bool) -> String {
    let mut lines = vec![
        "Available commands:",
        "!help - Show help (!help quotes explains adding and fixing quotes, shows & episodes)",
        "!hello - Say hello",
        "!buzz - Generate corporate buzzwords",
        "!fightcrime - Generate a crime fighting duo",
        "!trump - Generate a Trump insult",
        "!bandname [name] - Generate music genre for a band",
        "!lastseen [name] - Find when a user was last active",
        "!quote [term] - Get a random quote",
        "!quote -show [show] - Get quote from specific show",
        "!quote -show [show] [term] - Get quote from a show containing a term",
        "!quote -dud [user] - Get random message from a user",
        "!quote -add -show [show] -episode [ep] [quote] - Add a quote (show & episode must exist)",
        "!quote -id [term] - Get a random quote with its number; !quote -id [number] gets that quote",
        "!quote -edit [number] [text] [-show show] [-episode ep] - Edit a quote's text or episode",
        "!quote -undo [number] - Undo a quote's latest edit",
        "!quote -history [number] - List a quote's recent edits",
        "!shows - List valid shows",
        "!shows -add [title] - Add a show",
        "!episodes -show [show] - List a show's episodes",
        "!episodes -show [show] -episode [ep] - Check whether an episode exists",
        "!episodes -add -show [show] -episode [ep] [title] - Add an episode",
        "!slogan [term] - Get a random slogan",
        "!slogan -add [slogan] - Add a new slogan",
        "!frinkiac [term] [-s season] [-e episode] - Get a Simpsons screenshot",
        "!morbotron [term] - Get a Futurama screenshot",
    ];
    if include_imagine {
        lines.push("!imagine [text] - Generate an image");
    }
    lines.push("!alive [name] - Check if a celebrity is alive or dead");
    lines.push(
        "!interpret [name] - Guess what the last thing said (or said by that person) means; reply to a message to pick it",
    );
    lines.push("!info - Show bot statistics");
    lines.join("\n")
}

impl Bot {
    // Check for missed messages after reconnection
    async fn check_missed_messages(&self, ctx: &Context) {
        info!("Checking for missed messages after reconnection...");

        // Get the last seen messages
        let last_seen = self.last_seen_message.read().await.clone();

        // For each followed channel
        for channel_id in &self.followed_channels {
            // If we have a last seen message for this channel
            if let Some((_, last_message_id)) = last_seen.get(channel_id) {
                info!(
                    "Checking for missed messages in channel {} since message ID {}",
                    channel_id, last_message_id
                );

                // Get messages after the last seen message
                let retriever = GetMessages::default();
                let retriever = retriever.after(*last_message_id).limit(50);

                match channel_id.messages(&ctx.http, retriever).await {
                    Ok(messages) => {
                        if !messages.is_empty() {
                            info!(
                                "Found {} missed messages in channel {}",
                                messages.len(),
                                channel_id
                            );

                            // Process each missed message in chronological order (oldest first)
                            for msg in messages.iter().rev() {
                                // Skip our own messages
                                if msg.author.id == self.get_bot_user_id(ctx).await {
                                    continue;
                                }

                                info!(
                                    "Processing missed message from {}: {}",
                                    msg.author.name, msg.content
                                );

                                // Process the message
                                if let Err(e) = self.process_message(ctx, msg).await {
                                    error!("Error processing missed message: {:?}", e);
                                }

                                // Update the last seen message
                                {
                                    let mut last_seen = self.last_seen_message.write().await;
                                    last_seen.insert(*channel_id, (msg.timestamp, msg.id));
                                }
                            }
                        } else {
                            info!("No missed messages in channel {}", channel_id);
                        }
                    }
                    Err(e) => {
                        error!(
                            "Error retrieving missed messages for channel {}: {:?}",
                            channel_id, e
                        );
                    }
                }
            } else {
                info!(
                    "No last seen message for channel {}, skipping missed message check",
                    channel_id
                );
            }
        }
    }

    /// Get the cached bot user ID, falling back to an HTTP call if not yet cached
    async fn get_bot_user_id(&self, ctx: &Context) -> UserId {
        if let Some(id) = *self.bot_user_id.read().await {
            return id;
        }
        // Fallback: fetch and cache
        match ctx.http.get_current_user().await {
            Ok(user) => {
                let mut cached = self.bot_user_id.write().await;
                *cached = Some(user.id);
                user.id
            }
            Err(_) => UserId::new(0),
        }
    }

    fn new(config: BotConfig, parsed_config: ParsedConfig) -> Self {
        // Define the commands the bot will respond to
        let mut commands = HashMap::new();
        commands.insert("hello".to_string(), "world!".to_string());

        // Generate a comprehensive help message with all commands. The imagine
        // command is only listed when channels are configured for it.
        let help_message = build_help_message(!parsed_config.imagine_channels.is_empty());

        commands.insert("help".to_string(), help_message);

        // Define keyword triggers - empty but we keep the structure for future additions
        let keyword_triggers = Vec::new();
        // We handle exact phrase matches separately in the message processing logic

        // Create database manager
        let db_manager = DatabaseManager::new(
            config.mysql_host.clone(),
            config.mysql_db.clone(),
            config.mysql_user.clone(),
            config.mysql_password.clone(),
        );
        info!(
            "Database manager created, is configured: {}",
            db_manager.is_configured()
        );

        // Create DuckDuckGo search client if feature is enabled
        let search_client = if parsed_config.duckduckgo_search_enabled {
            info!("Creating DuckDuckGo search client for web scraping");
            Some(DuckDuckGoSearchClient::new())
        } else {
            info!("DuckDuckGo search feature is disabled in configuration");
            None
        };

        // Create Gemini client if API key is provided
        let gemini_client = match config.gemini_api_key {
            Some(api_key) => {
                info!("Creating Gemini client with provided API key");
                info!(
                    "Gemini rate limits: {} per minute, {} per day",
                    parsed_config.gemini_rate_limit_minute, parsed_config.gemini_rate_limit_day
                );
                info!(
                    "Gemini image rate limits: {} per minute, {} per day",
                    parsed_config.gemini_image_rate_limit_minute,
                    parsed_config.gemini_image_rate_limit_day
                );
                Some(GeminiClient::new(GeminiConfig {
                    api_key,
                    api_endpoint: config.gemini_api_endpoint,
                    prompt_wrapper: config.gemini_prompt_wrapper,
                    bot_name: parsed_config.bot_name.clone(),
                    rate_limit_minute: parsed_config.gemini_rate_limit_minute,
                    rate_limit_day: parsed_config.gemini_rate_limit_day,
                    image_rate_limit_minute: parsed_config.gemini_image_rate_limit_minute,
                    image_rate_limit_day: parsed_config.gemini_image_rate_limit_day,
                    context_messages: parsed_config.gemini_context_messages,
                    log_prompts: config.log_prompts,
                    personality_description: config.gemini_personality_description,
                }))
            }
            None => {
                info!("Gemini client not created - missing API key");
                None
            }
        };

        // Create multi-response generator if Gemini client is available
        let multi_response_generator = gemini_client.as_ref().map(|client| {
            info!("Creating multi-response generator");
            MultiResponseGenerator::new(client.clone(), MultiResponseConfig::default())
        });

        // Create crime fighting generator
        let crime_generator = CrimeFightingGenerator::new();

        // Create Frinkiac client
        let frinkiac_client = FrinkiacClient::new();

        // Create Morbotron client
        let morbotron_client = MorbotronClient::new();

        // Create Trump insult generator
        let trump_insult_generator = trump_insult::TrumpInsultGenerator::new();

        // Create Band genre generator
        let band_genre_generator = bandname::BandGenreGenerator::new();

        // Initialize the fill silence manager
        let fill_silence_manager = Arc::new(fill_silence::FillSilenceManager::new(
            parsed_config.fill_silence_enabled,
            parsed_config.fill_silence_start_hours,
            parsed_config.fill_silence_max_hours,
            parsed_config.interjection_minimum_messages,
        ));

        Self {
            bot_user_id: Arc::new(RwLock::new(None)),
            address_patterns: BotAddressPatterns::new(&parsed_config.bot_name),
            followed_channels: config.followed_channels,
            db_manager,
            search_client,
            gemini_client,
            multi_response_generator,
            frinkiac_client,
            morbotron_client,
            bot_name: parsed_config.bot_name,
            message_db: config.message_db,
            message_history_limit: parsed_config.message_history_limit,
            commands,
            keyword_triggers,
            crime_generator,
            trump_insult_generator,
            band_genre_generator,
            gateway_bot_ids: parsed_config.gateway_bot_ids,
            duckduckgo_search_enabled: parsed_config.duckduckgo_search_enabled,
            conversation_followups: parsed_config.conversation_followups,
            conversations: conversation::ConversationTracker::default(),
            gemini_interjection_prompt: config.gemini_interjection_prompt,
            imagine_channels: parsed_config.imagine_channels,
            pollinations_api_key: config.pollinations_api_key,
            together_api_key: config.together_api_key,
            cloudflare_account_id: config.cloudflare_account_id,
            cloudflare_api_token: config.cloudflare_api_token,
            image_rate_limiter: rate_limiter::RateLimiter::new_with_persistence(
                parsed_config.gemini_image_rate_limit_minute,
                parsed_config.gemini_image_rate_limit_day,
                "pollinations_image_quota".to_string(),
            ),
            http_client: reqwest::Client::new(),
            start_time: Instant::now(),
            gemini_context_messages: parsed_config.gemini_context_messages,
            interjection_mst3k_probability: parsed_config.interjection_mst3k_probability,
            interjection_pondering_probability: parsed_config.interjection_pondering_probability,
            interjection_ai_probability: parsed_config.interjection_ai_probability,
            interjection_fact_probability: config.interjection_fact_probability,
            interjection_news_probability: parsed_config.interjection_news_probability,
            fill_silence_manager,
            last_seen_message: Arc::new(RwLock::new(HashMap::new())),
            processed_messages: Arc::new(RwLock::new(VecDeque::new())),
            quiet_channels: parsed_config.quiet_channels,
            giphy_client: parsed_config.giphy_api_key.map(|key| {
                giphy::GiphyClient::new(key).with_web_search(parsed_config.gif_web_search)
            }),
            headline_cache: news_feed::new_cache(),
            news_feeds_config: config.news_feeds,
            posted_news_urls: Arc::new(RwLock::new(config.initial_posted_urls)),
            last_interjection_time: Arc::new(RwLock::new(None)),
        }
    }

    // Add this method to check the database connection at startup
    async fn check_database_connection(&self) -> Result<()> {
        info!("Checking database connection...");
        if !self.db_manager.is_configured() {
            error!("❌ Database manager is not configured. Check your database credentials in CrowConfig.toml");
            return Ok(());
        }

        info!("✅ Database manager is configured");

        // Test the connection
        match self.db_manager.test_connection() {
            Ok(true) => info!("✅ Database connection test passed"),
            Ok(false) => error!("❌ Database connection test failed"),
            Err(e) => error!("❌ Error testing database connection: {:?}", e),
        }

        Ok(())
    }

    // Format a duration into a human-readable string
    fn format_duration(duration: Duration) -> String {
        let total_seconds = duration.as_secs();
        let days = total_seconds / 86400;
        let hours = (total_seconds % 86400) / 3600;
        let minutes = (total_seconds % 3600) / 60;
        let seconds = total_seconds % 60;

        if days > 0 {
            format!("{days}d {hours}h {minutes}m {seconds}s")
        } else if hours > 0 {
            format!("{hours}h {minutes}m {seconds}s")
        } else if minutes > 0 {
            format!("{minutes}m {seconds}s")
        } else {
            format!("{seconds}s")
        }
    }

    // Handle the !info command
    async fn handle_info_command(&self, ctx: &Context, msg: &Message) -> Result<()> {
        // Calculate uptime
        let uptime = self.start_time.elapsed();
        let uptime_str = Self::format_duration(uptime);

        // Get message history count
        let message_count = if let Some(db) = &self.message_db {
            match db
                .call(|conn| {
                    let mut stmt = conn.prepare("SELECT COUNT(*) FROM messages")?;
                    let count: i64 = stmt.query_row([], |row| row.get(0))?;
                    Ok::<_, rusqlite::Error>(count)
                })
                .await
            {
                Ok(count) => count.to_string(),
                Err(_) => "Unknown".to_string(),
            }
        } else {
            "Database not available".to_string()
        };

        // Get memory usage (approximate)
        let memory_usage = match std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &std::process::id().to_string()])
            .output()
        {
            Ok(output) => {
                let rss = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if rss.is_empty() {
                    "Unknown".to_string()
                } else {
                    // Convert from KB to MB
                    match rss.parse::<f64>() {
                        Ok(kb) => format!("{:.2} MB", kb / 1024.0),
                        Err(_) => "Unknown".to_string(),
                    }
                }
            }
            Err(_) => "Unknown".to_string(),
        };

        // Count followed channels
        let channel_count = self.followed_channels.len();

        // Build the info message
        let mut info = format!("**{} Bot Info**\n\n", self.bot_name);

        info.push_str(&format!("**Version:** {}\n", env!("CARGO_PKG_VERSION")));
        info.push_str(&format!("**Uptime:** {uptime_str}\n"));
        info.push_str(&format!("**Messages in database:** {message_count}\n"));
        info.push_str(&format!("**Memory usage:** {memory_usage}\n"));
        info.push_str(&format!("**Following {channel_count} channels**\n"));

        // Add feature status
        info.push_str("\n**Features:**\n");
        info.push_str(&format!(
            "- DuckDuckGo search: {}\n",
            if self.duckduckgo_search_enabled {
                "Enabled"
            } else {
                "Disabled"
            }
        ));
        info.push_str(&format!(
            "- AI responses: {}\n",
            if self.gemini_client.is_some() {
                "Enabled"
            } else {
                "Disabled"
            }
        ));
        info.push_str(&format!(
            "- Image generation: {}\n",
            if !self.imagine_channels.is_empty() {
                format!("Enabled in {} channels", self.imagine_channels.len())
            } else {
                "Disabled".to_string()
            }
        ));

        // Add API quota information if Gemini client is available
        if let Some(gemini_client) = &self.gemini_client {
            let (text_quota, _image_quota, _image_status) = gemini_client.get_quota_stats().await;
            info.push_str("\n**API Quotas:**\n");
            info.push_str(&format!("- Text API: {}\n", text_quota));
        }

        // Add Pollinations image quota
        if !self.imagine_channels.is_empty() {
            let (img_min_used, img_min_limit, img_day_used, img_day_limit) =
                self.image_rate_limiter.get_usage_stats().await;
            info.push_str(&format!(
                "- Image API (Pollinations): {}/{} per minute, {}/{} per day\n",
                img_min_used, img_min_limit, img_day_used, img_day_limit
            ));
        }

        // Send the info message
        if let Err(e) = msg.reply(&ctx.http, info).await {
            error!("Error sending info message: {:?}", e);
        }

        Ok(())
    }

    // Generate a crime fighting duo description
    async fn generate_crime_fighting_duo(&self, ctx: &Context, msg: &Message) -> Result<String> {
        // Try to get the list of recent speakers, but use defaults if anything fails
        let data = ctx.data.read().await;

        // Default names to use if we can't get real speakers
        let default_speaker1 = "The Mysterious Stranger".to_string();
        let default_speaker2 = "The Unknown Vigilante".to_string();

        // Get the username of the person who invoked the command
        let invoker_username = msg.author.name.clone();

        // Try to get real speaker names, but fall back to defaults at any error
        let (speaker1, speaker2) = match data.get::<RecentSpeakersKey>() {
            Some(recent_speakers_lock) => {
                match recent_speakers_lock.try_read() {
                    Ok(recent_speakers) => {
                        // Only log speakers at debug level
                        if tracing::level_enabled!(tracing::Level::DEBUG) {
                            let all_speakers: Vec<String> = recent_speakers
                                .iter()
                                .map(|(_, display)| display.clone())
                                .collect();
                            debug!("All speakers before filtering: {:?}", all_speakers);
                        }

                        // Log the raw speakers list to help debug
                        info!(
                            "Raw speakers list: {:?}",
                            recent_speakers
                                .iter()
                                .map(|(name, display)| format!("{name}:{display}"))
                                .collect::<Vec<String>>()
                        );

                        // Filter out the invoker from the list of potential speakers
                        let filtered_speakers: Vec<(String, String)> = recent_speakers
                            .iter()
                            .filter(|(username, _)| username != &invoker_username)
                            .cloned()
                            .collect();

                        // Only log filtered speakers at debug level
                        if tracing::level_enabled!(tracing::Level::DEBUG) {
                            let filtered_names: Vec<String> = filtered_speakers
                                .iter()
                                .map(|(_, display)| display.clone())
                                .collect();
                            debug!(
                                "Filtered speakers (excluding invoker): {:?}",
                                filtered_names
                            );
                        }

                        if filtered_speakers.len() >= 2 {
                            // Get the last two speakers (most recent first)
                            // Since VecDeque is ordered with most recent at the back,
                            // we take the last two elements from our filtered list
                            let last_idx = filtered_speakers.len() - 1;
                            let second_last_idx = filtered_speakers.len() - 2;

                            let speaker1_name = filtered_speakers[last_idx].1.clone();
                            let speaker2_name = filtered_speakers[second_last_idx].1.clone();

                            info!("Selected speakers: {} and {}", speaker1_name, speaker2_name);

                            // Use display names of the last two speakers who aren't the invoker
                            (speaker1_name, speaker2_name)
                        } else if filtered_speakers.len() == 1 && recent_speakers.len() >= 2 {
                            // If we have only one filtered speaker but at least two total speakers,
                            // use the filtered speaker and the invoker
                            let speaker1_name = filtered_speakers[0].1.clone();
                            let speaker2_name = get_best_display_name(ctx, msg).await;

                            info!(
                                "Using one filtered speaker and invoker: {} and {}",
                                speaker1_name, speaker2_name
                            );

                            (speaker1_name, speaker2_name)
                        } else {
                            info!("Not enough speakers excluding invoker, using default names for crime fighting duo");
                            (default_speaker1, default_speaker2)
                        }
                    }
                    Err(e) => {
                        error!(
                            "Could not read recent speakers lock, using default names: {:?}",
                            e
                        );
                        (default_speaker1, default_speaker2)
                    }
                }
            }
            None => {
                error!("RecentSpeakersKey not found in context data, using default names");
                (default_speaker1, default_speaker2)
            }
        };

        // Use our crime fighting generator.
        // Escape markdown in the speaker names so names like "shining_teh_"
        // don't render underscores as italics in the duo description.
        let speaker1 = display_name::escape_markdown(&speaker1);
        let speaker2 = display_name::escape_markdown(&speaker2);
        self.crime_generator.generate_duo(&speaker1, &speaker2)
    }
}

impl Bot {
    // Handle the !slogan command
    async fn handle_slogan_command(
        &self,
        http: &Http,
        msg: &Message,
        search_term: Option<String>,
    ) -> Result<()> {
        // Log the slogan request
        if let Some(term) = &search_term {
            info!("Slogan request with search term: {}", term);
        } else {
            info!("Slogan request with no search term");
        }

        self.db_manager
            .query_random_entry(http, msg, search_term, None, "slogan", false)
            .await
    }

    // Handle the !slogan -add command (add a new slogan).
    // Syntax: !slogan -add <slogan text>
    // The slogan text may optionally be wrapped in double quotes.
    async fn handle_slogan_add_command(&self, http: &Http, msg: &Message) -> Result<()> {
        // Strip the leading "!slogan" from the raw content so quoted text with
        // spaces is preserved.
        let content = msg.content.trim_start();
        let rest = content
            .strip_prefix('!')
            .and_then(|c| {
                let lower = c.to_lowercase();
                if lower.starts_with("slogan") {
                    Some(c["slogan".len()..].trim_start())
                } else {
                    None
                }
            })
            .unwrap_or("");

        let tokens = Self::tokenize_quote_args(rest);

        // Drop the -add flag; everything else forms the slogan text.
        let slogan_text = tokens
            .into_iter()
            .filter(|t| t != "-add")
            .collect::<Vec<_>>()
            .join(" ")
            .trim()
            .to_string();

        if slogan_text.is_empty() {
            msg.reply(http, "Usage: !slogan -add <slogan text>").await?;
            return Ok(());
        }

        info!("Slogan -add request: slogan='{}'", slogan_text);

        self.db_manager.add_slogan(http, msg, slogan_text).await
    }

    /// Deliver a response to a message addressed to the bot, which may ask for a
    /// GIF. Returns the text still to be sent as a normal reply, or `None` once a
    /// GIF (or the "no GIF found" notice) has been sent. Someone asked the bot
    /// directly, so it never goes silent and never posts the raw "GIF:" marker.
    async fn deliver_gif_reply(
        &self,
        ctx: &Context,
        msg: &Message,
        giphy_client: &giphy::GiphyClient,
        response: String,
        alternatives: &[String],
    ) -> Option<String> {
        let reply = |content: &str| {
            CreateMessage::new()
                .content(content)
                .reference_message(MessageReference::from(msg))
        };
        match giphy_client
            .resolve_reply(&response, alternatives, true)
            .await
        {
            giphy::GifReply::Text(text) => return Some(text),
            giphy::GifReply::Gif(url) => {
                if let Err(e) = msg.channel_id.send_message(&ctx.http, reply(&url)).await {
                    error!("Error sending GIF reply: {:?}", e);
                }
            }
            giphy::GifReply::TextThenGif { text, url } => {
                apply_realistic_delay(&text, ctx, msg.channel_id).await;
                if let Err(e) = msg.channel_id.send_message(&ctx.http, reply(&text)).await {
                    error!("Error sending text before GIF: {:?}", e);
                }
                if let Err(e) = msg.channel_id.say(&ctx.http, &url).await {
                    error!("Error sending GIF reply: {:?}", e);
                }
            }
            giphy::GifReply::Nothing => {
                info!("No GIF or text alternative found for a direct request; saying so");
                if let Err(e) = msg
                    .channel_id
                    .send_message(&ctx.http, reply(giphy::NO_GIF_REPLY))
                    .await
                {
                    error!("Error sending no-GIF notice: {:?}", e);
                }
            }
        }
        None
    }

    // Handle the !quote command
    async fn handle_quote_command(
        &self,
        http: &Http,
        msg: &Message,
        args: Vec<&str>,
    ) -> Result<()> {
        // Parse arguments
        let mut search_term = None;
        let mut show_name = None;
        let mut show_ids = false;

        let mut i = 0;
        while i < args.len() {
            if args[i] == "-id" {
                // A number right after -id is a quote number; otherwise -id only
                // adds numbers to the output.
                if let Some(id) = args
                    .get(i + 1)
                    .and_then(|a| quote_edit::parse_quote_number(a))
                {
                    let command = if args.len() == 2 {
                        quote_edit::Command::Show { id }
                    } else {
                        quote_edit::Command::Invalid(format!(
                            "A quote number can't be combined with a search or -show. Try !quote -id {id}"
                        ))
                    };
                    return quote_edit::handle(&self.db_manager, None, http, msg, None, command)
                        .await;
                }
                show_ids = true;
                i += 1;
            } else if args[i] == "-show" && i + 1 < args.len() {
                // Treat only the first word after -show as the show name.
                // Any subsequent non-flag words fall through to the search term,
                // so `!quote -show mst3k clown` filters by show "mst3k" AND term "clown".
                i += 1;
                show_name = Some(args[i].to_string());
                i += 1;
            } else if !args[i].starts_with('-') {
                // If not a flag, treat as search term
                if search_term.is_none() {
                    let mut terms = Vec::new();
                    while i < args.len() && !args[i].starts_with('-') {
                        terms.push(args[i]);
                        i += 1;
                    }
                    search_term = Some(terms.join(" "));
                } else {
                    i += 1;
                }
            } else {
                // Skip unknown flags
                i += 1;
            }
        }

        // Log the quote request
        if let Some(term) = &search_term {
            info!("Quote request with search term: {}", term);
        } else {
            info!("Quote request with no search term");
        }

        if let Some(show) = &show_name {
            info!("Quote request filtered by show: {}", show);
        }

        // Pass both search term and show name to the database manager
        self.db_manager
            .query_random_entry(http, msg, search_term, show_name, "quote", show_ids)
            .await
    }

    // Handle the !quote -add command (add a new quote).
    // Syntax: !quote -add -show <show> -episode <ep> <quote text>
    // The quote text may be wrapped in double quotes; -show/-episode values
    // may also be quoted to allow spaces.
    async fn handle_quote_add_command(&self, http: &Http, msg: &Message) -> Result<()> {
        // Strip the leading "!quote" (and any following whitespace) from the raw
        // content so we can parse -show/-episode values that may contain spaces.
        let content = msg.content.trim_start();
        let rest = content
            .strip_prefix('!')
            .and_then(|c| {
                let lower = c.to_lowercase();
                if lower.starts_with("quote") {
                    Some(c["quote".len()..].trim_start())
                } else {
                    None
                }
            })
            .unwrap_or("");

        let tokens = Self::tokenize_quote_args(rest);

        // Parse the -show, -episode flags and collect remaining tokens as the quote.
        let mut show: Option<String> = None;
        let mut episode: Option<String> = None;
        let mut quote_parts: Vec<String> = Vec::new();

        let mut i = 0;
        while i < tokens.len() {
            match tokens[i].as_str() {
                "-add" => {
                    i += 1;
                }
                "-show" if i + 1 < tokens.len() => {
                    show = Some(tokens[i + 1].clone());
                    i += 2;
                }
                "-episode" | "-ep" if i + 1 < tokens.len() => {
                    episode = Some(tokens[i + 1].clone());
                    i += 2;
                }
                _ => {
                    quote_parts.push(tokens[i].clone());
                    i += 1;
                }
            }
        }

        let quote_text = quote_parts.join(" ").trim().to_string();

        // All three elements are required to add a quote.
        let missing = {
            let mut m = Vec::new();
            if show.is_none() {
                m.push("-show <show>");
            }
            if episode.is_none() {
                m.push("-episode <ep>");
            }
            if quote_text.is_empty() {
                m.push("<quote text>");
            }
            m
        };

        if !missing.is_empty() {
            let usage = format!(
                "Missing required argument(s): {}.\nUsage: !quote -add -show <show> -episode <ep> <quote text>\nNot sure of the show or episode code? See !shows and !episodes -show <show>. Full walkthrough: !help quotes",
                missing.join(", ")
            );
            msg.reply(http, usage).await?;
            return Ok(());
        }

        let show = show.unwrap();
        let episode = episode.unwrap();

        info!(
            "Quote -add request: show='{}', episode='{}', quote='{}'",
            show, episode, quote_text
        );

        self.db_manager
            .add_quote(http, msg, show, episode, quote_text)
            .await
    }

    // Tokenize a command argument string, honoring double-quoted substrings so
    // that values like -show "Mystery Science Theater" or quoted quote text are
    // treated as a single token.
    fn tokenize_quote_args(input: &str) -> Vec<String> {
        let mut tokens = Vec::new();
        let mut current = String::new();
        let mut in_quotes = false;
        let mut has_token = false;

        for c in input.chars() {
            match c {
                '"' => {
                    in_quotes = !in_quotes;
                    has_token = true;
                }
                c if c.is_whitespace() && !in_quotes => {
                    if has_token {
                        tokens.push(std::mem::take(&mut current));
                        has_token = false;
                    }
                }
                c => {
                    current.push(c);
                    has_token = true;
                }
            }
        }
        if has_token {
            tokens.push(current);
        }
        tokens
    }

    // Handle the !quote -dud command (quote a user)
    async fn handle_quote_dud_command(
        &self,
        http: &Http,
        msg: &Message,
        username: Option<String>,
    ) -> Result<()> {
        // Check if we have a database connection
        if let Some(db) = &self.message_db {
            let db_clone = db.clone();

            // Build the query based on whether a username was provided
            let messages = if let Some(user) = &username {
                let user_clone = user.clone();
                info!("Quote -dud request for user: {}", user_clone);

                // Query the database for messages from this user
                db_clone.call(move |conn| {
                    // First check if display_name column exists
                    let has_display_name = conn
                        .prepare("PRAGMA table_info(messages)")
                        .and_then(|mut stmt| {
                            let rows = stmt.query_map([], |row| {
                                let name: String = row.get(1)?;
                                Ok(name)
                            })?;

                            let has_display_name = rows.flatten().any(|name| name == "display_name");
                            Ok(has_display_name)
                        })
                        .unwrap_or(false);

                    let mut result = Vec::new();

                    if has_display_name {
                        let query = "SELECT author, display_name, content FROM messages WHERE author = ? OR display_name LIKE ? ORDER BY RANDOM() LIMIT 1";
                        let mut stmt = conn.prepare(query)?;
                        let search_pattern = format!("%{user_clone}%");
                        let rows = stmt.query_map([&user_clone, &search_pattern], |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, String>(2)?
                            ))
                        })?;

                        for row in rows {
                            result.push(row?);
                        }
                    } else {
                        let query = "SELECT author, author as display_name, content FROM messages WHERE author = ? ORDER BY RANDOM() LIMIT 1";
                        let mut stmt = conn.prepare(query)?;
                        let rows = stmt.query_map([&user_clone], |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, String>(2)?
                            ))
                        })?;

                        for row in rows {
                            result.push(row?);
                        }
                    }

                    Ok::<_, rusqlite::Error>(result)
                }).await?
            } else {
                info!("Quote -dud request for random user");

                // Query the database for a random message from any user
                db_clone.call(move |conn| {
                    // First check if display_name column exists
                    let has_display_name = conn
                        .prepare("PRAGMA table_info(messages)")
                        .and_then(|mut stmt| {
                            let rows = stmt.query_map([], |row| {
                                let name: String = row.get(1)?;
                                Ok(name)
                            })?;

                            let has_display_name = rows.flatten().any(|name| name == "display_name");
                            Ok(has_display_name)
                        })
                        .unwrap_or(false);

                    let query = if has_display_name {
                        "SELECT author, display_name, content FROM messages ORDER BY RANDOM() LIMIT 1"
                    } else {
                        "SELECT author, author as display_name, content FROM messages ORDER BY RANDOM() LIMIT 1"
                    };

                    let mut stmt = conn.prepare(query)?;

                    let rows = stmt.query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?
                        ))
                    })?;

                    let mut result = Vec::new();
                    for row in rows {
                        result.push(row?);
                    }

                    Ok::<_, rusqlite::Error>(result)
                }).await?
            };

            // If we found a message, send it
            if let Some((author, display_name, content)) = messages.first() {
                // Use the display name if available, otherwise fall back to author name
                let name_to_use = if !display_name.is_empty() {
                    display_name
                } else {
                    author
                };

                // Use the display_name::clean_display_name function for consistency
                // This will also strip angle brackets if the name is in gateway format
                let clean_display_name = display_name::clean_display_name(name_to_use);
                // Escape markdown so names like "shining_teh_" don't render as italics
                let clean_display_name = display_name::escape_markdown(&clean_display_name);

                msg.reply(http, format!("<{clean_display_name}> {content}"))
                    .await?;
            } else {
                // No messages found
                if let Some(user) = username {
                    msg.reply(http, format!("No messages found from user {user}"))
                        .await?;
                } else {
                    msg.reply(http, "No messages found in the database").await?;
                }
            }
        } else {
            // No database connection
            msg.reply(http, "Message history database is not available")
                .await?;
        }

        Ok(())
    }
}
impl Bot {
    /// Record that a spontaneous interjection was sent (for recency dampening)
    async fn mark_interjection_sent(&self) {
        let mut last = self.last_interjection_time.write().await;
        *last = Some(Instant::now());
    }
}

/// Recent channel messages formatted for a prompt (oldest first, one
/// "Name: text" line each), with media URLs removed. Empty if unavailable.
async fn recent_context_text(
    db: &Option<Arc<Connection>>,
    channel_id: ChannelId,
    limit: usize,
) -> String {
    let Some(db) = db else {
        return String::new();
    };
    let messages = match db_utils::get_recent_messages_with_reply_context(
        db.clone(),
        limit,
        Some(&channel_id.to_string()),
    )
    .await
    {
        Ok(messages) => messages,
        Err(e) => {
            error!("Error retrieving context for rating: {:?}", e);
            return String::new();
        }
    };
    // Messages arrive newest first; the prompt wants chronological order.
    let lines: Vec<String> = messages
        .iter()
        .rev()
        .map(|(author, display_name, _pronouns, content, _reply)| {
            let name = if display_name.is_empty() {
                author
            } else {
                display_name
            };
            format!(
                "{name}: {}",
                media_utils::strip_media_urls_from_context(content)
            )
        })
        .collect();
    lines.join("\n")
}

/// Names of the people in the recent conversation, for escaping markdown in
/// text the model writes (it echoes names like "shining_teh_" as-is, and
/// Discord would render the underscores as italics). Empty if unavailable.
async fn recent_context_names(
    db: &Option<Arc<Connection>>,
    channel_id: ChannelId,
    limit: usize,
) -> Vec<String> {
    let Some(db) = db else {
        return Vec::new();
    };
    match db_utils::get_recent_messages_with_reply_context(
        db.clone(),
        limit,
        Some(&channel_id.to_string()),
    )
    .await
    {
        Ok(messages) => display_name::names_of(
            messages
                .iter()
                .map(|(author, display, ..)| (author.as_str(), display.as_str())),
        ),
        Err(e) => {
            error!("Error retrieving names for escaping: {:?}", e);
            Vec::new()
        }
    }
}

/// Prompt asking the model to rate a spontaneous comment. When conversation
/// context is available the rating is judged against it: a quip that only
/// works as a standalone one-liner, or that refers to something not in the
/// conversation, should not pass as "relevant".
fn spontaneous_rating_prompt(comment: &str, context: &str, require_relevance: bool) -> String {
    if context.trim().is_empty() || !require_relevance {
        return format!(
            "Rate the following spontaneous comment on a scale of 1-10 for humor, relevance, and naturalness. \
            A 10 is laugh-out-loud funny and perfectly relevant. A 1 is awkward and forced.\n\n\
            Comment: \"{comment}\"\n\n\
            Respond with ONLY a single number from 1 to 10."
        );
    }
    format!(
        "Rate the following spontaneous comment on a scale of 1-10 for humor, relevance, and naturalness. \
        A 10 is laugh-out-loud funny and perfectly relevant to what people were just talking about. \
        A 1 is awkward and forced.\n\n\
        Recent conversation (oldest first):\n{context}\n\n\
        Comment: \"{comment}\"\n\n\
        Judge relevance against the conversation above. If the comment refers to something that is \
        not part of the conversation (an unrelated topic, or an old image or message), or it only works \
        as a standalone quip that could have been posted anywhere, rate it 4 or lower.\n\n\
        Respond with ONLY a single number from 1 to 10."
    )
}

/// Spawn a background task that refreshes the typing indicator every 8 seconds.
/// Returns a JoinHandle that should be aborted when the API call completes.
fn keep_typing(
    http: Arc<serenity::http::Http>,
    channel_id: ChannelId,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(8)).await;
            let _ = channel_id.broadcast_typing(&http).await;
        }
    })
}

impl Bot {
    /// A stable identity for whoever wrote a message (IRC users share their
    /// gateway bot's Discord ID, so they are told apart by name).
    fn speaker_key(&self, msg: &Message) -> String {
        let gateway = if msg.author.bot {
            display_name::extract_gateway_username(msg)
        } else {
            None
        };
        conversation::speaker_key(gateway.as_deref(), msg.author.id.get())
    }

    /// Is this message addressed to the bot without using its name: a Discord
    /// reply to one of its own messages, or an obvious answer to what it just
    /// said? Errs toward "no": see conversation.rs for the rules.
    async fn is_continuing_conversation(&self, ctx: &Context, msg: &Message) -> bool {
        if !self.conversation_followups {
            return false;
        }

        // A Discord reply to one of our own messages is addressed to us.
        if let Some(replied_to) = &msg.referenced_message {
            if replied_to.author.id == self.get_bot_user_id(ctx).await {
                info!("Bot addressed: Discord reply to one of its own messages");
                return true;
            }
        }

        if let Some(known) = self.conversations.verdict(msg.id) {
            return known;
        }
        if !self.conversations.is_candidate(msg.id) || !conversation::worth_judging(&msg.content) {
            return false;
        }
        let (Some(gemini_client), Some(db)) = (&self.gemini_client, &self.message_db) else {
            return false;
        };

        let mut lines: Vec<conversation::ContextLine> =
            db_utils::get_recent_messages_with_reply_context(
                db.clone(),
                10,
                Some(msg.channel_id.to_string().as_str()),
            )
            .await
            .unwrap_or_default()
            .into_iter()
            .rev() // oldest first
            .map(|(author, display_name, _pronouns, text, _reply)| {
                let is_bot = media_utils::is_bot_author(&author, &self.bot_name)
                    || media_utils::is_bot_author(&display_name, &self.bot_name);
                conversation::ContextLine {
                    speaker: display_name,
                    is_bot,
                    text,
                }
            })
            .collect();
        // The newest row is the message being judged; it is passed separately.
        if lines
            .last()
            .is_some_and(|l| !l.is_bot && l.text.starts_with(msg.content.trim()))
        {
            lines.pop();
        }
        let lines = conversation::trim_context(lines, 6);
        if !lines.iter().any(|l| l.is_bot) {
            return false; // nothing of ours to be replying to
        }

        let speaker = clean_display_name(&get_best_display_name(ctx, msg).await);
        let verdict = conversation::judge_followup(
            gemini_client,
            &self.bot_name,
            &speaker,
            &lines,
            msg.content.trim(),
        )
        .await;
        self.conversations.record_verdict(msg.id, verdict);
        verdict
    }

    // Function to check if the bot is being addressed
    fn is_bot_addressed(&self, content: &str) -> bool {
        let bot_name = &self.bot_name.to_lowercase();
        let content_lower = content.to_lowercase();

        // Direct mention at the start - the message must start with the bot's name
        // followed by a space, punctuation, or end of string
        if content_lower.starts_with(bot_name) {
            // Check what comes after the bot name
            let remainder = &content_lower[bot_name.len()..];
            if remainder.is_empty()
                || remainder.starts_with(' ')
                || remainder.starts_with('?')
                || remainder.starts_with('!')
                || remainder.starts_with(',')
                || remainder.starts_with(':')
            {
                info!("Bot addressed: name at beginning of message");
                return true;
            }
        }

        // Common address patterns - these are explicit ways to address the bot
        let address_patterns = [
            format!("hey {bot_name}"),
            format!("hi {bot_name}"),
            format!("hello {bot_name}"),
            format!("ok {bot_name}"),
            format!("hey, {bot_name}"),
            format!("hi, {bot_name}"),
            format!("hello, {bot_name}"),
            format!("ok, {bot_name}"),
            format!("{bot_name}, "), // When name is used with a comma
            format!("@{bot_name}"),  // Informal mention
            format!("excuse me, {bot_name}"),
            format!("by the way, {bot_name}"),
            format!("btw, {bot_name}"),
        ];

        for pattern in &address_patterns {
            if content_lower.contains(pattern) {
                info!("Bot addressed: matched pattern '{}'", pattern);
                return true;
            }
        }

        // We don't have direct access to the bot's ID here, so we'll rely on other methods
        // to detect mentions. The actual mention detection happens in the message handler
        // where we check if the bot is mentioned in the message.

        // Use regex with word boundaries to avoid false positives
        if self.address_patterns.name_boundary.is_match(&content_lower) {
            // Check for negative patterns first
            for re in &self.address_patterns.negative {
                if re.is_match(&content_lower) {
                    info!(
                        "Bot NOT addressed: matched negative pattern '{}'",
                        re.as_str()
                    );
                    return false;
                }
            }

            // Check for positive patterns
            for re in &self.address_patterns.positive {
                if re.is_match(&content_lower) {
                    info!("Bot addressed: matched positive pattern '{}'", re.as_str());
                    return true;
                }
            }

            // If the bot name is at the beginning or end of the message, it's likely being addressed
            if content_lower.trim().starts_with(bot_name)
                || content_lower.trim().ends_with(bot_name)
            {
                info!("Bot addressed: name at beginning or end of trimmed message");
                return true;
            }

            // Bot name found but not clearly addressed
            info!("Bot name found as standalone word, but not clearly addressed");
            return false;
        }

        false
    }

    // Helper function to check if the bot should respond in a quiet channel
    async fn should_respond_in_quiet_channel(&self, ctx: &Context, msg: &Message) -> bool {
        // Get the channel name and ID
        let (channel_name, channel_id) = match msg.channel_id.to_channel(&ctx.http).await {
            Ok(channel) => match channel.guild() {
                Some(guild_channel) => (guild_channel.name.clone(), msg.channel_id.to_string()),
                None => return true, // DM or other non-guild channel, allow response
            },
            Err(_) => return true, // If we can't get the channel, allow response
        };

        // Check if this channel is in the quiet channels list (by name or ID)
        if !self.quiet_channels.contains(&channel_name)
            && !self.quiet_channels.contains(&channel_id)
        {
            return true; // Not a quiet channel, respond normally
        }

        // This is a quiet channel, only respond if directly addressed
        let bot_name_lower = self.bot_name.to_lowercase();
        let content_lower = msg.content.to_lowercase();

        // Check for direct mention
        let current_user_id = self.get_bot_user_id(ctx).await;

        if msg.mentions.iter().any(|user| user.id == current_user_id) {
            return true;
        }

        // Check for message starting with bot name
        if content_lower.starts_with(&bot_name_lower) {
            return true;
        }

        // Check for commands (messages starting with !)
        if msg.content.starts_with('!') {
            return true;
        }

        // Answering something the bot just said counts as addressing it
        if self.is_continuing_conversation(ctx, msg).await {
            return true;
        }

        // Not directly addressed in a quiet channel
        false
    }

    // Process a message
    async fn process_message(&self, ctx: &Context, msg: &Message) -> Result<()> {
        // Prevent duplicate processing of the same message
        {
            let mut processed = self.processed_messages.write().await;
            if processed.contains(&msg.id) {
                return Ok(());
            }
            processed.push_back(msg.id);
            // Keep only last 1000 message IDs
            while processed.len() > 1000 {
                processed.pop_front();
            }
        }

        // Check if we should respond in quiet channels
        if !self.should_respond_in_quiet_channel(ctx, msg).await {
            // In a quiet channel and not directly addressed - skip all processing except random interjections
            return Ok(());
        }

        // Note: Message is already stored in the database in the message() event handler
        // No need to store it again here

        // Update the in-memory message history
        let data = ctx.data.read().await;
        if let Some(message_history) = data.get::<MessageHistoryKey>() {
            let mut history = message_history.write().await;
            if history.len() >= self.message_history_limit {
                history.pop_front();
            }
            history.push_back(msg.clone());
        }

        // IMPORTANT: Process all explicit triggers first, before any random interjections

        // Check for commands (messages starting with !)
        if msg.content.starts_with('!') {
            let parts: Vec<&str> = msg.content[1..].split_whitespace().collect();
            if !parts.is_empty() {
                let command = parts[0].to_lowercase();
                let args = if parts.len() > 1 { &parts[1..] } else { &[] };

                match command.as_str() {
                    "hello" => {
                        if let Err(e) = msg.reply(&ctx.http, "world!").await {
                            error!("Error sending hello response: {:?}", e);
                        }
                    }
                    "trump" => {
                        let insult = self.trump_insult_generator.generate_insult();
                        if let Err(e) = msg.reply(&ctx.http, insult).await {
                            error!("Error sending Trump insult: {:?}", e);
                        }
                    }
                    "bandname" => {
                        if !args.is_empty() {
                            let band_name = args.join(" ");
                            let genre = self.band_genre_generator.generate_genre(&band_name);
                            if let Err(e) = msg.reply(&ctx.http, genre).await {
                                error!("Error sending band genre: {:?}", e);
                            }
                        } else if let Err(e) =
                            msg.reply(&ctx.http, "Please provide a band name.").await
                        {
                            error!("Error sending usage message: {:?}", e);
                        }
                    }
                    "imagine" if !self.imagine_channels.is_empty() => {
                        if !args.is_empty() {
                            let prompt = args.join(" ");
                            if let Err(e) = handle_imagine_command(
                                ctx,
                                msg,
                                &prompt,
                                &self.imagine_channels,
                                self.pollinations_api_key.as_deref(),
                                self.together_api_key.as_deref(),
                                self.cloudflare_account_id.as_deref(),
                                self.cloudflare_api_token.as_deref(),
                                &self.image_rate_limiter,
                                &self.http_client,
                            )
                            .await
                            {
                                error!("Error handling imagine command: {:?}", e);
                            }
                        } else if let Err(e) = msg
                            .reply(
                                &ctx.http,
                                "Please provide a description of what you want me to show you.",
                            )
                            .await
                        {
                            error!("Error sending usage message: {:?}", e);
                        }
                    }
                    "interpret" => {
                        let bot_id = self.get_bot_user_id(ctx).await.to_string();
                        if let Err(e) = interpret::handle(
                            &ctx.http,
                            msg,
                            masterlist::args_text(&msg.content),
                            self.gemini_client.as_ref(),
                            self.message_db.as_ref(),
                            bot_id,
                            &self.bot_name,
                        )
                        .await
                        {
                            error!("Error handling interpret command: {:?}", e);
                        }
                    }
                    "alive" | "dead" => {
                        if !args.is_empty() {
                            let celebrity_name = args.join(" ");
                            if let Err(e) =
                                handle_aliveordead_command(&ctx.http, msg, &celebrity_name).await
                            {
                                error!("Error handling alive command: {:?}", e);
                                if let Err(e) = msg
                                    .reply(&ctx.http, "Error checking celebrity status")
                                    .await
                                {
                                    error!("Error sending error message: {:?}", e);
                                }
                            }
                        } else if let Err(e) = msg
                            .reply(&ctx.http, "Please provide a celebrity name.")
                            .await
                        {
                            error!("Error sending usage message: {:?}", e);
                        }
                    }
                    "help" => {
                        let help_text = if args
                            .first()
                            .is_some_and(|t| masterlist::is_quotes_help_topic(t))
                        {
                            Some(masterlist::QUOTES_HELP)
                        } else {
                            self.commands.get("help").map(|s| s.as_str())
                        };
                        if let Some(help_text) = help_text {
                            if let Err(e) = msg.reply(&ctx.http, help_text).await {
                                error!("Error sending help message: {:?}", e);
                            }
                        }
                    }
                    "info" => {
                        if let Err(e) = self.handle_info_command(ctx, msg).await {
                            error!("Error handling info command: {:?}", e);
                        }
                    }
                    "slogan" => {
                        if args.contains(&"-add") {
                            if let Err(e) = self.handle_slogan_add_command(&ctx.http, msg).await {
                                error!("Error handling slogan -add command: {:?}", e);
                                if let Err(e) = msg
                                    .channel_id
                                    .say(&ctx.http, "Error adding slogan to database")
                                    .await
                                {
                                    error!("Error sending error message: {:?}", e);
                                }
                            }
                        } else {
                            let search_term = if !args.is_empty() {
                                Some(args.join(" "))
                            } else {
                                None
                            };
                            if let Err(e) = self
                                .handle_slogan_command(&ctx.http, msg, search_term)
                                .await
                            {
                                error!("Error handling slogan command: {:?}", e);
                                if let Err(e) = msg
                                    .channel_id
                                    .say(&ctx.http, "Error accessing slogan database")
                                    .await
                                {
                                    error!("Error sending error message: {:?}", e);
                                }
                            }
                        }
                    }
                    "shows" | "episodes" => {
                        let tokens = Self::tokenize_quote_args(masterlist::args_text(&msg.content));
                        let parsed = if command == "shows" {
                            masterlist::parse_shows(&tokens)
                        } else {
                            masterlist::parse_episodes(&tokens)
                        };
                        if let Err(e) =
                            masterlist::handle(&self.db_manager, &ctx.http, msg, parsed).await
                        {
                            error!("Error handling {} command: {:?}", command, e);
                        }
                    }
                    "quote" => {
                        if quote_edit::mentions_action(args) {
                            let tokens =
                                Self::tokenize_quote_args(masterlist::args_text(&msg.content));
                            let command = quote_edit::parse_edit_command(&tokens);
                            let editor = quote_edit::Editor {
                                id: msg.author.id.to_string(),
                                name: get_best_display_name(ctx, msg).await,
                            };
                            if let Err(e) = quote_edit::handle(
                                &self.db_manager,
                                self.message_db.clone(),
                                &ctx.http,
                                msg,
                                Some(editor),
                                command,
                            )
                            .await
                            {
                                error!("Error handling quote edit command: {:?}", e);
                                if let Err(e) = msg
                                    .channel_id
                                    .say(&ctx.http, "Error editing the quote")
                                    .await
                                {
                                    error!("Error sending error message: {:?}", e);
                                }
                            }
                        } else if args.contains(&"-dud") {
                            let username_index =
                                args.iter().position(|&r| r == "-dud").unwrap() + 1;
                            let username = if username_index < args.len() {
                                Some(args[username_index].to_string())
                            } else {
                                None
                            };
                            if let Err(e) = self
                                .handle_quote_dud_command(&ctx.http, msg, username)
                                .await
                            {
                                error!("Error handling quote -dud command: {:?}", e);
                                if let Err(e) = msg
                                    .channel_id
                                    .say(&ctx.http, "Error retrieving user quotes")
                                    .await
                                {
                                    error!("Error sending error message: {:?}", e);
                                }
                            }
                        } else if args.contains(&"-add") {
                            if let Err(e) = self.handle_quote_add_command(&ctx.http, msg).await {
                                error!("Error handling quote -add command: {:?}", e);
                                if let Err(e) = msg
                                    .channel_id
                                    .say(&ctx.http, "Error adding quote to database")
                                    .await
                                {
                                    error!("Error sending error message: {:?}", e);
                                }
                            }
                        } else {
                            let args_vec: Vec<&str> = args.to_vec();
                            if let Err(e) =
                                self.handle_quote_command(&ctx.http, msg, args_vec).await
                            {
                                error!("Error handling quote command: {:?}", e);
                                if let Err(e) = msg
                                    .channel_id
                                    .say(&ctx.http, "Error accessing quote database")
                                    .await
                                {
                                    error!("Error sending error message: {:?}", e);
                                }
                            }
                        }
                    }
                    "fightcrime" => match self.generate_crime_fighting_duo(ctx, msg).await {
                        Ok(duo) => {
                            if let Err(e) = msg.channel_id.say(&ctx.http, duo).await {
                                error!("Error sending crime fighting duo: {:?}", e);
                            }
                        }
                        Err(e) => {
                            error!("Error handling fightcrime command: {:?}", e);
                            if let Err(e) = msg
                                .channel_id
                                .say(&ctx.http, "Error generating crime fighting duo")
                                .await
                            {
                                error!("Error sending error message: {:?}", e);
                            }
                        }
                    },
                    "buzz" => {
                        if let Err(e) = handle_buzz_command(&ctx.http, msg).await {
                            error!("Error handling buzz command: {:?}", e);
                            if let Err(e) = msg
                                .channel_id
                                .say(&ctx.http, "Error generating buzzword")
                                .await
                            {
                                error!("Error sending error message: {:?}", e);
                            }
                        }
                    }
                    "lastseen" | "seen" => {
                        let (name, user_id) = if !args.is_empty() {
                            let raw = args.join(" ");
                            if raw.starts_with("<@") && raw.ends_with('>') {
                                let id_str = raw
                                    .trim_start_matches("<@")
                                    .trim_start_matches('!')
                                    .trim_end_matches('>');
                                if let Ok(uid) = id_str.parse::<u64>() {
                                    (String::new(), Some(uid.to_string()))
                                } else {
                                    (raw, None)
                                }
                            } else {
                                (raw.trim_start_matches('@').to_string(), None)
                            }
                        } else {
                            (String::new(), None)
                        };

                        let search_name = if let Some(ref uid) = user_id {
                            uid.clone()
                        } else {
                            name.clone()
                        };

                        if let Err(e) = handle_lastseen_command(
                            &ctx.http,
                            msg,
                            &search_name,
                            user_id.as_deref(),
                            &self.message_db,
                        )
                        .await
                        {
                            error!("Error handling lastseen command: {:?}", e);
                            if let Err(e) = msg
                                .channel_id
                                .say(&ctx.http, "Error searching message history")
                                .await
                            {
                                error!("Error sending error message: {:?}", e);
                            }
                        }
                    }
                    "frinkiac" => {
                        let search_term = if !args.is_empty() {
                            Some(args.join(" "))
                        } else {
                            None
                        };
                        if let Err(e) = handle_frinkiac_command(
                            &ctx.http,
                            msg,
                            search_term,
                            &self.frinkiac_client,
                            self.gemini_client.as_ref(),
                        )
                        .await
                        {
                            error!("Error handling frinkiac command: {:?}", e);
                            if let Err(e) = msg
                                .channel_id
                                .say(&ctx.http, "Error searching Frinkiac")
                                .await
                            {
                                error!("Error sending error message: {:?}", e);
                            }
                        }
                    }
                    "morbotron" => {
                        let search_term = if !args.is_empty() {
                            Some(args.join(" "))
                        } else {
                            None
                        };
                        if let Err(e) = handle_morbotron_command(
                            &ctx.http,
                            msg,
                            search_term,
                            &self.morbotron_client,
                            self.gemini_client.as_ref(),
                        )
                        .await
                        {
                            error!("Error handling morbotron command: {:?}", e);
                            if let Err(e) = msg
                                .channel_id
                                .say(&ctx.http, "Error searching Morbotron")
                                .await
                            {
                                error!("Error sending error message: {:?}", e);
                            }
                        }
                    }
                    _ => {
                        // Check static commands HashMap, then fall back to AI
                        if let Some(response) = self.commands.get(&command) {
                            if let Err(e) = msg.channel_id.say(&ctx.http, response).await {
                                error!("Error sending command response: {:?}", e);
                            }
                        } else if let Some(gemini_client) = &self.gemini_client {
                            if let Err(e) =
                                handle_unknown_command(&ctx.http, msg, &command, gemini_client, ctx)
                                    .await
                            {
                                error!("Error handling unknown command: {:?}", e);
                            }
                        }
                    }
                }
            }
            return Ok(());
        }

        // Check for DuckDuckGo search (messages starting with "search" or "google")
        if self.duckduckgo_search_enabled
            && msg.content.to_lowercase().starts_with("search ")
            && msg.content.len() > 7
        {
            let query = &msg.content[7..];

            if let Some(search_client) = &self.search_client {
                if let Err(e) = msg
                    .channel_id
                    .say(&ctx.http, format!("Searching for: {query}"))
                    .await
                {
                    error!("Error sending search confirmation: {:?}", e);
                }

                // Perform the search
                match search_client.search(query).await {
                    Ok(Some(result)) => {
                        // Clean up the title by removing extra whitespace
                        let title = result.title.trim().replace("\n", " ").replace("  ", " ");

                        // Format and send the result
                        let response = format!("**{}**\n{}\n{}", title, result.url, result.snippet);
                        if let Err(e) = msg.channel_id.say(&ctx.http, response).await {
                            error!("Error sending search result: {:?}", e);
                        }
                    }
                    Ok(None) => {
                        if let Err(e) = msg
                            .channel_id
                            .say(&ctx.http, "No search results found.")
                            .await
                        {
                            error!("Error sending no results message: {:?}", e);
                        }
                    }
                    Err(e) => {
                        error!("Error performing search: {:?}", e);
                        if let Err(e) = msg
                            .channel_id
                            .say(&ctx.http, "Error performing search.")
                            .await
                        {
                            error!("Error sending error message: {:?}", e);
                        }
                    }
                }
            } else if let Err(e) = msg
                .channel_id
                .say(&ctx.http, "Search is not configured.")
                .await
            {
                error!("Error sending search error: {:?}", e);
            }
            return Ok(());
        }

        // Check if the bot is being addressed, by name or by answering it
        if self.is_bot_addressed(&msg.content) || self.is_continuing_conversation(ctx, msg).await {
            self.conversations.note_addressed(
                msg.channel_id,
                &self.speaker_key(msg),
                Instant::now(),
            );
            // Use the full message content including the bot's name
            let content = msg.content.trim().to_string();
            let content_lower = content.to_lowercase();

            // Check if the message contains "who fights crime" when the bot is addressed
            if content_lower.contains("who fights crime") {
                info!("Bot addressed with 'who fights crime' question");
                match self.generate_crime_fighting_duo(ctx, msg).await {
                    Ok(duo) => {
                        if let Err(e) = msg.channel_id.say(&ctx.http, duo).await {
                            error!("Error sending crime fighting duo: {:?}", e);
                        }
                        return Ok(());
                    }
                    Err(e) => {
                        error!("Error generating crime fighting duo: {:?}", e);
                        // Continue with normal response if crime fighting duo generation fails
                    }
                }
            }

            if !content.is_empty() {
                if let Some(gemini_client) = &self.gemini_client {
                    // Get and clean the display name
                    let display_name = get_best_display_name(ctx, msg).await;
                    let clean_display_name = clean_display_name(&display_name);

                    // Extract pronouns from the same display name
                    let user_pronouns = crate::display_name::extract_pronouns(&display_name);

                    // Start typing indicator before making API call
                    if let Err(e) = msg.channel_id.broadcast_typing(&ctx.http).await {
                        error!("Failed to send typing indicator: {:?}", e);
                    }

                    // Get recent messages for context
                    let context_messages = if let Some(db) = &self.message_db {
                        // Get the last self.gemini_context_messages messages from the database
                        match db_utils::get_recent_messages_with_reply_context(
                            db.clone(),
                            self.gemini_context_messages,
                            Some(msg.channel_id.to_string().as_str()),
                        )
                        .await
                        {
                            Ok(messages) => messages,
                            Err(e) => {
                                error!("Error retrieving recent messages: {:?}", e);
                                Vec::new()
                            }
                        }
                    } else {
                        Vec::new()
                    };

                    // Convert to the format expected by generate_response_with_context_and_pronouns
                    let context_for_api: Vec<(String, String, Option<String>, String)> =
                        context_messages
                            .iter()
                            .map(
                                |(author, display_name, pronouns, content, _reply_context)| {
                                    (
                                        author.clone(),
                                        display_name.clone(),
                                        pronouns.clone(),
                                        content.clone(),
                                    )
                                },
                            )
                            .collect();

                    // Extract media (images/video) from the message and any replied-to message
                    let media_items =
                        media_utils::extract_media_from_message(&self.http_client, msg).await;
                    let youtube_urls = media_utils::extract_youtube_urls(&content);
                    let has_media = !media_items.is_empty() || !youtube_urls.is_empty();

                    // Append GIF instruction if Giphy is configured
                    let gif_suffix = if self.giphy_client.is_some() {
                        giphy::GIF_INSTRUCTION
                    } else {
                        ""
                    };

                    // Unselected response options, used if the selected one is a GIF
                    // request with no good match.
                    let mut alternatives: Vec<String> = Vec::new();
                    let typing_task = keep_typing(ctx.http.clone(), msg.channel_id);
                    // Use multimodal path if media is present, otherwise standard text path
                    let response_result = if has_media {
                        info!(
                            "Using multimodal path: {} media items, {} YouTube URLs",
                            media_items.len(),
                            youtube_urls.len()
                        );
                        let prompt = format!(
                            "{}{}",
                            gemini_client.prompt_templates().format_general_response(
                                &content,
                                &clean_display_name,
                                "",
                            ),
                            gif_suffix
                        );
                        gemini_client
                            .generate_content_with_media(&prompt, &media_items, &youtube_urls)
                            .await
                            .map(|r| {
                                // Escape markdown in any echoed names (multimodal path
                                // bypasses the text path's name escaping).
                                let mut names = vec![clean_display_name.clone()];
                                names.extend(context_for_api.iter().map(|(a, d, _, _)| {
                                    if d.is_empty() {
                                        a.clone()
                                    } else {
                                        d.clone()
                                    }
                                }));
                                Some(display_name::escape_names_in_text(&r, &names))
                            })
                    } else {
                        let content_with_gif = format!("{}{}", content, gif_suffix);
                        gemini_client
                            .generate_best_response_with_alternatives(
                                &content_with_gif,
                                &clean_display_name,
                                &context_for_api,
                                user_pronouns.as_deref(),
                                true, // Always respond when directly addressed by name
                            )
                            .await
                            .map(|choice| {
                                choice.map(|c| {
                                    alternatives = c.alternatives;
                                    c.selected
                                })
                            })
                    };

                    typing_task.abort();
                    match response_result {
                        Ok(Some(response)) => {
                            // The model may have asked for a GIF; work down the fallback
                            // ladder (other GIF options, text, relaxed matching) and send it.
                            let response = match &self.giphy_client {
                                Some(giphy_client) => match self
                                    .deliver_gif_reply(
                                        ctx,
                                        msg,
                                        giphy_client,
                                        response,
                                        &alternatives,
                                    )
                                    .await
                                {
                                    Some(text) => text,
                                    None => return Ok(()),
                                },
                                None => response,
                            };

                            // Apply realistic typing delay based on response length
                            apply_realistic_delay(&response, ctx, msg.channel_id).await;

                            // Create a message reference for replying
                            let message_reference = MessageReference::from(msg);
                            let create_message = CreateMessage::new()
                                .content(response.clone())
                                .reference_message(message_reference);

                            if let Err(e) =
                                msg.channel_id.send_message(&ctx.http, create_message).await
                            {
                                error!("Error sending Gemini response as reply: {:?}", e);
                                // Fallback to regular message if reply fails
                                if let Err(e) = msg.channel_id.say(&ctx.http, response).await {
                                    error!("Error sending fallback Gemini response: {:?}", e);
                                }
                            }
                        }
                        Ok(None) => {
                            // No response generated (all were "pass")
                            return Ok(());
                        }
                        Err(e) => {
                            error!("Error calling Gemini API: {:?}", e);

                            let error_string = e.to_string();

                            // Don't show silent errors to users
                            if error_string.contains("SILENT_ERROR") {
                                return Ok(());
                            }

                            // Show a friendly message without raw error details
                            let user_message = if error_string.contains("BILLING_ERROR") {
                                "The Gemini API quota or billing limit has been reached. I'll be back once the limit resets!".to_string()
                            } else {
                                "I'm having trouble thinking right now. Try again in a bit!"
                                    .to_string()
                            };

                            // Create a message reference for replying
                            let message_reference = MessageReference::from(msg);
                            let create_message = CreateMessage::new()
                                .content(&user_message)
                                .reference_message(message_reference);

                            if let Err(e) =
                                msg.channel_id.send_message(&ctx.http, create_message).await
                            {
                                error!("Error sending error message as reply: {:?}", e);
                                // Fallback to regular message if reply fails
                                if let Err(e) = msg.channel_id.say(&ctx.http, &user_message).await {
                                    error!("Error sending fallback error message: {:?}", e);
                                }
                            }
                        }
                    }
                } else {
                    // No Gemini API configured, use a simple response
                    if let Err(e) = msg
                        .reply(
                            &ctx.http,
                            "Sorry, I'm not configured to respond to messages yet.",
                        )
                        .await
                    {
                        error!("Error sending simple response: {:?}", e);
                    }
                }
                return Ok(());
            }
        }

        // Now process random interjections only if no explicit triggers were matched

        // Update recent speakers list
        {
            let data = ctx.data.read().await;
            if let Some(recent_speakers) = data.get::<RecentSpeakersKey>() {
                let mut speakers = recent_speakers.write().await;
                let username = msg.author.name.clone();
                let display_name = get_best_display_name(ctx, msg).await;
                let display_name = display_name::clean_display_name(&display_name);

                if let Some(pos) = speakers.iter().position(|(name, _)| name == &username) {
                    speakers.remove(pos);
                }

                if speakers.len() >= 5 {
                    speakers.pop_front();
                }
                speakers.push_back((username, display_name));

                if tracing::level_enabled!(tracing::Level::DEBUG) {
                    let speakers_list: Vec<String> = speakers
                        .iter()
                        .map(|(_, display)| display.clone())
                        .collect();
                    debug!("Current speakers list: {:?}", speakers_list);
                }
            }
        }

        // Get the current user (bot) ID
        let current_user_id = self.get_bot_user_id(ctx).await;

        // Don't trigger interjections on bot commands - they're already handled
        if msg.content.starts_with('!') {
            return Ok(());
        }

        // Get the probability multiplier based on channel inactivity
        let silence_multiplier = self
            .fill_silence_manager
            .get_probability_multiplier(msg.channel_id, current_user_id)
            .await;

        // Recency dampener: reduce interjection probability based on how recently
        // the last one fired. Ramps from 0% at t=0 to 100% at t=10 minutes.
        let recency_multiplier = {
            let last = self.last_interjection_time.read().await;
            match *last {
                Some(t) => {
                    let elapsed_secs = t.elapsed().as_secs_f64();
                    (elapsed_secs / 600.0).min(1.0) // linear ramp over 10 minutes
                }
                None => 1.0, // no previous interjection
            }
        };

        // MST3K Quote interjection
        let adjusted_mst3k_probability =
            self.interjection_mst3k_probability * silence_multiplier * recency_multiplier;
        if rand::rng().random_bool(adjusted_mst3k_probability) {
            let probability_percent = self.interjection_mst3k_probability * 100.0;
            let adjusted_percent = adjusted_mst3k_probability * 100.0;
            let odds = if self.interjection_mst3k_probability > 0.0 {
                format!("1 in {:.0}", 1.0 / self.interjection_mst3k_probability)
            } else {
                "disabled".to_string()
            };

            info!("Triggered MST3K quote interjection (base: {:.2}% chance, adjusted: {:.2}%, silence multiplier: {:.2}x, {})",
                  probability_percent, adjusted_percent, silence_multiplier, odds);

            // Try to get a quote from the database
            if self.db_manager.is_configured() {
                if let Some(pool) = &self.db_manager.pool {
                    // Process an MST3K quote
                    match mst3k_quotes::process_mst3k_quote(pool).await {
                        Some(quote) => {
                            // Send the quote
                            if let Err(e) = msg.channel_id.say(&ctx.http, &quote).await {
                                error!("Error sending MST3K quote: {:?}", e);
                                // Silently fail - no fallback
                            } else {
                                info!("MST3K quote interjection sent: {}", quote);
                                self.mark_interjection_sent().await;
                            }
                        }
                        None => {
                            // Silently fail - no fallback
                            error!("Failed to process MST3K quote");
                        }
                    }
                } else {
                    // Silently fail - no fallback
                    error!("Database pool is None for MST3K quotes");
                }
            } else {
                // Silently fail - no fallback
                error!("Database not configured for MST3K quotes");
            }
        }
        // Pondering interjection
        let adjusted_pondering_probability =
            self.interjection_pondering_probability * silence_multiplier * recency_multiplier;
        if rand::rng().random_bool(adjusted_pondering_probability) {
            let probability_percent = self.interjection_pondering_probability * 100.0;
            let adjusted_percent = adjusted_pondering_probability * 100.0;
            let odds = if self.interjection_pondering_probability > 0.0 {
                format!("1 in {:.0}", 1.0 / self.interjection_pondering_probability)
            } else {
                "disabled".to_string()
            };

            info!("Triggered pondering interjection (base: {:.2}% chance, adjusted: {:.2}%, silence multiplier: {:.2}x, {})",
                  probability_percent, adjusted_percent, silence_multiplier, odds);

            // Use Gemini API for pondering if available
            if let Some(gemini_client) = &self.gemini_client {
                // Get recent messages for context
                let recent_messages = if let Some(db) = &self.message_db {
                    match db_utils::get_recent_messages_with_reply_context(
                        db.clone(),
                        5, // Get last 5 messages for context
                        Some(&msg.channel_id.to_string()),
                    )
                    .await
                    {
                        Ok(messages) => messages,
                        Err(e) => {
                            error!(
                                "Error retrieving recent messages for pondering interjection: {:?}",
                                e
                            );
                            Vec::new()
                        }
                    }
                } else {
                    Vec::new()
                };

                // Names to escape in whatever the model writes back.
                let context_names = display_name::names_of(
                    recent_messages
                        .iter()
                        .map(|(author, display, ..)| (author.as_str(), display.as_str())),
                );

                // Format messages for context
                let context = if !recent_messages.is_empty() {
                    let mut formatted_messages = Vec::new();
                    for (_, _, _, content, _) in recent_messages {
                        // Skip empty messages
                        if content.trim().is_empty() {
                            continue;
                        }

                        // Format the message (simplified since we don't have author info)
                        formatted_messages.push(format!("Message: {content}"));
                    }

                    formatted_messages.join("\n")
                } else {
                    info!(
                        "No context available for pondering interjection in channel_id: {}",
                        msg.channel_id
                    );
                    "".to_string()
                };

                // Create a pondering-specific prompt
                let personality = gemini_client.prompt_templates().personality();
                let pondering_prompt = format!(
                    r#"You are {}, a Discord bot. {}

Based on the conversation context, generate a very brief thoughtful comment or question.

{}

Requirements:
- Be extremely brief (maximum 1 short sentence)
- Sound natural and conversational
- Don't use phrases like "I wonder" or "I was thinking"
- Don't introduce yourself or explain your reasoning
- If you have nothing valuable to add, just respond with ONLY the word "pass" - nothing else

Example good responses:
"That's an interesting perspective."
"Hmm, never thought of it that way."
"Fascinating approach to the problem."

Example bad responses:
"I was just thinking about how interesting that is."
"I wonder if there's more to consider about this topic."
"As someone interested in this conversation, I find that fascinating."

Keep it extremely brief and natural, as if you're just briefly pondering the conversation."#,
                    self.bot_name, personality, context
                );

                // Call multi-response generator if available, otherwise fall back to single response
                let response_result = if let Some(multi_gen) = &self.multi_response_generator {
                    multi_gen.generate_best_response(&pondering_prompt).await
                } else {
                    // Fallback to single response
                    match gemini_client.generate_content(&pondering_prompt).await {
                        Ok(response) => {
                            let response = response.trim();
                            if response.to_lowercase().starts_with("pass") {
                                Ok(None)
                            } else {
                                Ok(Some(response.to_string()))
                            }
                        }
                        Err(e) => Err(e),
                    }
                };

                match response_result {
                    Ok(Some(response)) => {
                        // Check if the response contains parts of the prompt (API error)
                        if response.contains("You are")
                            || response.contains("Requirements:")
                            || response.contains("Example good responses:")
                        {
                            error!("Pondering interjection error: API returned the prompt instead of a response");
                            // Log the issue but don't send any message to the channel
                            error!("Suppressing fallback pondering message as configured");
                            return Ok(());
                        }

                        // Check if the response is a GIF request
                        if let Some(giphy_client) = &self.giphy_client {
                            if let Some(gif_url) = giphy_client.try_resolve_gif(&response).await {
                                if let Err(e) = msg.channel_id.say(&ctx.http, &gif_url).await {
                                    error!("Error sending GIF pondering interjection: {:?}", e);
                                }
                                return Ok(());
                            }
                            if let Some((text, gif_url)) =
                                giphy_client.try_resolve_embedded_gif(&response).await
                            {
                                let text =
                                    display_name::escape_names_in_text(&text, &context_names);
                                if !text.is_empty() {
                                    apply_realistic_delay(&text, ctx, msg.channel_id).await;
                                    if let Err(e) = msg.channel_id.say(&ctx.http, &text).await {
                                        error!("Error sending text before GIF: {:?}", e);
                                    }
                                }
                                if let Err(e) = msg.channel_id.say(&ctx.http, &gif_url).await {
                                    error!("Error sending GIF pondering interjection: {:?}", e);
                                }
                                return Ok(());
                            }

                            // GIF directive but resolution failed entirely;
                            // suppress rather than post the raw "GIF:" marker.
                            if giphy::is_gif_directive(&response) {
                                info!("GIF directive did not resolve; suppressing raw marker");
                                return Ok(());
                            }
                        }

                        // The model may echo a name; make sure Discord renders it literally.
                        let response =
                            display_name::escape_names_in_text(&response, &context_names);

                        // Start typing indicator
                        if let Err(e) = msg.channel_id.broadcast_typing(&ctx.http).await {
                            error!(
                                "Failed to send typing indicator for pondering interjection: {:?}",
                                e
                            );
                        }

                        // Calculate a realistic typing delay (0.2 seconds per word, min 1s, max 3s)
                        let word_count = response.split_whitespace().count();
                        let typing_delay = (word_count as u64 * 200).clamp(1000, 3000);
                        tokio::time::sleep(Duration::from_millis(typing_delay)).await;

                        // Send the response
                        let response_text = response.clone(); // Clone for logging
                        if let Err(e) = msg.channel_id.say(&ctx.http, response).await {
                            error!("Error sending pondering interjection: {:?}", e);
                        } else {
                            info!("Pondering interjection sent: {}", response_text);
                        }
                        self.mark_interjection_sent().await;
                    }
                    Ok(None) => {
                        info!(
                            "Pondering interjection evaluation: decided to PASS - no response sent"
                        );
                        return Ok(());
                    }
                    Err(e) => {
                        error!("Pondering interjection error: {:?}", e);
                        // Log the issue but don't send any message to the channel
                        error!("Suppressing fallback pondering message as configured");
                    }
                }
            } else {
                // If Gemini API is not configured, just log and don't send anything
                error!("Pondering interjection not available (Gemini API not configured) - no response sent");
                return Ok(());
            }
        }

        // AI interjection
        let adjusted_ai_probability =
            self.interjection_ai_probability * silence_multiplier * recency_multiplier;
        if rand::rng().random_bool(adjusted_ai_probability) {
            let probability_percent = self.interjection_ai_probability * 100.0;
            let adjusted_percent = adjusted_ai_probability * 100.0;
            let odds = if self.interjection_ai_probability > 0.0 {
                format!("1 in {:.0}", 1.0 / self.interjection_ai_probability)
            } else {
                "disabled".to_string()
            };

            info!("Triggered AI interjection (base: {:.2}% chance, adjusted: {:.2}%, silence multiplier: {:.2}x, {})",
                  probability_percent, adjusted_percent, silence_multiplier, odds);

            if let Some(gemini_client) = &self.gemini_client {
                if let Some(interjection_prompt) = &self.gemini_interjection_prompt {
                    info!("Processing AI interjection");

                    // We'll start typing indicator only after we decide to send a message

                    // Get recent messages for context - use more messages for better context
                    let context_messages = if let Some(db) = &self.message_db {
                        match db_utils::get_recent_messages_with_reply_context(
                            db.clone(),
                            self.gemini_context_messages,
                            Some(msg.channel_id.to_string().as_str()),
                        )
                        .await
                        {
                            Ok(messages) => messages,
                            Err(e) => {
                                error!(
                                    "Error retrieving recent messages for AI interjection: {:?}",
                                    e
                                );
                                Vec::new()
                            }
                        }
                    } else {
                        Vec::new()
                    };

                    // Replace bot_name but leave {context} for the API layer to handle
                    let prompt = interjection_prompt.replace("{bot_name}", &self.bot_name);

                    // Convert to the format expected by generate_response_with_context_and_pronouns
                    let context_for_api: Vec<(String, String, Option<String>, String)> =
                        context_messages
                            .iter()
                            .map(
                                |(author, display_name, pronouns, content, _reply_context)| {
                                    (
                                        author.clone(),
                                        display_name.clone(),
                                        pronouns.clone(),
                                        content.clone(),
                                    )
                                },
                            )
                            .collect();

                    // Call multi-response generator if available, otherwise fall back to single response
                    let response_result = if let Some(multi_gen) = &self.multi_response_generator {
                        multi_gen
                            .generate_best_response_with_context(&prompt, &context_for_api)
                            .await
                    } else {
                        // Use the new multi-response generation with decision logic
                        gemini_client
                            .generate_best_response_with_context_and_pronouns(
                                &prompt,
                                &self.bot_name,
                                &context_for_api,
                                None,
                                false, // Let it decide whether to respond for interjections
                            )
                            .await
                    };

                    match response_result {
                        Ok(Some(response)) => {
                            // Check if the response looks like the prompt itself (API error)
                            if response.contains("{bot_name}")
                                || response.contains("{context}")
                                || response
                                    .contains("You should ONLY respond with an interjection if")
                                || response.contains("For criterion #2")
                                || response.contains("If none of these criteria are met")
                            {
                                error!("AI interjection error: API returned the prompt instead of a response");
                                return Ok(());
                            }

                            // Start typing indicator now that we've decided to send a message
                            if let Err(e) = msg.channel_id.broadcast_typing(&ctx.http).await {
                                error!(
                                    "Failed to send typing indicator for AI interjection: {:?}",
                                    e
                                );
                            }

                            // Check if the response is a GIF request
                            if let Some(giphy_client) = &self.giphy_client {
                                if let Some(gif_url) = giphy_client.try_resolve_gif(&response).await
                                {
                                    if let Err(e) = msg.channel_id.say(&ctx.http, &gif_url).await {
                                        error!("Error sending GIF interjection: {:?}", e);
                                    } else {
                                        info!("GIF interjection sent: {}", gif_url);
                                        self.mark_interjection_sent().await;
                                    }
                                    return Ok(());
                                }
                                // Also check for embedded GIF (text + GIF: at the end)
                                if let Some((text, gif_url)) =
                                    giphy_client.try_resolve_embedded_gif(&response).await
                                {
                                    if !text.is_empty() {
                                        apply_realistic_delay(&text, ctx, msg.channel_id).await;
                                        if let Err(e) = msg.channel_id.say(&ctx.http, &text).await {
                                            error!("Error sending text before GIF: {:?}", e);
                                        }
                                    }
                                    if let Err(e) = msg.channel_id.say(&ctx.http, &gif_url).await {
                                        error!("Error sending GIF interjection: {:?}", e);
                                    } else {
                                        info!("Embedded GIF interjection sent: {}", gif_url);
                                    }
                                    self.mark_interjection_sent().await;
                                    return Ok(());
                                }

                                // GIF directive but resolution failed entirely;
                                // suppress rather than post the raw "GIF:" marker.
                                if giphy::is_gif_directive(&response) {
                                    info!("GIF directive did not resolve; suppressing raw marker");
                                    return Ok(());
                                }
                            }

                            // Apply realistic typing delay
                            apply_realistic_delay(&response, ctx, msg.channel_id).await;

                            // Send the response
                            let response_text = response.clone(); // Clone for logging
                            if let Err(e) = msg.channel_id.say(&ctx.http, response).await {
                                error!("Error sending AI interjection: {:?}", e);
                            } else {
                                info!("AI interjection sent: {}", response_text);
                            }
                            self.mark_interjection_sent().await;
                        }
                        Ok(None) => {
                            info!("AI interjection evaluation: decided to PASS - no response sent");
                            return Ok(());
                        }
                        Err(e) => {
                            error!("AI interjection evaluation: ERROR - {:?}", e);
                        }
                    }
                } else {
                    // If Gemini API is configured but interjection prompt is missing
                    info!("AI Interjection not available (GEMINI_INTERJECTION_PROMPT not configured) - no response sent");
                }
            } else {
                // If Gemini API is not configured
                info!(
                    "AI Interjection not available (Gemini API not configured) - no response sent"
                );
            }
        }

        // Fact interjection
        let adjusted_fact_probability =
            self.interjection_fact_probability * silence_multiplier * recency_multiplier;
        if rand::rng().random_bool(adjusted_fact_probability) {
            let probability_percent = self.interjection_fact_probability * 100.0;
            let adjusted_percent = adjusted_fact_probability * 100.0;
            let odds = if self.interjection_fact_probability > 0.0 {
                format!("1 in {:.0}", 1.0 / self.interjection_fact_probability)
            } else {
                "disabled".to_string()
            };

            info!("Triggered fact interjection (base: {:.2}% chance, adjusted: {:.2}%, silence multiplier: {:.2}x, {})",
                  probability_percent, adjusted_percent, silence_multiplier, odds);

            if let Some(gemini_client) = &self.gemini_client {
                // We'll use our dedicated fact interjection module
                match fact_interjection::handle_fact_interjection(
                    ctx,
                    msg,
                    gemini_client,
                    &self.multi_response_generator,
                    &self.message_db,
                    &self.bot_name,
                    self.gemini_context_messages,
                )
                .await
                {
                    Ok(true) => self.mark_interjection_sent().await,
                    Err(e) => error!("Error handling fact interjection: {:?}", e),
                    _ => {}
                }
            } else {
                // If Gemini API is not configured
                info!("Fact Interjection not available (Gemini API not configured) - no response sent");
            }
        }

        // News interjection
        let adjusted_news_probability =
            self.interjection_news_probability * silence_multiplier * recency_multiplier;
        if rand::rng().random_bool(adjusted_news_probability) {
            let probability_percent = self.interjection_news_probability * 100.0;
            let adjusted_percent = adjusted_news_probability * 100.0;
            let odds = if self.interjection_news_probability > 0.0 {
                format!("1 in {:.0}", 1.0 / self.interjection_news_probability)
            } else {
                "disabled".to_string()
            };

            info!("Triggered news interjection (base: {:.2}% chance, adjusted: {:.2}%, silence multiplier: {:.2}x, {})",
                  probability_percent, adjusted_percent, silence_multiplier, odds);

            if let Some(gemini_client) = &self.gemini_client {
                // Call the news interjection handler
                match handle_news_interjection(
                    ctx,
                    msg,
                    gemini_client,
                    &self.message_db,
                    &self.bot_name,
                    self.gemini_context_messages,
                    &self.headline_cache,
                    &self.posted_news_urls,
                )
                .await
                {
                    Ok(true) => self.mark_interjection_sent().await,
                    Err(e) => error!("Error in news interjection: {:?}", e),
                    _ => {}
                }
            } else {
                // If Gemini API is not configured
                info!("News Interjection not available (Gemini API not configured) - no response sent");
            }
        }

        // Check for keyword triggers
        let content_lower = msg.content.to_lowercase();

        // First check for exact phrase matches (case insensitive)
        if content_lower.contains("who fights crime") {
            match self.generate_crime_fighting_duo(ctx, msg).await {
                Ok(duo) => {
                    if let Err(e) = msg.channel_id.say(&ctx.http, duo).await {
                        error!("Error sending crime fighting duo: {:?}", e);
                    }
                }
                Err(e) => {
                    error!("Error generating crime fighting duo: {:?}", e);
                    if let Err(e) = msg
                        .channel_id
                        .say(&ctx.http, "Error generating crime fighting duo")
                        .await
                    {
                        error!("Error sending error message: {:?}", e);
                    }
                }
            }
            return Ok(());
        }

        if content_lower.contains("lisa needs braces") {
            if let Err(e) = msg.channel_id.say(&ctx.http, "DENTAL PLAN!").await {
                error!("Error sending response: {:?}", e);
            }
            return Ok(());
        }

        if content_lower.trim_matches(|c: char| c.is_whitespace() || c.is_ascii_punctuation())
            == "stop"
        {
            if let Err(e) = msg.channel_id.say(&ctx.http, "Hammer time!").await {
                error!("Error sending response: {:?}", e);
            }
            return Ok(());
        }

        if content_lower.contains("my spoon is too big") {
            if let Err(e) = msg.channel_id.say(&ctx.http, "I am a banana!").await {
                error!("Error sending response: {:?}", e);
            }
            return Ok(());
        }

        // Then check for keyword-based triggers (words can be anywhere in message)
        for (keywords, response) in &self.keyword_triggers {
            if keywords
                .iter()
                .all(|keyword| content_lower.contains(&keyword.to_lowercase()))
            {
                if let Err(e) = msg.channel_id.say(&ctx.http, response).await {
                    error!("Error sending keyword response: {:?}", e);
                }
                return Ok(());
            }
        }

        // Check for direct mentions of the bot
        let current_user_id = self.get_bot_user_id(ctx).await;
        if msg.mentions_user_id(current_user_id) {
            self.conversations.note_addressed(
                msg.channel_id,
                &self.speaker_key(msg),
                Instant::now(),
            );
            // Extract the message content without the mention
            let content = msg
                .content
                .replace(&format!("<@{current_user_id}>"), "")
                .trim()
                .to_string();

            if !content.is_empty() {
                if let Some(gemini_client) = &self.gemini_client {
                    // Get and clean the display name
                    let display_name = get_best_display_name(ctx, msg).await;
                    let clean_display_name = clean_display_name(&display_name);

                    // Extract pronouns from the same display name
                    let user_pronouns = crate::display_name::extract_pronouns(&display_name);

                    // Start typing indicator before making API call
                    if let Err(e) = msg.channel_id.broadcast_typing(&ctx.http).await {
                        error!("Failed to send typing indicator: {:?}", e);
                    }

                    // Get recent messages for context
                    let context_messages = if let Some(db) = &self.message_db {
                        match db_utils::get_recent_messages_with_reply_context(
                            db.clone(),
                            self.gemini_context_messages,
                            Some(msg.channel_id.to_string().as_str()),
                        )
                        .await
                        {
                            Ok(messages) => messages,
                            Err(e) => {
                                error!("Error retrieving recent messages: {:?}", e);
                                Vec::new()
                            }
                        }
                    } else {
                        Vec::new()
                    };

                    // Convert to the format expected by generate_response_with_context_and_pronouns
                    let context_for_api: Vec<(String, String, Option<String>, String)> =
                        context_messages
                            .iter()
                            .map(
                                |(author, display_name, pronouns, content, _reply_context)| {
                                    (
                                        author.clone(),
                                        display_name.clone(),
                                        pronouns.clone(),
                                        content.clone(),
                                    )
                                },
                            )
                            .collect();

                    // Extract media (images/video) from the message and any replied-to message
                    let media_items =
                        media_utils::extract_media_from_message(&self.http_client, msg).await;
                    let youtube_urls = media_utils::extract_youtube_urls(&content);
                    let has_media = !media_items.is_empty() || !youtube_urls.is_empty();

                    // Append GIF instruction if Giphy is configured
                    let gif_suffix = if self.giphy_client.is_some() {
                        giphy::GIF_INSTRUCTION
                    } else {
                        ""
                    };

                    // Unselected response options, used if the selected one is a GIF
                    // request with no good match.
                    let mut alternatives: Vec<String> = Vec::new();
                    let typing_task = keep_typing(ctx.http.clone(), msg.channel_id);
                    // Use multimodal path if media is present, otherwise standard text path
                    let response_result = if has_media {
                        info!(
                            "Using multimodal path for mention: {} media items, {} YouTube URLs",
                            media_items.len(),
                            youtube_urls.len()
                        );
                        let prompt = format!(
                            "{}{}",
                            gemini_client.prompt_templates().format_general_response(
                                &content,
                                &clean_display_name,
                                "",
                            ),
                            gif_suffix
                        );
                        gemini_client
                            .generate_content_with_media(&prompt, &media_items, &youtube_urls)
                            .await
                            .map(|r| {
                                // Escape markdown in any echoed names (multimodal path
                                // bypasses the text path's name escaping).
                                let mut names = vec![clean_display_name.clone()];
                                names.extend(context_for_api.iter().map(|(a, d, _, _)| {
                                    if d.is_empty() {
                                        a.clone()
                                    } else {
                                        d.clone()
                                    }
                                }));
                                Some(display_name::escape_names_in_text(&r, &names))
                            })
                    } else {
                        let content_with_gif = format!("{}{}", content, gif_suffix);
                        gemini_client
                            .generate_best_response_with_alternatives(
                                &content_with_gif,
                                &clean_display_name,
                                &context_for_api,
                                user_pronouns.as_deref(),
                                true, // Always respond when directly mentioned
                            )
                            .await
                            .map(|choice| {
                                choice.map(|c| {
                                    alternatives = c.alternatives;
                                    c.selected
                                })
                            })
                    };

                    typing_task.abort();
                    match response_result {
                        Ok(Some(response)) => {
                            // Check if the response looks like the prompt itself (API error)
                            if response.contains("{bot_name}")
                                || response.contains("{context}")
                                || response.contains("Guidelines:")
                            {
                                error!("Mention response error: API returned prompt text");
                                return Ok(());
                            }

                            // The model may have asked for a GIF; work down the fallback
                            // ladder (other GIF options, text, relaxed matching) and send it.
                            let response = match &self.giphy_client {
                                Some(giphy_client) => match self
                                    .deliver_gif_reply(
                                        ctx,
                                        msg,
                                        giphy_client,
                                        response,
                                        &alternatives,
                                    )
                                    .await
                                {
                                    Some(text) => text,
                                    None => return Ok(()),
                                },
                                None => response,
                            };

                            // Apply realistic typing delay based on response length
                            apply_realistic_delay(&response, ctx, msg.channel_id).await;

                            // Create a message reference for replying
                            let message_reference = MessageReference::from(msg);
                            let create_message = CreateMessage::new()
                                .content(response.clone())
                                .reference_message(message_reference);

                            if let Err(e) =
                                msg.channel_id.send_message(&ctx.http, create_message).await
                            {
                                error!("Error sending Gemini response as reply: {:?}", e);
                                // Fallback to regular message if reply fails
                                if let Err(e) = msg.channel_id.say(&ctx.http, response).await {
                                    error!("Error sending fallback Gemini response: {:?}", e);
                                }
                            }
                        }
                        Ok(None) => {
                            // No response generated (all were "pass")
                            return Ok(());
                        }
                        Err(e) => {
                            error!("Error calling Gemini API: {:?}", e);

                            let error_string = e.to_string();

                            // Don't show silent errors to users
                            if error_string.contains("SILENT_ERROR") {
                                return Ok(());
                            }

                            // Show a friendly message without raw error details
                            let user_message = if error_string.contains("BILLING_ERROR") {
                                "The Gemini API quota or billing limit has been reached. I'll be back once the limit resets!".to_string()
                            } else {
                                "I'm having trouble thinking right now. Try again in a bit!"
                                    .to_string()
                            };

                            // Create a message reference for replying
                            let message_reference = MessageReference::from(msg);
                            let create_message = CreateMessage::new()
                                .content(&user_message)
                                .reference_message(message_reference);

                            if let Err(e) =
                                msg.channel_id.send_message(&ctx.http, create_message).await
                            {
                                error!("Error sending error message as reply: {:?}", e);
                                // Fallback to regular message if reply fails
                                if let Err(e) = msg.channel_id.say(&ctx.http, &user_message).await {
                                    error!("Error sending fallback error message: {:?}", e);
                                }
                            }
                        }
                    }
                } else {
                    // Fallback if Gemini API is not configured
                    let display_name = get_best_display_name(ctx, msg).await;
                    let clean_display_name = clean_display_name(&display_name);
                    if let Err(e) = msg.channel_id.say(&ctx.http, format!("Hello {}, you mentioned me! I'm {}! (Gemini API is not configured)", clean_display_name, self.bot_name)).await {
                        error!("Error sending mention response: {:?}", e);
                    }
                }
            }
        }

        Ok(())
    }
}
#[async_trait]
impl EventHandler for Bot {
    async fn message(&self, ctx: Context, msg: Message) {
        // Get the bot ID (cached from ready handler)
        let bot_id = self.get_bot_user_id(&ctx).await;

        // Update the last activity time and message count for this channel
        self.fill_silence_manager
            .update_activity_and_count(msg.channel_id, msg.author.id, bot_id)
            .await;

        // Mark that a user (not the bot) was the last speaker
        if msg.author.id != bot_id {
            self.fill_silence_manager
                .mark_user_as_last_speaker(msg.channel_id)
                .await;
        }

        // Update the last seen message for this channel
        {
            let mut last_seen = self.last_seen_message.write().await;
            last_seen.insert(msg.channel_id, (msg.timestamp, msg.id));
        }

        // Store all messages in the database, including our own
        if let Some(db) = &self.message_db {
            // Get the display name
            let display_name = get_best_display_name(&ctx, &msg).await;

            // Check if this is a gateway bot message and extract the real username
            let (author_name, final_display_name) = if msg.author.bot {
                let bot_id = msg.author.id;

                // Check if this is a gateway bot
                if self.gateway_bot_ids.contains(&bot_id.get()) {
                    // Try to extract the gateway username from the message content or author name
                    if let Some(gateway_username) =
                        crate::display_name::extract_gateway_username(&msg)
                    {
                        // Log the extraction for debugging
                        info!(
                            "📝 Extracted gateway username for bot {}: {}",
                            bot_id, gateway_username
                        );

                        // Use the gateway username as both author and display name
                        (gateway_username.clone(), gateway_username)
                    } else {
                        // Fallback to the display name we got earlier
                        info!(
                            "📝 Could not extract gateway username for bot {}, using fallback",
                            bot_id
                        );
                        (msg.author.name.clone(), display_name)
                    }
                } else {
                    // Regular bot, use the display name we got earlier
                    (msg.author.name.clone(), display_name)
                }
            } else {
                // Regular user, use the display name we got earlier
                (msg.author.name.clone(), display_name)
            };

            // Save the message to the database (include attachment metadata)
            let attachment_tags = media_utils::describe_attachments(&msg);
            let stored_content = if attachment_tags.is_empty() {
                msg.content.clone()
            } else {
                format!("{} {}", msg.content, attachment_tags)
            };

            if let Err(e) = db_utils::save_message(
                db.clone(),
                &author_name,
                &final_display_name,
                &stored_content,
                Some(&msg),
                None,
            )
            .await
            {
                error!("Error saving message to database: {:?}", e);
            }
        }

        // Check if the message is from a bot
        if msg.author.bot {
            // Get the current bot's user ID
            let current_user_id = self.get_bot_user_id(&ctx).await;
            let bot_id = msg.author.id.get();

            // Check if this message is from the bot itself
            if msg.author.id == current_user_id {
                info!(
                    "🤖 Received message from SELF ({}): {}",
                    msg.author.name, msg.content
                );
                // We still want to store our own messages in the database for context,
                // but we don't need to process them further
                self.conversations
                    .note_bot_message(msg.channel_id, Instant::now());
                return;
            }

            // Add detailed logging for other bot messages
            info!(
                "📝 Received message from bot ID: {} ({})",
                bot_id, msg.author.name
            );
            info!("📝 Gateway bot IDs configured: {:?}", self.gateway_bot_ids);
            info!(
                "📝 Is this bot in our gateway list? {}",
                self.gateway_bot_ids.contains(&bot_id)
            );
            info!("📝 Message content: {}", msg.content);

            if !self.gateway_bot_ids.contains(&bot_id) {
                // Not in our gateway bot list, ignore the message for processing
                // (but we've already stored it in the database for context)
                info!(
                    "❌ Ignoring message from bot {} as it's not in our gateway bot list",
                    bot_id
                );
                return;
            }
            // If it's in our gateway bot list, continue processing
            info!("✅ Processing message from gateway bot {}", bot_id);
        }

        // Only process messages in the followed channels
        if !self.followed_channels.contains(&msg.channel_id) {
            return;
        }

        // Remember who spoke last, so a reply to the bot that doesn't use its
        // name can be recognised (see conversation.rs).
        self.conversations.note_human_message(
            msg.channel_id,
            msg.id,
            &self.speaker_key(&msg),
            Instant::now(),
        );

        // Check if we should respond in quiet channels (for special responses like "whoa")
        if !self.should_respond_in_quiet_channel(&ctx, &msg).await {
            // In a quiet channel and not directly addressed - skip special responses
            return;
        }

        // Special case: respond with "I know kung fu!" when someone says exactly "whoa"
        let trimmed_content = msg.content.trim().to_lowercase();
        if trimmed_content == "whoa" || trimmed_content == "woah" {
            info!("Responding to 'whoa' with Matrix reference");
            if let Err(e) = msg.channel_id.say(&ctx.http, "I know kung fu!").await {
                error!("Error sending kung fu response: {:?}", e);
            }
            return;
        }

        // Check for regex substitution (!s/, .s/, !/, ./)
        if msg.content.starts_with("!s/")
            || msg.content.starts_with(".s/")
            || msg.content.starts_with("!/")
            || msg.content.starts_with("./")
        {
            if let Err(e) = handle_regex_substitution(&ctx, &msg).await {
                error!("Error handling regex substitution: {:?}", e);
            }
            return;
        }

        // Process the message
        if let Err(e) = self.process_message(&ctx, &msg).await {
            error!("Error processing message: {:?}", e);
        }
    }

    // Handle message updates (edits)
    async fn message_update(
        &self,
        ctx: Context,
        _old: Option<Message>,
        new: Option<Message>,
        _event: MessageUpdateEvent,
    ) {
        // Only process if we have the new message content
        if let Some(msg) = new {
            // Store the updated message in the database
            if let Some(db) = &self.message_db {
                // Get the display name
                let display_name = get_best_display_name(&ctx, &msg).await;

                // Save the message to the database (will update if it already exists)
                if let Err(e) = db_utils::save_message(
                    db.clone(),
                    &msg.author.name,
                    &display_name,
                    &msg.content,
                    Some(&msg),
                    None,
                )
                .await
                {
                    error!("Error saving updated message to database: {:?}", e);
                }
            }

            // Only process messages in the followed channels
            if !self.followed_channels.contains(&msg.channel_id) {
                return;
            }

            // Process the updated message
            if let Err(e) = self.process_message(&ctx, &msg).await {
                error!("Error processing updated message: {:?}", e);
            }
        }
    }

    async fn ready(&self, ctx: Context, ready: Ready) {
        // Cache the bot's user ID for use throughout the session
        {
            let mut bot_id = self.bot_user_id.write().await;
            *bot_id = Some(ready.user.id);
        }

        info!(
            "✅ {} ({}) is connected and following {} channels!",
            self.bot_name,
            ready.user.name,
            self.followed_channels.len()
        );

        // Log each followed channel
        for channel_id in &self.followed_channels {
            info!("Following channel: {}", channel_id);
        }

        info!("Bot is ready to respond to messages in the configured channels");

        // Start background news feed fetcher (refreshes every 15 minutes)
        news_feed::spawn_fetcher(
            self.headline_cache.clone(),
            900,
            self.news_feeds_config.clone(),
        );

        // Load last seen messages from the database
        if let Some(db) = &self.message_db {
            match db_utils::get_last_messages_by_channel(db.clone()).await {
                Ok(last_seen_db) => {
                    info!(
                        "Loaded {} last seen messages from database",
                        last_seen_db.len()
                    );

                    // Update the in-memory last_seen_message map
                    let mut last_seen = self.last_seen_message.write().await;
                    for (channel_id, (timestamp, message_id)) in last_seen_db {
                        last_seen.insert(channel_id, (timestamp, message_id));
                        info!(
                            "Loaded last seen message for channel {}: {} at {}",
                            channel_id, message_id, timestamp
                        );
                    }
                }
                Err(e) => {
                    error!("Failed to load last seen messages from database: {}", e);
                }
            }
        }

        // Check for missed messages in each followed channel
        self.check_missed_messages(&ctx).await;

        // Log available commands
        let command_list = self
            .commands
            .keys()
            .map(|k| format!("!{k}"))
            .collect::<Vec<_>>()
            .join(", ");
        debug!("Available commands: {}", command_list);

        // Log keyword triggers
        debug!("Keyword triggers:");
        for (keywords, _) in &self.keyword_triggers {
            debug!("  - {}", keywords.join(" + "));
        }
    }
}

// Helper function to find channels by name
async fn find_channels_by_name(
    http: &Http,
    name: &str,
    server_name: Option<&str>,
) -> Vec<ChannelId> {
    // Get all the guilds (servers) the bot is in
    let guilds = match http.get_guilds(None, None).await {
        Ok(guilds) => guilds,
        Err(_) => return Vec::new(),
    };

    info!(
        "Searching for channel '{}' across {} servers",
        name,
        guilds.len()
    );

    let mut found_channels = Vec::new();

    // For each guild, try to find the channel
    for guild_info in guilds {
        let guild_id = guild_info.id;

        // If server_name is specified, check if this is the right server
        if let Some(server) = server_name {
            if let Ok(guild) = http.get_guild(guild_id).await {
                if guild.name != server {
                    info!(
                        "Skipping server '{}' as it doesn't match the specified server name '{}'",
                        guild.name, server
                    );
                    continue; // Skip this server if name doesn't match
                }
                info!("Checking server '{}' for channel '{}'", guild.name, name);
            }
        } else if let Ok(guild) = http.get_guild(guild_id).await {
            info!("Checking server '{}' for channel '{}'", guild.name, name);
        }

        // Get all channels in this guild
        if let Ok(channels) = http.get_channels(guild_id).await {
            info!("Found {} channels in this server", channels.len());

            // Find the channel with the matching name
            for channel in channels {
                if channel.name == name {
                    info!(
                        "✅ Found matching channel '{}' (ID: {}) in server",
                        channel.name, channel.id
                    );
                    found_channels.push(channel.id);
                }
            }

            if found_channels.is_empty() {
                info!("No matching channel found in this server");
            }
        } else {
            info!("Could not retrieve channels for this server");
        }
    }

    if found_channels.is_empty() {
        info!("❌ Channel '{}' not found in any server", name);
    } else {
        info!(
            "Found {} channels matching '{}'",
            found_channels.len(),
            name
        );
    }

    found_channels
}
#[tokio::main]
async fn main() -> Result<()> {
    // Initialize logging
    tracing_subscriber::fmt::init();

    // Load configuration
    let config = load_config()?;

    // Get the discord token
    let token = &config.discord_token;

    // Parse config values
    let parsed_config = parse_config(&config);

    info!(
        "News interjection probability: {}%",
        parsed_config.interjection_news_probability * 100.0
    );
    info!(
        "Minimum messages between interjections: {}",
        parsed_config.interjection_minimum_messages
    );

    // Get fact interjection probability
    let interjection_fact_probability = config
        .interjection_fact_probability
        .clone()
        .unwrap_or_else(|| "0.005".to_string())
        .parse::<f64>()
        .unwrap_or(0.005);
    info!(
        "Fact interjection probability: {}%",
        interjection_fact_probability * 100.0
    );

    // Parse interjection channel configuration
    let mut interjection_channel_ids = Vec::new();

    // Check for interjection channel IDs first
    if let Some(channel_ids_str) = &config.interjection_channel_ids {
        for id_str in channel_ids_str.split(',') {
            if let Ok(id) = id_str.trim().parse::<u64>() {
                interjection_channel_ids.push(ChannelId::new(id));
                info!("Added interjection channel ID: {}", id);
            } else {
                error!("Invalid interjection channel ID: {}", id_str);
            }
        }
    } else if let Some(channel_id_str) = &config.interjection_channel_id {
        if let Ok(id) = channel_id_str.trim().parse::<u64>() {
            interjection_channel_ids.push(ChannelId::new(id));
            info!("Added interjection channel ID: {}", id);
        } else {
            error!("Invalid interjection channel ID: {}", channel_id_str);
        }
    }

    // If no interjection channel IDs were specified, check for channel names
    if interjection_channel_ids.is_empty() {
        // We'll need to resolve channel names to IDs after connecting to Discord
        let mut interjection_channel_names = Vec::new();

        if let Some(names_str) = &config.interjection_channel_names {
            for name in names_str.split(',') {
                interjection_channel_names.push(name.trim().to_string());
                info!("Added interjection channel name: {}", name.trim());
            }
        } else if let Some(name) = &config.interjection_channel_name {
            interjection_channel_names.push(name.trim().to_string());
            info!("Added interjection channel name: {}", name.trim());
        }

        // If we have channel names, we'll need to resolve them after connecting
        if !interjection_channel_names.is_empty() {
            // Set gateway intents, which decides what events the bot will be notified about
            let temp_intents = GatewayIntents::GUILD_MESSAGES
                | GatewayIntents::MESSAGE_CONTENT
                | GatewayIntents::GUILDS;

            // Find the channel IDs first
            let temp_client = Client::builder(token, temp_intents).await?;

            // Get all guilds the bot is in
            let guilds = temp_client.http.get_guilds(None, None).await?;

            // Check each guild for the specified channel names
            for guild in &guilds {
                if let Ok(channels) = temp_client.http.get_channels(guild.id).await {
                    for channel in &channels {
                        if interjection_channel_names.contains(&channel.name) {
                            interjection_channel_ids.push(channel.id);
                            info!(
                                "Resolved interjection channel name '{}' to ID: {}",
                                channel.name, channel.id
                            );
                        }
                    }
                }
            }
        }
    }

    // Get Gemini API key
    let gemini_api_key = config.gemini_api_key.clone();
    if gemini_api_key.is_none() {
        error!("Gemini API key not found in config");
    } else {
        info!("Gemini API key loaded");
    }

    // Get Gemini logging setting
    let gemini_log_prompts = config
        .gemini_log_prompts
        .clone()
        .unwrap_or_else(|| "false".to_string())
        .parse::<bool>()
        .unwrap_or(false);
    info!(
        "Gemini API prompt logging: {}",
        if gemini_log_prompts {
            "enabled"
        } else {
            "disabled"
        }
    );

    // Get custom prompt wrapper if available
    let gemini_prompt_wrapper = config.gemini_prompt_wrapper.clone();
    if gemini_prompt_wrapper.is_some() {
        info!("Using custom Gemini prompt wrapper");
    } else {
        info!("Using default Gemini prompt wrapper");
    }

    // Get custom interjection prompt if available
    let gemini_interjection_prompt = config.gemini_interjection_prompt.clone().unwrap_or_else(|| {
        info!("No custom Gemini interjection prompt provided, using default");
        String::from(r#"You are {bot_name}, a Discord bot. {personality}

Make a brief, relevant comment about the conversation if appropriate.

{context}

IMPORTANT: Respond to the MOST RECENT message in the conversation (the last line above). Earlier messages are provided only for context to help you understand the conversation flow.

Only respond if you can:
1. Provide helpful clarification about the current topic
2. Answer a question that was asked but not answered
3. Add a brief, genuinely witty comment - if your response is just restating what was said with a vague quote attached, respond with "pass" instead
4. If people are riffing on a joke format (e.g., making variations of the same joke structure), contribute your own version in that EXACT format. Match the pattern precisely — same structure, different punchline. This is a high-value interjection.

Requirements:
- React to what was JUST said (the most recent message), not older messages
- Be direct and concise (1-2 sentences maximum)
- Don't introduce yourself or explain your reasoning
- Don't use phrases like "I noticed" or "I see that"
- Don't reference this prompt or your role
- You ARE the bot. If people are talking about you, don't refer to yourself in the third person as "the bot." If someone compliments you, just pass - don't respond to compliments about yourself.
- If you have nothing valuable to add, just respond with ONLY the word "pass" - nothing else

Example good response: "The error message suggests a permissions issue with the file system."
Example bad response: "I noticed you're having trouble with file permissions. As a helpful bot, I can tell you that..."
Example bad response: "Brevity is the soul of wit, but also a safeguard against the bot's superiority complex." (referring to yourself in third person, responding to a compliment, quoting Shakespeare - three failures in one)

GIF OPTION: If a reaction GIF would be funnier or more expressive than words, you may respond with ONLY "GIF: [search term]" where [search term] is a short phrase describing the perfect reaction GIF. Only use this when a GIF would genuinely be the best response. Example: "GIF: mind blown explosion"

Keep it brief and natural, as if you're just another participant in the conversation."#)
    });
    info!("Using Gemini interjection prompt");

    // Get custom personality description if available
    let gemini_personality_description = config.gemini_personality_description.clone();
    if gemini_personality_description.is_some() {
        info!("Using custom personality description");
    } else {
        info!("Using default personality description");
    }

    // Get custom Gemini API endpoint if available
    let gemini_api_endpoint = config.gemini_api_endpoint.clone();
    if let Some(endpoint) = &gemini_api_endpoint {
        info!("Using custom Gemini API endpoint: {}", endpoint);
    } else {
        info!("Using default Gemini API endpoint");
    }

    // Log configuration values
    info!("Configuration loaded:");
    info!("Bot name: {}", parsed_config.bot_name);
    info!(
        "Message history limit: {}",
        parsed_config.message_history_limit
    );
    info!(
        "Database trim interval: {} seconds",
        parsed_config.db_trim_interval
    );
    info!(
        "Gemini rate limits: {} per minute, {} per day",
        parsed_config.gemini_rate_limit_minute, parsed_config.gemini_rate_limit_day
    );
    info!(
        "Gemini image rate limits: {} per minute, {} per day",
        parsed_config.gemini_image_rate_limit_minute, parsed_config.gemini_image_rate_limit_day
    );
    info!(
        "Gemini context messages: {}",
        parsed_config.gemini_context_messages
    );
    info!(
        "DuckDuckGo search enabled: {}",
        parsed_config.duckduckgo_search_enabled
    );

    // Log channel configuration
    if let Some(channel_id) = &config.followed_channel_id {
        info!("Following channel ID: {}", channel_id);
    }
    if let Some(channel_name) = &config.followed_channel_name {
        info!("Following channel name: {}", channel_name);
    }
    if let Some(channel_ids) = &config.followed_channel_ids {
        info!("Following channel IDs: {}", channel_ids);
    }
    if let Some(channel_names) = &config.followed_channel_names {
        info!("Following channel names: {}", channel_names);
    }
    if let Some(server_name) = &config.followed_server_name {
        info!("Limiting to server: {}", server_name);
    }

    // Log interjection probabilities
    info!(
        "MST3K interjection probability: {}%",
        parsed_config.interjection_mst3k_probability * 100.0
    );
    info!(
        "Pondering interjection probability: {}%",
        parsed_config.interjection_pondering_probability * 100.0
    );
    info!(
        "AI interjection probability: {}%",
        parsed_config.interjection_ai_probability * 100.0
    );
    info!(
        "Fact interjection probability: {}%",
        interjection_fact_probability * 100.0
    );
    info!(
        "News interjection probability: {}%",
        parsed_config.interjection_news_probability * 100.0
    );

    // Log database configuration
    info!(
        "Database configuration: host={:?}, db={:?}, user={:?}, password={}",
        config.db_host,
        config.db_name,
        config.db_user,
        if config.db_password.is_some() {
            "provided"
        } else {
            "not provided"
        }
    );

    // Set gateway intents, which decides what events the bot will be notified about
    let intents =
        GatewayIntents::GUILD_MESSAGES | GatewayIntents::MESSAGE_CONTENT | GatewayIntents::GUILDS;

    // Initialize SQLite database for message history
    let db_path = "message_history.db";
    let message_db = match db_utils::initialize_database(db_path).await {
        Ok(conn) => {
            info!("Successfully connected to message history database");

            // Clean up duplicates and add unique index
            match db_utils::clean_up_duplicates(conn.clone()).await {
                Ok(count) => {
                    if count > 0 {
                        info!("Cleaned up {} duplicate messages in the database", count);
                    } else {
                        info!("No duplicate messages found in the database");
                    }
                }
                Err(e) => {
                    error!("Failed to clean up duplicate messages: {}", e);
                }
            }

            Some(conn) // Don't wrap in another Arc<Mutex>
        }
        Err(e) => {
            error!("Failed to initialize message database: {:?}", e);
            None
        }
    };

    // Initialize posted news tracking and load existing URLs
    let initial_posted_urls: std::collections::HashSet<String> = if let Some(ref db) = message_db {
        if let Err(e) = db_utils::initialize_posted_news_table(db).await {
            error!("Failed to initialize posted_news table: {:?}", e);
        }
        // Initialize the fact topics dedup table
        if let Err(e) = db_utils::initialize_fact_topics_table(db).await {
            error!("Failed to initialize fact_topics table: {:?}", e);
        }
        // The quote edit log; without it !quote -edit and -undo are refused.
        if let Err(e) = quote_edit::initialize_log_table(db).await {
            error!("Failed to initialize quote_edits table: {:?}", e);
        }
        // Clean up entries older than 30 days
        match db_utils::cleanup_old_posted_news(db, 30).await {
            Ok(count) if count > 0 => info!("Cleaned up {} old posted news entries", count),
            Err(e) => error!("Failed to clean up old posted news: {:?}", e),
            _ => {}
        }
        // Load existing posted URLs
        match db_utils::load_posted_news_urls(db).await {
            Ok(urls) => {
                info!(
                    "Loaded {} previously posted news URLs from database",
                    urls.len()
                );
                urls
            }
            Err(e) => {
                error!("Failed to load posted news URLs: {:?}", e);
                std::collections::HashSet::new()
            }
        }
    } else {
        std::collections::HashSet::new()
    };

    // Find the channel ID first
    let client = Client::builder(token, intents).await?;

    // Successfully connected to Discord API
    info!("Successfully connected to Discord API");

    // Get the bot's user information
    let current_user = client.http.get_current_user().await?;
    info!(
        "Logged in as {} (ID: {})",
        current_user.name, current_user.id
    );

    // List all guilds the bot is in
    let guilds = client.http.get_guilds(None, None).await?;
    info!("Bot is in {} servers:", guilds.len());
    for guild in &guilds {
        info!("  - {} (ID: {})", guild.name, guild.id);

        // List channels in this guild
        if let Ok(channels) = client.http.get_channels(guild.id).await {
            info!("    Channels in this server:");
            for channel in &channels {
                info!(
                    "      - {} (ID: {}, Type: {:?})",
                    channel.name, channel.id, channel.kind
                );
            }
        } else {
            info!("    Could not retrieve channels for this server");
        }
    }

    if guilds.is_empty() {
        info!("Bot is not in any servers. Please invite the bot to a server first.");
        info!("You can generate an invite link from the Discord Developer Portal.");
    }

    // Find the channel IDs
    info!("Looking for channels to follow...");

    let mut channel_ids = Vec::new();

    // First check for multiple channel IDs
    if let Some(ids_str) = &config.followed_channel_ids {
        for id_str in ids_str.split(',') {
            let id_str = id_str.trim();
            if let Ok(id) = id_str.parse::<u64>() {
                info!("Adding channel ID: {}", id);
                channel_ids.push(ChannelId::new(id));
            } else {
                error!("Invalid channel ID: {}", id_str);
            }
        }
    }

    // Then check for multiple channel names
    if let Some(names_str) = &config.followed_channel_names {
        for name in names_str.split(',') {
            let name = name.trim();
            info!("Searching for channel with name: '{}'", name);

            let found_channels =
                find_channels_by_name(&client.http, name, config.followed_server_name.as_deref())
                    .await;

            for channel_id in found_channels {
                if !channel_ids.contains(&channel_id) {
                    info!("Adding channel '{}' with ID {}", name, channel_id);
                    channel_ids.push(channel_id);
                }
            }
        }
    }

    // Then check for single channel ID (legacy support)
    if let Some(id_str) = &config.followed_channel_id {
        if let Ok(id) = id_str.parse::<u64>() {
            let channel_id = ChannelId::new(id);
            if !channel_ids.contains(&channel_id) {
                info!("Adding single channel ID: {}", id);
                channel_ids.push(channel_id);
            }
        } else {
            error!("Invalid channel ID: {}", id_str);
        }
    }

    // Finally check for single channel name (legacy support)
    if let Some(name) = &config.followed_channel_name {
        info!("Searching for single channel with name: '{}'", name);

        let found_channels =
            find_channels_by_name(&client.http, name, config.followed_server_name.as_deref()).await;

        for channel_id in found_channels {
            if !channel_ids.contains(&channel_id) {
                info!("Adding channel '{}' with ID {}", name, channel_id);
                channel_ids.push(channel_id);
            }
        }
    }

    // Check if we found any channels
    if channel_ids.is_empty() {
        error!("❌ No valid channels found to follow!");
        return Err(anyhow::anyhow!("No valid channels found to follow"));
    }

    info!("✅ Found {} channels to follow", channel_ids.len());

    // Clone values for the Bot struct
    let gemini_api_key_for_bot = gemini_api_key.clone();
    let gemini_api_endpoint_for_bot = gemini_api_endpoint.clone();
    let gemini_prompt_wrapper_for_bot = gemini_prompt_wrapper.clone();
    let gemini_personality_description_for_bot = gemini_personality_description.clone();

    // Create a new bot instance with the valid channel IDs
    let bot = Bot::new(
        BotConfig {
            followed_channels: channel_ids.clone(),
            mysql_host: config.db_host.clone(),
            mysql_db: config.db_name.clone(),
            mysql_user: config.db_user.clone(),
            mysql_password: config.db_password.clone(),
            gemini_api_key: gemini_api_key_for_bot,
            gemini_api_endpoint: gemini_api_endpoint_for_bot,
            gemini_prompt_wrapper: gemini_prompt_wrapper_for_bot,
            gemini_interjection_prompt: Some(gemini_interjection_prompt),
            message_db: message_db.clone(),
            log_prompts: gemini_log_prompts,
            interjection_fact_probability,
            gemini_personality_description: gemini_personality_description_for_bot,
            pollinations_api_key: config.pollinations_api_key.clone(),
            together_api_key: config.together_api_key.clone(),
            cloudflare_account_id: config.cloudflare_account_id.clone(),
            cloudflare_api_token: config.cloudflare_api_token.clone(),
            news_feeds: config.news_feeds.clone(),
            initial_posted_urls,
        },
        parsed_config.clone(),
    );

    // Check database connection
    if let Err(e) = bot.check_database_connection().await {
        error!("Error checking database connection: {:?}", e);
    }

    // Start the database trimming task
    if let Some(db) = &message_db {
        let db_clone = db.clone();
        let limit = parsed_config.message_history_limit;
        let trim_interval = parsed_config.db_trim_interval;
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(trim_interval)).await;
                info!("Running scheduled database trim task");
                match db_utils::trim_message_history(db_clone.clone(), limit).await {
                    Ok(deleted) => {
                        if deleted > 0 {
                            info!("Trimmed database: removed {} old messages", deleted);
                        }
                    }
                    Err(e) => {
                        error!("Error trimming database: {:?}", e);
                    }
                }
            }
        });
        info!(
            "Started database trimming task (interval: {} seconds, limit: {} messages)",
            parsed_config.db_trim_interval, parsed_config.message_history_limit
        );
    }

    // Create a client with the event handler
    info!("Creating Discord client with event handler...");

    // Clone what we need for the spontaneous interjection task
    let fill_silence_manager = bot.fill_silence_manager.clone();
    let task_gemini_client = bot.gemini_client.clone();

    let mut client = Client::builder(token, intents).event_handler(bot).await?;

    // Initialize the data structures in the client data
    {
        let mut data = client.data.write().await;
        let recent_speakers = Arc::new(RwLock::new(VecDeque::<(String, String)>::with_capacity(5)));
        let message_history = Arc::new(RwLock::new(VecDeque::with_capacity(
            parsed_config.message_history_limit,
        )));

        // Load existing messages if database is available
        if let Some(db) = &message_db {
            // Create a temporary VecDeque to hold the loaded messages
            let mut temp_history = VecDeque::new();
            let db_clone = db.clone();

            if let Err(e) = db_utils::load_message_history(
                db_clone,
                &mut temp_history,
                parsed_config.message_history_limit,
                None,
            )
            .await
            {
                error!("Failed to load message history: {:?}", e);
            } else {
                info!("Loaded {} messages from database", temp_history.len());

                // For now, we can't directly convert the loaded messages to serenity Message objects
                // In a real implementation, you would need to create Message objects from the stored data
                // or modify the database schema to store all necessary fields
            }
        }

        info!("Initializing RecentSpeakersKey in client data");
        data.insert::<RecentSpeakersKey>(recent_speakers);
        info!("Initializing MessageHistoryKey in client data");
        data.insert::<MessageHistoryKey>(message_history);
    }

    // Start the client
    info!("✅ Bot initialization complete! Starting bot...");
    info!("Bot name: {}", parsed_config.bot_name);
    info!("Following {} channels", channel_ids.len());
    for channel_id in &channel_ids {
        info!("- Channel ID: {}", channel_id);
    }
    if !parsed_config.gateway_bot_ids.is_empty() {
        info!(
            "Will respond to gateway bots with IDs: {:?}",
            parsed_config.gateway_bot_ids
        );
    }
    info!(
        "DuckDuckGo search feature is {}",
        if parsed_config.duckduckgo_search_enabled {
            "enabled"
        } else {
            "disabled"
        }
    );

    // Start the spontaneous interjection task if fill silence is enabled
    if parsed_config.fill_silence_enabled {
        info!("Starting spontaneous interjection task for fill silence feature");

        // Clone what we need for the task
        let http = client.http.clone();
        let interjection_channels = interjection_channel_ids.clone();
        let bot_id = client.http.get_current_user().await?.id;
        let message_db_clone = message_db.clone();
        let bot_name_clone = parsed_config.bot_name.clone();

        // Log interjection channels
        info!(
            "Sending interjections to {} channels",
            interjection_channels.len()
        );
        for channel_id in &interjection_channels {
            info!("- Interjection channel ID: {}", channel_id);
        }

        // Use the cloned Gemini client (shares rate limiter with the main handler)
        // task_gemini_client was cloned from bot.gemini_client before the bot was consumed

        // Create multi-response generator for the task if Gemini client is available
        let task_multi_response_generator = task_gemini_client.as_ref().map(|client| {
            info!("Creating multi-response generator for spontaneous interjection task");
            MultiResponseGenerator::new(client.clone(), MultiResponseConfig::default())
        });

        // Compile regexes used in the interjection loop
        let via_regex = regex::Regex::new(r"\s*\(via\s+[^)]+\)\s*").unwrap();
        let url_regex = regex::Regex::new(r"https?://[^\s]+").unwrap();

        // Spawn the task
        tokio::spawn(async move {
            loop {
                // Check each channel for spontaneous interjections
                for channel_id in &interjection_channels {
                    if fill_silence_manager
                        .should_check_spontaneous_interjection(*channel_id, bot_id)
                        .await
                    {
                        // Get a random interjection type (only active types: 3=AI, 4=Fact, 5=News)
                        let interjection_type = rand::rng().random_range(0..=2) + 3;

                        info!(
                            "Making spontaneous interjection in channel {} (type: {})",
                            channel_id, interjection_type
                        );

                        // Send a typing indicator
                        if let Err(e) = channel_id.broadcast_typing(&http).await {
                            error!("Failed to send typing indicator for spontaneous interjection: {:?}", e);
                        }

                        // Wait a bit to simulate typing
                        tokio::time::sleep(Duration::from_secs(2)).await;

                        // Send a message based on the interjection type
                        let message = match interjection_type {
                            3 => {
                                // AI-like interjection using Gemini API
                                if let Some(gemini_client) = &task_gemini_client {
                                    // Get recent messages for context
                                    let context_messages = if let Some(db) = &message_db_clone {
                                        match db_utils::get_recent_messages_with_reply_context(
                                            db.clone(),
                                            parsed_config.gemini_context_messages,
                                            Some(&channel_id.to_string()),
                                        )
                                        .await
                                        {
                                            Ok(messages) => messages,
                                            Err(e) => {
                                                error!("Error retrieving recent messages for AI interjection: {:?}", e);
                                                Vec::new()
                                            }
                                        }
                                    } else {
                                        Vec::new()
                                    };

                                    // Format context for the prompt
                                    let context_text = if !context_messages.is_empty() {
                                        // Reverse the messages to get chronological order (oldest first)
                                        let mut chronological_messages = context_messages.clone();
                                        chronological_messages.reverse();

                                        let formatted_messages: Vec<String> =
                                            chronological_messages
                                                .iter()
                                                .map(|(_author, display_name, _pronouns, content, _)| {
                                                    format!("{display_name}: {content}")
                                                })
                                                .collect();
                                        formatted_messages.join("\n")
                                    } else {
                                        "".to_string()
                                    };

                                    // Create the AI interjection prompt
                                    let personality =
                                        gemini_client.prompt_templates().personality();
                                    let ai_prompt = format!(
                                        "You are {bot_name_clone}, a Discord bot. {personality}\n\n\
                                        Please contribute to the conversation with a brief, natural comment.\n\n\
                                        Recent conversation context:\n{context_text}\n\n\
                                        Guidelines:\n\
                                        1. Keep it short and natural (1-2 sentences)\n\
                                        2. Be relevant to the conversation topic\n\
                                        3. Don't identify yourself or explain what you're doing\n\
                                        4. If you can't make a relevant comment, respond with ONLY the word \"pass\"\n\
                                        5. Use a WIDE VARIETY of references from different sources (Simpsons, Futurama, Star Wars, Star Trek, popular movies, TV shows, etc.)\n\
                                        6. References MUST be directly relevant to the conversation - NEVER use them as standalone responses\n\
                                        7. Don't overuse any single source of references\n\
                                        8. Don't explain your references - let them stand on their own\n\
                                        9. Don't use phrases like \"I noticed\" or \"I see you're talking about\"\n\
                                        Remember: Be natural and direct - no meta-commentary."
                                    );

                                    // Convert to the format expected by generate_response_with_context_and_pronouns
                                    let _context_for_api: Vec<(
                                        String,
                                        String,
                                        Option<String>,
                                        String,
                                    )> = context_messages
                                        .iter()
                                        .map(
                                            |(
                                                author,
                                                display_name,
                                                pronouns,
                                                content,
                                                _reply_context,
                                            )| {
                                                (
                                                    author.clone(),
                                                    display_name.clone(),
                                                    pronouns.clone(),
                                                    content.clone(),
                                                )
                                            },
                                        )
                                        .collect();

                                    match gemini_client.generate_content_no_media(&ai_prompt).await
                                    {
                                        Ok(response) => {
                                            // Check if the response is "pass" - if so, don't send anything
                                            if response.trim().to_lowercase() == "pass" {
                                                info!("AI interjection evaluation: decided to PASS - no response sent");
                                                String::new() // Return empty string to skip the interjection
                                            } else {
                                                response
                                            }
                                        }
                                        Err(e) => {
                                            error!("Error generating AI interjection: {:?}", e);
                                            String::new() // Return empty string to skip the interjection
                                        }
                                    }
                                } else {
                                    // If Gemini API is not configured
                                    info!("AI Interjection not available (Gemini API not configured) - no response sent");
                                    String::new()
                                }
                            }
                            4 => {
                                // Fact interjection using Gemini API
                                if let Some(gemini_client) = &task_gemini_client {
                                    // Use the dedicated fact interjection module for spontaneous interjections
                                    match fact_interjection::handle_spontaneous_fact_interjection(
                                        &http,
                                        *channel_id,
                                        gemini_client,
                                        &task_multi_response_generator,
                                        &message_db_clone,
                                        &bot_name_clone,
                                        parsed_config.gemini_context_messages,
                                    )
                                    .await
                                    {
                                        Ok(_) => {
                                            // The fact was sent directly by the module, so return empty string
                                            // to prevent the spontaneous interjection task from sending another message
                                            String::new()
                                        }
                                        Err(e) => {
                                            error!("Error handling spontaneous fact interjection: {:?}", e);
                                            String::new()
                                        }
                                    }
                                } else {
                                    // If Gemini API is not configured
                                    info!("Fact Interjection not available (Gemini API not configured) - no response sent");
                                    String::new()
                                }
                            }
                            _ => {
                                // Use the AI-generated news interjection
                                if let Some(gemini_client) = &task_gemini_client {
                                    // Get recent messages for context
                                    let context_messages = if let Some(db) = &message_db_clone {
                                        match db_utils::get_recent_messages_with_reply_context(
                                            db.clone(),
                                            parsed_config.gemini_context_messages,
                                            Some(&channel_id.to_string()),
                                        )
                                        .await
                                        {
                                            Ok(messages) => messages,
                                            Err(e) => {
                                                error!("Error retrieving recent messages for news interjection: {:?}", e);
                                                Vec::new()
                                            }
                                        }
                                    } else {
                                        Vec::new()
                                    };

                                    // Format context for the prompt
                                    let context_text = if !context_messages.is_empty() {
                                        // Reverse the messages to get chronological order (oldest first)
                                        let mut chronological_messages = context_messages.clone();
                                        chronological_messages.reverse();

                                        let formatted_messages: Vec<String> =
                                            chronological_messages
                                                .iter()
                                                .map(|(_author, display_name, _pronouns, content, _)| {
                                                    format!("{display_name}: {content}")
                                                })
                                                .collect();
                                        formatted_messages.join("\n")
                                    } else {
                                        "".to_string()
                                    };

                                    // Create the news prompt
                                    let news_prompt = String::from(r#"You are {bot_name}, a Discord bot. Share an interesting technology or weird news article link with a brief comment about why it's interesting.

{context}

Guidelines:
1. Create a fictional but plausible news article link about technology or weird news (NO sports)
2. Format as: "Article title: https://example.com/article-path"
3. The URL must be specific and detailed (e.g., https://arstechnica.com/tech-policy/2025/06/new-ai-regulations-impact-open-source/)
4. Never use generic URLs like https://arstechnica.com/ or https://techcrunch.com/
5. Always include year, month, and a descriptive path in the URL
6. Then add a brief comment (1-2 sentences) on why it's interesting or relevant to the conversation
7. If possible, relate it to the conversation, but don't force it
8. Don't use phrases like "Check out this article" or "You might find this interesting"
9. NEVER include tags like "(via search)", "(via Google)", or any other source attribution
10. If you can't think of a relevant article, respond with "pass"

Example good response: "AI Creates Perfect Pizza Recipe Through Taste Simulation: https://techcrunch.com/2025/06/ai-taste-simulation-pizza This shows how AI sensory processing is advancing beyond visual and audio into taste simulation."

Example bad response: "Check out this interesting article about AI and food: https://techcrunch.com/ai-food-article (via search) I thought you might find this interesting given our conversation about technology."

Be creative but realistic with your article title and URL."#)
                                        .replace("{bot_name}", &bot_name_clone)
                                        .replace("{context}", &context_text);

                                    // Prompt is already fully formed — send directly
                                    match gemini_client
                                        .generate_content_no_media(&news_prompt)
                                        .await
                                    {
                                        Ok(response) => {
                                            // Check if the response is "pass" - if so, don't send anything
                                            if response.trim().to_lowercase() == "pass" {
                                                info!("News interjection evaluation: decided to PASS - no response sent");
                                                String::new() // Return empty string to skip the interjection
                                            } else {
                                                // Remove any "(via search)" or similar tags using regex
                                                let cleaned_response = via_regex
                                                    .replace_all(&response, "")
                                                    .to_string();

                                                // Validate the URL
                                                if let Some(url_match) =
                                                    url_regex.find(&cleaned_response)
                                                {
                                                    let url_str = url_match.as_str();

                                                    // Try to parse the URL
                                                    if let Ok(url) = url::Url::parse(url_str) {
                                                        // Check if the URL has a proper path (not just "/")
                                                        let path = url.path();
                                                        if path.len() <= 1 {
                                                            // URL doesn't have a proper path
                                                            info!("News interjection URL validation failed: URL has no proper path: {}", url_str);
                                                            String::new()
                                                        } else {
                                                            // Validate that the URL actually exists
                                                            match news_verification::validate_url_exists(gemini_client.http_client(), url_str).await {
                                                                Ok((true, Some(final_url))) => {
                                                                    // URL exists, return the cleaned response with the final URL
                                                                    info!("URL validation successful: {} exists", final_url);

                                                                    // Extract title and summary for content verification
                                                                    if let Some((title, _)) = news_verification::extract_article_info(&cleaned_response) {
                                                                        // Get the summary (everything after the URL)
                                                                        let url_pos = cleaned_response.find(url_str).unwrap_or(0);
                                                                        let summary = if url_pos + url_str.len() < cleaned_response.len() {
                                                                            cleaned_response[(url_pos + url_str.len())..].trim().to_string()
                                                                        } else {
                                                                            String::new()
                                                                        };

                                                                        // Verify that the title and summary match the content at the URL
                                                                        match news_verification::verify_news_article(gemini_client, gemini_client.http_client(), &title, &final_url, &summary).await {
                                                                            Ok(true) => {
                                                                                // Title and summary match the URL content
                                                                                info!("News verification successful: Title and summary match URL content");
                                                                                if url_str != final_url {
                                                                                    cleaned_response.replace(url_str, &final_url).trim().to_string()
                                                                                } else {
                                                                                    cleaned_response.trim().to_string()
                                                                                }
                                                                            },
                                                                            _ => {
                                                                                // Title and summary don't match the URL content or verification failed
                                                                                info!("News interjection skipped: Title/summary mismatch with URL content");
                                                                                String::new()
                                                                            }
                                                                        }
                                                                    } else {
                                                                        // Couldn't extract title and summary
                                                                        info!("News interjection skipped: Couldn't extract article title and URL");
                                                                        String::new()
                                                                    }
                                                                },
                                                                Ok(_) => {
                                                                    // URL doesn't exist or isn't HTML
                                                                    info!("News interjection skipped: URL doesn't exist or isn't HTML: {}", url_str);
                                                                    String::new()
                                                                },
                                                                Err(e) => {
                                                                    // Error validating URL
                                                                    error!("Error validating URL {}: {:?}", url_str, e);
                                                                    String::new()
                                                                }
                                                            }
                                                        }
                                                    } else {
                                                        // Invalid URL
                                                        info!("News interjection URL validation failed: Invalid URL: {}", url_str);
                                                        String::new()
                                                    }
                                                } else {
                                                    // No URL found
                                                    info!("News interjection URL validation failed: No URL found in response");
                                                    String::new()
                                                }
                                            }
                                        }
                                        Err(e) => {
                                            error!("Error generating news interjection: {:?}", e);
                                            String::new()
                                        }
                                    }
                                } else {
                                    // If Gemini API is not configured
                                    info!("News Interjection not available (Gemini API not configured) - no response sent");
                                    String::new()
                                }
                            }
                        };

                        // Only send the message if it's not empty and meets quality threshold
                        if !message.trim().is_empty() {
                            // Get the quality threshold based on how long the channel has been quiet
                            let threshold = fill_silence_manager
                                .get_quality_threshold(*channel_id, bot_id)
                                .await;

                            // Ask Gemini to self-rate the response
                            let should_send = if let Some(gemini) = &task_gemini_client {
                                // AI interjections (type 3) are only worth sending if they fit the
                                // conversation. News (type 5) is allowed to be a topic change.
                                let rating_context =
                                    recent_context_text(&message_db_clone, *channel_id, 6).await;
                                let rating_prompt = spontaneous_rating_prompt(
                                    message.trim(),
                                    &rating_context,
                                    interjection_type == 3,
                                );
                                match gemini.generate_content_no_media(&rating_prompt).await {
                                    Ok(rating_response) => {
                                        let rating =
                                            rating_response.trim().parse::<u8>().unwrap_or(5);
                                        info!(
                                            "Spontaneous interjection self-rated {}/10 (threshold: {})",
                                            rating, threshold
                                        );
                                        rating >= threshold
                                    }
                                    Err(e) => {
                                        error!("Error self-rating interjection: {:?}", e);
                                        false // Don't send if we can't rate
                                    }
                                }
                            } else {
                                true // No Gemini client, send anyway
                            };

                            // Whatever the model wrote is escaped here, at the one place
                            // spontaneous text is sent, so no interjection type can skip it
                            // (a name like "shining_teh_" would otherwise render as italics).
                            // Fact interjections (type 4) send, and escape, themselves.
                            let message = if should_send {
                                let names = recent_context_names(
                                    &message_db_clone,
                                    *channel_id,
                                    parsed_config.gemini_context_messages,
                                )
                                .await;
                                display_name::escape_names_in_text(&message, &names)
                            } else {
                                message
                            };

                            if !should_send {
                                info!(
                                    "Spontaneous interjection suppressed (below threshold {}): {}",
                                    threshold, message
                                );
                            } else if let Err(e) = channel_id.say(&http, message.clone()).await {
                                error!("Failed to send spontaneous interjection: {:?}", e);
                            } else {
                                info!(
                                    "Sent spontaneous interjection (type: {}): {}",
                                    interjection_type, message
                                );

                                // Mark the bot as the last speaker in this channel
                                fill_silence_manager
                                    .mark_bot_as_last_speaker(*channel_id)
                                    .await;

                                // Update the last activity time for this channel
                                fill_silence_manager
                                    .update_activity(*channel_id, bot_id)
                                    .await;
                            }
                        } else {
                            info!("Skipping empty spontaneous interjection");
                        }
                    }
                }

                // Sleep for a minute before checking again
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
        });
    }

    info!("Press Ctrl+C to stop the bot");

    // Get a handle to the shard manager for graceful shutdown
    let shard_manager = client.shard_manager.clone();

    // Spawn a task to listen for shutdown signals
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let mut sigterm =
                signal(SignalKind::terminate()).expect("Failed to register SIGTERM handler");
            let mut sigint =
                signal(SignalKind::interrupt()).expect("Failed to register SIGINT handler");

            tokio::select! {
                _ = sigterm.recv() => {
                    info!("Received SIGTERM, initiating graceful shutdown...");
                }
                _ = sigint.recv() => {
                    info!("Received SIGINT (Ctrl+C), initiating graceful shutdown...");
                }
            }
        }

        #[cfg(not(unix))]
        {
            tokio::signal::ctrl_c()
                .await
                .expect("Failed to listen for Ctrl+C");
            info!("Received Ctrl+C, initiating graceful shutdown...");
        }

        shard_manager.shutdown_all().await;
        info!("All shards shut down.");
    });

    // Start the client — this blocks until all shards are shut down
    if let Err(e) = client.start().await {
        error!("Client error: {:?}", e);
    }

    info!("Bot has shut down gracefully.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::spontaneous_rating_prompt;

    #[test]
    fn rating_prompt_includes_conversation_and_demands_relevance() {
        let prompt = spontaneous_rating_prompt(
            "That slide looks like it was designed by a committee.",
            "Queued: something about vaccines\nQueued: !frinkiac first you get the sugar",
            true,
        );
        assert!(prompt.contains("Recent conversation"));
        assert!(prompt.contains("Queued: something about vaccines"));
        assert!(prompt.contains("That slide looks like it was designed by a committee."));
        assert!(prompt.contains("rate it 4 or lower"));
    }

    #[test]
    fn rating_prompt_is_unchanged_without_context_or_for_news() {
        let plain = spontaneous_rating_prompt("A comment", "", true);
        assert!(!plain.contains("Recent conversation"));

        // News may legitimately change the subject, so no strict relevance rule.
        let news = spontaneous_rating_prompt("A news item", "Someone: hi", false);
        assert!(!news.contains("Recent conversation"));
        assert!(!news.contains("rate it 4 or lower"));
    }

    #[test]
    fn test_quiet_channels_configuration() {
        // Test that quiet channels are properly stored in the bot
        let quiet_channels = ["serious-discussion".to_string(), "work-chat".to_string()];

        // This test just verifies the data structure works
        assert_eq!(quiet_channels.len(), 2);
        assert!(quiet_channels.contains(&"serious-discussion".to_string()));
        assert!(quiet_channels.contains(&"work-chat".to_string()));
        assert!(!quiet_channels.contains(&"general".to_string()));
    }

    #[test]
    fn test_tokenize_quote_args_simple() {
        let tokens = super::Bot::tokenize_quote_args("-add -show mst3k -episode 101 hello there");
        assert_eq!(
            tokens,
            vec!["-add", "-show", "mst3k", "-episode", "101", "hello", "there"]
        );
    }

    #[test]
    fn help_fits_in_one_discord_message_and_lists_the_new_commands() {
        for include_imagine in [false, true] {
            let help = super::build_help_message(include_imagine);
            assert!(help.chars().count() <= 2000, "{}", help.chars().count());
            assert_eq!(help.contains("!imagine"), include_imagine);
            for command in [
                "!shows -add",
                "!episodes -show [show] - List",
                "!episodes -show [show] -episode [ep]",
                "!episodes -add",
                "!help quotes",
                "!quote -add",
            ] {
                assert!(help.contains(command), "help is missing {command}");
            }
            assert_eq!(help.matches("!shows - ").count(), 1);
        }
    }

    #[test]
    fn walkthrough_examples_are_real_commands() {
        use crate::masterlist::{args_text, parse_episodes, parse_shows, Command, QUOTES_HELP};
        let valid = |c: Command| !matches!(c, Command::Invalid(_));
        let shows = |s: &str| parse_shows(&super::Bot::tokenize_quote_args(args_text(s)));
        let episodes = |s: &str| parse_episodes(&super::Bot::tokenize_quote_args(args_text(s)));

        // Every example the walkthrough gives must actually be accepted.
        for example in ["!shows", "!shows -add \"Show Title\""] {
            assert!(QUOTES_HELP.contains(example), "walkthrough lost {example}");
            assert!(valid(shows(example)), "{example}");
        }
        for example in [
            "!episodes -show MST3K",
            "!episodes -show MST3K -episode 0101",
            "!episodes -add -show MST3K -episode 1001 \"Episode title\"",
        ] {
            assert!(QUOTES_HELP.contains(example), "walkthrough lost {example}");
            assert!(valid(episodes(example)), "{example}");
        }
        assert!(QUOTES_HELP.contains("!quote -add -show MST3K -episode 0101 \"The quote text\""));

        // The quote-fixing examples parse as the command they describe.
        use crate::quote_edit::{parse_edit_command, Command as Edit};
        let edit = |s: &str| parse_edit_command(&super::Bot::tokenize_quote_args(args_text(s)));
        for (example, expected) in [
            (
                "!quote -edit 1234 \"The corrected text\"",
                Edit::Edit {
                    id: 1234,
                    text: Some("The corrected text".into()),
                    show: None,
                    episode: None,
                },
            ),
            (
                "!quote -edit 1234 -show MST3K -episode 0102",
                Edit::Edit {
                    id: 1234,
                    text: None,
                    show: Some("MST3K".into()),
                    episode: Some("0102".into()),
                },
            ),
            ("!quote -undo 1234", Edit::Undo { id: 1234 }),
            ("!quote -history 1234", Edit::History { id: 1234 }),
        ] {
            assert!(QUOTES_HELP.contains(example), "walkthrough lost {example}");
            assert_eq!(edit(example), expected, "{example}");
        }

        // The examples inside the usage messages are valid too.
        assert!(valid(shows("!shows -add \"Space Ghost\"")));
        assert!(valid(episodes(
            "!episodes -add -show MST3K -episode 1001 \"Episode title\""
        )));
    }

    #[test]
    fn shows_and_episodes_commands_parse_from_raw_message_text() {
        use crate::masterlist::{args_text, parse_episodes, parse_shows, Command};
        let parse_e =
            |content: &str| parse_episodes(&super::Bot::tokenize_quote_args(args_text(content)));
        let parse_s =
            |content: &str| parse_shows(&super::Bot::tokenize_quote_args(args_text(content)));

        assert_eq!(parse_s("!shows"), Command::ListShows);
        assert_eq!(
            parse_s("!shows -add \"Space Ghost Coast to Coast\""),
            Command::AddShow {
                title: "Space Ghost Coast to Coast".into()
            }
        );
        // Unquoted words after -add are joined into the title.
        assert_eq!(
            parse_s("!shows -add Space Ghost"),
            Command::AddShow {
                title: "Space Ghost".into()
            }
        );
        assert_eq!(
            parse_e("!episodes -show \"Space Ghost\" -episode 101"),
            Command::CheckEpisode {
                show: "Space Ghost".into(),
                episode: "101".into()
            }
        );
        assert_eq!(
            parse_e("!episodes -add -show mst3k -episode 1001 The \"Big\" Pilot"),
            Command::AddEpisode {
                show: "mst3k".into(),
                episode: "1001".into(),
                title: "The Big Pilot".into()
            }
        );
        assert_eq!(
            parse_e("!Episodes -SHOW mst3k"),
            Command::ListEpisodes {
                show: "mst3k".into()
            }
        );
    }

    #[test]
    fn test_tokenize_quote_args_quoted_quote_text() {
        let tokens = super::Bot::tokenize_quote_args(
            "-add -show mst3k -episode 101 \"watch out for snakes\"",
        );
        assert_eq!(
            tokens,
            vec![
                "-add",
                "-show",
                "mst3k",
                "-episode",
                "101",
                "watch out for snakes"
            ]
        );
    }

    #[test]
    fn test_tokenize_quote_args_quoted_show() {
        let tokens = super::Bot::tokenize_quote_args(
            "-add -show \"Mystery Science Theater\" -episode 101 \"a quote\"",
        );
        assert_eq!(
            tokens,
            vec![
                "-add",
                "-show",
                "Mystery Science Theater",
                "-episode",
                "101",
                "a quote"
            ]
        );
    }

    #[test]
    fn test_tokenize_quote_args_extra_whitespace() {
        let tokens = super::Bot::tokenize_quote_args("  -show   mst3k    clown  ");
        assert_eq!(tokens, vec!["-show", "mst3k", "clown"]);
    }
}
