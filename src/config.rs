use anyhow::{Context as AnyhowContext, Result};
use serde::Deserialize;
use std::fs;
use std::path::Path;
use tracing::info;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_preprocess_config_content() {
        let input = r#"
# Test config
DiScOrD_ToKeN = "test_token"
BOT_NAME = "TestCrow"
MESSAGE_HISTORY_LIMIT = "5000"
"#;

        let processed = preprocess_config_content(input);
        println!("Processed content: {processed}");

        // Check that keys are converted to lowercase
        assert!(processed.contains("discord_token"));
        assert!(processed.contains("bot_name"));
        assert!(processed.contains("message_history_limit"));

        // Check that values are preserved
        assert!(processed.contains("\"test_token\""));
        assert!(processed.contains("\"TestCrow\""));
        assert!(processed.contains("\"5000\""));

        // Check that comments are preserved
        assert!(processed.contains("# Test config"));
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct Config {
    pub discord_token: String,
    pub followed_channel_name: Option<String>,
    pub followed_channel_id: Option<String>,
    pub followed_channel_names: Option<String>,
    pub followed_channel_ids: Option<String>,
    pub followed_server_name: Option<String>,
    pub bot_name: Option<String>,
    pub message_history_limit: Option<String>,
    pub db_trim_interval_secs: Option<String>,
    pub gemini_rate_limit_minute: Option<String>,
    pub gemini_rate_limit_day: Option<String>,
    pub gemini_image_rate_limit_minute: Option<String>,
    pub gemini_image_rate_limit_day: Option<String>,
    pub gemini_api_key: Option<String>,
    pub gemini_api_endpoint: Option<String>,
    pub gemini_prompt_wrapper: Option<String>,
    pub gemini_interjection_prompt: Option<String>,
    pub gemini_context_messages: Option<String>,
    pub gemini_log_prompts: Option<String>,
    pub gemini_personality_description: Option<String>,
    pub interjection_mst3k_probability: Option<String>,
    pub interjection_pondering_probability: Option<String>,
    pub interjection_ai_probability: Option<String>,
    pub interjection_fact_probability: Option<String>,
    pub interjection_news_probability: Option<String>,
    pub interjection_minimum_messages: Option<String>,
    pub fill_silence_enabled: Option<String>,
    pub fill_silence_start_hours: Option<String>,
    pub fill_silence_max_hours: Option<String>,
    pub interjection_channel_name: Option<String>,
    pub interjection_channel_id: Option<String>,
    pub interjection_channel_names: Option<String>,
    pub interjection_channel_ids: Option<String>,
    // thinking_message removed - only using typing indicator
    pub duckduckgo_search_enabled: Option<String>,
    pub conversation_followups: Option<String>,
    pub gif_web_search: Option<String>,
    pub db_host: Option<String>,
    pub db_name: Option<String>,
    pub db_user: Option<String>,
    pub db_password: Option<String>,
    pub gateway_bot_ids: Option<String>,
    pub imagine_channels: Option<String>,
    pub pollinations_api_key: Option<String>,
    pub together_api_key: Option<String>,
    pub cloudflare_account_id: Option<String>,
    pub cloudflare_api_token: Option<String>,
    pub quiet_channel_name: Option<String>,
    pub quiet_channel_id: Option<String>,
    pub quiet_channel_names: Option<String>,
    pub quiet_channel_ids: Option<String>,
    pub giphy_api_key: Option<String>,
    pub news_feeds: Option<String>,
}

pub fn load_config() -> Result<Config> {
    let config_path = Path::new("CrowConfig.toml");

    if config_path.exists() {
        let config_content =
            fs::read_to_string(config_path).context("Failed to read CrowConfig.toml")?;

        // Pre-process the config content to make keys case-insensitive
        let processed_content = preprocess_config_content(&config_content);

        let config: Config =
            toml::from_str(&processed_content).context("Failed to parse CrowConfig.toml")?;

        return Ok(config);
    }

    Err(anyhow::anyhow!(
        "Configuration file CrowConfig.toml not found"
    ))
}

// Helper function to make config keys case-insensitive
pub fn preprocess_config_content(content: &str) -> String {
    let mut processed = String::new();

    for line in content.lines() {
        let trimmed = line.trim();

        // Skip comments and empty lines
        if trimmed.starts_with('#') || trimmed.is_empty() {
            processed.push_str(line);
            processed.push('\n');
            continue;
        }

        // Check if this line contains a key-value pair
        if let Some(equals_pos) = trimmed.find('=') {
            let key = &trimmed[..equals_pos].trim();
            let value = &trimmed[equals_pos..];

            // Convert key to lowercase
            let lowercase_key = key.to_lowercase();
            processed.push_str(&lowercase_key);
            processed.push_str(value);
        } else {
            // Not a key-value pair, keep as is (section headers, etc.)
            processed.push_str(line);
        }

        processed.push('\n');
    }

    processed
}

/// Parsed configuration values with proper types
#[derive(Debug, Clone)]
pub struct ParsedConfig {
    pub bot_name: String,
    pub message_history_limit: usize,
    pub db_trim_interval: u64,
    pub gemini_rate_limit_minute: u32,
    pub gemini_rate_limit_day: u32,
    pub gemini_image_rate_limit_minute: u32,
    pub gemini_image_rate_limit_day: u32,
    pub gateway_bot_ids: Vec<u64>,
    pub duckduckgo_search_enabled: bool,
    pub conversation_followups: bool,
    pub gif_web_search: bool,
    pub gemini_context_messages: usize,
    pub interjection_mst3k_probability: f64,
    pub interjection_pondering_probability: f64,
    pub interjection_ai_probability: f64,
    pub imagine_channels: Vec<String>,
    pub interjection_news_probability: f64,
    pub interjection_minimum_messages: usize,
    pub fill_silence_enabled: bool,
    pub fill_silence_start_hours: f64,
    pub fill_silence_max_hours: f64,
    pub quiet_channels: Vec<String>,
    pub giphy_api_key: Option<String>,
}

pub fn parse_config(config: &Config) -> ParsedConfig {
    // Get the bot name
    let bot_name = config
        .bot_name
        .clone()
        .unwrap_or_else(|| "Crow".to_string());
    info!("Bot name set to: {}", bot_name);

    // Get the message history limit
    let message_history_limit = config
        .message_history_limit
        .as_ref()
        .and_then(|limit| limit.parse::<usize>().ok())
        .unwrap_or(10000);

    info!("Message history limit set to {}", message_history_limit);

    // Get database trim interval (default: 1 hour)
    let db_trim_interval = config
        .db_trim_interval_secs
        .as_ref()
        .and_then(|interval| interval.parse::<u64>().ok())
        .unwrap_or(3600); // Default: 1 hour

    info!("Database trim interval set to {} seconds", db_trim_interval);

    // Get Gemini API rate limits
    let gemini_rate_limit_minute = config
        .gemini_rate_limit_minute
        .as_ref()
        .and_then(|limit| limit.parse::<u32>().ok())
        .unwrap_or(15); // Default: 15 calls per minute (Gemini 3.1 Flash Lite free tier)

    let gemini_rate_limit_day = config
        .gemini_rate_limit_day
        .as_ref()
        .and_then(|limit| limit.parse::<u32>().ok())
        .unwrap_or(500); // Default: 500 calls per day (Gemini 3.1 Flash Lite free tier)

    info!(
        "Gemini API rate limits set to {} calls per minute and {} calls per day",
        gemini_rate_limit_minute, gemini_rate_limit_day
    );

    // Get Gemini Image API rate limits (separate from text API)
    let gemini_image_rate_limit_minute = config
        .gemini_image_rate_limit_minute
        .as_ref()
        .and_then(|limit| limit.parse::<u32>().ok())
        .unwrap_or(5); // Default: 5 calls per minute (conservative for Imagen 4)

    let gemini_image_rate_limit_day = config
        .gemini_image_rate_limit_day
        .as_ref()
        .and_then(|limit| limit.parse::<u32>().ok())
        .unwrap_or(25); // Default: 25 calls per day (Imagen 4 free tier)

    info!(
        "Gemini Image API rate limits set to {} calls per minute and {} calls per day",
        gemini_image_rate_limit_minute, gemini_image_rate_limit_day
    );

    // Parse gateway bot IDs
    let gateway_bot_ids = config
        .gateway_bot_ids
        .as_ref()
        .map(|ids_str| {
            ids_str
                .split(',')
                .filter_map(|id_str| {
                    let trimmed = id_str.trim();
                    match trimmed.parse::<u64>() {
                        Ok(id) => Some(id),
                        Err(_) => {
                            info!("Invalid gateway bot ID: {}", trimmed);
                            None
                        }
                    }
                })
                .collect::<Vec<u64>>()
        })
        .unwrap_or_default();

    if !gateway_bot_ids.is_empty() {
        info!(
            "Will respond to {} gateway bots: {:?}",
            gateway_bot_ids.len(),
            gateway_bot_ids
        );
    } else {
        info!("No gateway bots configured, will ignore all bot messages");
    }

    // Parse DuckDuckGo search enabled flag (default: true for backward compatibility)
    let duckduckgo_search_enabled = config
        .duckduckgo_search_enabled
        .as_ref()
        .map(|enabled| match enabled.to_lowercase().as_str() {
            "false" | "0" | "no" | "disabled" | "off" => false,
            "true" | "1" | "yes" | "enabled" | "on" => true,
            _ => {
                info!(
                    "Invalid duckduckgo_search_enabled value: {}, defaulting to enabled",
                    enabled
                );
                true
            }
        })
        .unwrap_or(true); // Default to enabled for backward compatibility

    // Answer replies to the bot that don't use its name (default: on)
    let conversation_followups = config
        .conversation_followups
        .as_ref()
        .map(|enabled| match enabled.to_lowercase().as_str() {
            "false" | "0" | "no" | "disabled" | "off" => false,
            "true" | "1" | "yes" | "enabled" | "on" => true,
            _ => {
                info!(
                    "Invalid conversation_followups value: {}, defaulting to enabled",
                    enabled
                );
                true
            }
        })
        .unwrap_or(true);

    // Search the web for GIFs when Giphy has nothing (default: on)
    let gif_web_search = config
        .gif_web_search
        .as_ref()
        .map(|enabled| match enabled.to_lowercase().as_str() {
            "false" | "0" | "no" | "disabled" | "off" => false,
            "true" | "1" | "yes" | "enabled" | "on" => true,
            _ => {
                info!(
                    "Invalid gif_web_search value: {}, defaulting to enabled",
                    enabled
                );
                true
            }
        })
        .unwrap_or(true);

    // Parse number of context messages to include in Gemini API calls
    let gemini_context_messages = config
        .gemini_context_messages
        .as_ref()
        .and_then(|count| count.parse::<usize>().ok())
        .unwrap_or(5); // Default: 5 messages

    info!(
        "Gemini API context messages set to {}",
        gemini_context_messages
    );

    // Parse interjection probabilities
    let interjection_mst3k_probability = config
        .interjection_mst3k_probability
        .as_ref()
        .and_then(|prob| prob.parse::<f64>().ok())
        .unwrap_or(0.005); // Default: 0.5% chance (1 in 200)

    let interjection_pondering_probability = config
        .interjection_pondering_probability
        .as_ref()
        .and_then(|prob| prob.parse::<f64>().ok())
        .unwrap_or(0.005); // Default: 0.5% chance (1 in 200)

    let interjection_ai_probability = config
        .interjection_ai_probability
        .as_ref()
        .and_then(|prob| prob.parse::<f64>().ok())
        .unwrap_or(0.005); // Default: 0.5% chance (1 in 200)

    info!(
        "Interjection probabilities: MST3K: {}, Pondering: {}, AI: {}",
        interjection_mst3k_probability,
        interjection_pondering_probability,
        interjection_ai_probability
    );

    // Parse news interjection probability
    let interjection_news_probability = config
        .interjection_news_probability
        .as_ref()
        .and_then(|prob| prob.parse::<f64>().ok())
        .unwrap_or(0.005); // Default: 0.5% chance (1 in 200)

    // Parse minimum messages between interjections
    let interjection_minimum_messages = config
        .interjection_minimum_messages
        .as_ref()
        .and_then(|msgs| msgs.parse::<usize>().ok())
        .unwrap_or(7); // Default: 7 messages from others before interjecting

    // Parse fill silence configuration
    let fill_silence_enabled = config
        .fill_silence_enabled
        .as_ref()
        .map(|enabled| match enabled.to_lowercase().as_str() {
            "false" | "0" | "no" | "disabled" | "off" => false,
            "true" | "1" | "yes" | "enabled" | "on" => true,
            _ => {
                info!(
                    "Invalid fill_silence_enabled value: {}, defaulting to enabled",
                    enabled
                );
                true
            }
        })
        .unwrap_or(true); // Default to enabled

    let fill_silence_start_hours = config
        .fill_silence_start_hours
        .as_ref()
        .and_then(|hours| hours.parse::<f64>().ok())
        .unwrap_or(1.0); // Default: 1 hour

    let fill_silence_max_hours = config
        .fill_silence_max_hours
        .as_ref()
        .and_then(|hours| hours.parse::<f64>().ok())
        .unwrap_or(12.0); // Default: 12 hours

    info!(
        "Fill silence feature is {}",
        if fill_silence_enabled {
            "enabled"
        } else {
            "disabled"
        }
    );
    if fill_silence_enabled {
        info!(
            "Fill silence configuration: Start increasing after {} hours, reach 100% at {} hours",
            fill_silence_start_hours, fill_silence_max_hours
        );
    }

    // Parse imagine channels
    let imagine_channels = config
        .imagine_channels
        .as_ref()
        .map(|channels_str| {
            channels_str
                .split(',')
                .map(|channel| channel.trim().to_string())
                .filter(|channel| !channel.is_empty())
                .collect::<Vec<String>>()
        })
        .unwrap_or_default();

    if !imagine_channels.is_empty() {
        info!(
            "Image generation restricted to channels: {:?}",
            imagine_channels
        );
    } else {
        info!("Image generation allowed in all channels");
    }

    // Parse quiet channels configuration (names and IDs)
    let mut quiet_channels = config
        .quiet_channel_names
        .as_ref()
        .or(config.quiet_channel_name.as_ref())
        .map(|names| {
            names
                .split(',')
                .map(|channel| channel.trim().to_string())
                .filter(|channel| !channel.is_empty())
                .collect::<Vec<String>>()
        })
        .unwrap_or_default();

    // Add quiet channel IDs to the list
    let quiet_channel_ids = config
        .quiet_channel_ids
        .as_ref()
        .or(config.quiet_channel_id.as_ref())
        .map(|ids| {
            ids.split(',')
                .map(|id| id.trim().to_string())
                .filter(|id| !id.is_empty())
                .collect::<Vec<String>>()
        })
        .unwrap_or_default();

    quiet_channels.extend(quiet_channel_ids);

    if !quiet_channels.is_empty() {
        info!(
            "Quiet channels configured (bot will only respond when directly addressed): {:?}",
            quiet_channels
        );
    } else {
        info!("No quiet channels configured - bot will respond normally in all channels");
    }

    info!(
        "DuckDuckGo search feature is {}",
        if duckduckgo_search_enabled {
            "enabled"
        } else {
            "disabled"
        }
    );

    ParsedConfig {
        bot_name,
        message_history_limit,
        db_trim_interval,
        gemini_rate_limit_minute,
        gemini_rate_limit_day,
        gemini_image_rate_limit_minute,
        gemini_image_rate_limit_day,
        gateway_bot_ids,
        duckduckgo_search_enabled,
        conversation_followups,
        gif_web_search,
        gemini_context_messages,
        interjection_mst3k_probability,
        interjection_pondering_probability,
        interjection_ai_probability,
        imagine_channels,
        interjection_news_probability,
        interjection_minimum_messages,
        fill_silence_enabled,
        fill_silence_start_hours,
        fill_silence_max_hours,
        quiet_channels,
        giphy_api_key: config.giphy_api_key.clone(),
    }
}
