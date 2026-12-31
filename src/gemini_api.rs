use crate::prompt_templates::PromptTemplates;
use crate::rate_limiter::RateLimiter;
use anyhow::Result;
use chrono::{DateTime, Utc};
use rand::RngExt;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::{error, info};

#[derive(Clone)]
pub struct GeminiClient {
    api_key: String,
    api_endpoint: String,
    /// Secondary model endpoint tried only if the primary is persistently
    /// unavailable after all retries (makes "trouble thinking" a last resort).
    fallback_endpoint: String,
    pub http_client: reqwest::Client,
    prompt_templates: PromptTemplates,
    rate_limiter: RateLimiter,
    image_rate_limiter: RateLimiter,
    #[allow(dead_code)]
    context_messages: usize,
    log_prompts: bool,
    // Track when image generation quota was exhausted
    image_quota_exhausted_until: Arc<Mutex<Option<DateTime<Utc>>>>,
    /// Bot's own name, used to keep its own posts out of the media context.
    bot_name: String,
    /// Downloaded context media, so the same image isn't re-fetched per request.
    media_cache: crate::media_utils::MediaCache,
}

/// Configuration for creating a GeminiClient
#[derive(Debug, Clone)]
pub struct GeminiConfig {
    pub api_key: String,
    pub api_endpoint: Option<String>,
    pub prompt_wrapper: Option<String>,
    pub bot_name: String,
    pub rate_limit_minute: u32,
    pub rate_limit_day: u32,
    pub image_rate_limit_minute: u32,
    pub image_rate_limit_day: u32,
    pub context_messages: usize,
    pub log_prompts: bool,
    pub personality_description: Option<String>,
}

/// A selected response plus the other generated options, ordered by how they
/// should be preferred if the selected one can't be used.
#[derive(Debug, Clone)]
pub struct ResponseChoice {
    pub selected: String,
    pub alternatives: Vec<String>,
}

/// Option indices in fallback-preference order. This mirrors the selection
/// weighting (option #2 first, then #3, then the rest in order).
fn preference_order(len: usize) -> Vec<usize> {
    [1usize, 2]
        .into_iter()
        .chain((0..len).filter(|&i| i != 1 && i != 2))
        .filter(|&i| i < len)
        .collect()
}

/// Did Gemini reject the request as invalid (HTTP 400)? That is how it
/// reports media it can't process, so a request carrying optional context
/// media is worth retrying without it.
fn is_bad_request(e: &anyhow::Error) -> bool {
    e.to_string().starts_with("Gemini API returned 400 ")
}

impl GeminiClient {
    pub fn new(config: GeminiConfig) -> Self {
        // Default endpoint for Gemini API
        let default_endpoint = "https://generativelanguage.googleapis.com/v1beta/models/gemini-3.5-flash-lite:generateContent".to_string();

        // Resolve the primary endpoint (config override or default).
        let api_endpoint = config.api_endpoint.unwrap_or(default_endpoint);

        // Derive a fallback endpoint on a DIFFERENT model, tried only if the
        // primary is persistently unavailable. Using a different model means a
        // provider-side issue with one model doesn't block the bot entirely.
        let fallback_model = "gemini-3.6-flash";
        let fallback_endpoint = if api_endpoint.contains(fallback_model) {
            // Primary already is the fallback model; use flash-lite as the alt.
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-3.5-flash-lite:generateContent".to_string()
        } else if let Some(idx) = api_endpoint.rfind("/models/") {
            // Swap the model path segment, preserving the :method suffix.
            let after = &api_endpoint[idx + "/models/".len()..];
            let method = after
                .rfind(':')
                .map(|c| &after[c..])
                .unwrap_or(":generateContent");
            format!(
                "{}/models/{}{}",
                &api_endpoint[..idx],
                fallback_model,
                method
            )
        } else {
            format!("https://generativelanguage.googleapis.com/v1beta/models/{fallback_model}:generateContent")
        };

        // Create prompt templates with custom personality if provided
        let bot_name = config.bot_name.clone();
        let mut prompt_templates = PromptTemplates::new_with_custom_personality(
            config.bot_name.clone(),
            config.personality_description,
        );

        // If a custom prompt wrapper is provided, set it as the general response template
        if let Some(wrapper) = config.prompt_wrapper {
            prompt_templates.set_template("general_response", &wrapper);
        }

        // Create rate limiter for text generation with persistence
        let rate_limiter = RateLimiter::new_with_persistence(
            config.rate_limit_minute,
            config.rate_limit_day,
            "gemini_text_quota".to_string(),
        );

        // Create separate rate limiter for image generation with persistence
        let image_rate_limiter = RateLimiter::new_with_persistence(
            config.image_rate_limit_minute,
            config.image_rate_limit_day,
            "gemini_image_quota".to_string(),
        );

        Self {
            api_key: config.api_key,
            api_endpoint,
            fallback_endpoint,
            http_client: reqwest::Client::builder()
                .user_agent("Mozilla/5.0 (compatible; CrowBot/1.0; +https://github.com/mwstowe/crowtdiscordbot)")
                .build()
                .unwrap_or_else(|_| reqwest::Client::new()),
            prompt_templates,
            rate_limiter,
            image_rate_limiter,
            context_messages: config.context_messages,
            log_prompts: config.log_prompts,
            image_quota_exhausted_until: Arc::new(Mutex::new(None)),
            bot_name,
            media_cache: crate::media_utils::MediaCache::default(),
        }
    }

    /// Get a reference to the HTTP client
    pub fn http_client(&self) -> &reqwest::Client {
        &self.http_client
    }

    /// Ask the text model for a JSON answer matching `schema` (Gemini structured output).
    ///
    /// Meant for optional refinements, so it fails fast: one attempt, a caller-chosen
    /// timeout, and the shared text rate limiter is checked without waiting. Callers are
    /// expected to fall back to a non-AI result on any error.
    pub async fn generate_structured_json(
        &self,
        prompt: &str,
        schema: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value> {
        self.rate_limiter.check().await?;

        if self.log_prompts {
            info!("Gemini API Structured Prompt: {}", prompt);
        }

        let request_body = structured_request_body(prompt, schema);

        let response = self
            .http_client
            .post(&self.api_endpoint)
            .header("x-goog-api-key", &self.api_key)
            .json(&request_body)
            .timeout(timeout)
            .send()
            .await?;
        self.rate_limiter.record_request().await;

        let status = response.status();
        let body: serde_json::Value = response.json().await?;
        parse_structured_response(status.is_success(), &body)
    }

    /// Get API quota usage statistics
    pub async fn get_quota_stats(&self) -> (String, String, String) {
        // Get text API usage
        let (text_min_used, text_min_limit, text_day_used, text_day_limit) =
            self.rate_limiter.get_usage_stats().await;
        let text_quota = format!(
            "{}/{} per minute, {}/{} per day",
            text_min_used, text_min_limit, text_day_used, text_day_limit
        );

        // Get image API usage
        let (img_min_used, img_min_limit, img_day_used, img_day_limit) =
            self.image_rate_limiter.get_usage_stats().await;
        let image_quota = format!(
            "{}/{} per minute, {}/{} per day",
            img_min_used, img_min_limit, img_day_used, img_day_limit
        );

        // Get image quota exhaustion status
        let image_status = if self.is_image_quota_exhausted().await {
            let quota_lock = self.image_quota_exhausted_until.lock().await;
            if let Some(exhausted_until) = *quota_lock {
                format!(
                    "Exhausted until {}",
                    exhausted_until.format("%Y-%m-%d %H:%M UTC")
                )
            } else {
                "Exhausted".to_string()
            }
        } else {
            "Available".to_string()
        };

        (text_quota, image_quota, image_status)
    }

    // Check if image generation is currently blocked due to quota exhaustion
    pub async fn is_image_quota_exhausted(&self) -> bool {
        let quota_lock = self.image_quota_exhausted_until.lock().await;
        if let Some(exhausted_until) = *quota_lock {
            let now = Utc::now();
            if now < exhausted_until {
                return true;
            }
        }
        false
    }

    // Get a reference to the prompt templates
    pub fn prompt_templates(&self) -> &PromptTemplates {
        &self.prompt_templates
    }

    // Get a mutable reference to the prompt templates
    #[allow(dead_code)]
    pub fn prompt_templates_mut(&mut self) -> &mut PromptTemplates {
        &mut self.prompt_templates
    }

    // Generate a response with conversation context
    pub async fn generate_response_with_context(
        &self,
        prompt: &str,
        user_name: &str,
        context_messages: &[(String, String, String)],
        user_pronouns: Option<&str>,
    ) -> Result<String> {
        // Convert to the new format with pronouns
        let context_with_pronouns: Vec<(String, String, Option<String>, String)> = context_messages
            .iter()
            .map(|(author, display_name, content)| {
                let pronouns = crate::utils::extract_pronouns(display_name);
                (
                    author.clone(),
                    display_name.clone(),
                    pronouns,
                    content.clone(),
                )
            })
            .collect();

        self.generate_response_with_context_and_pronouns(
            prompt,
            user_name,
            &context_with_pronouns,
            user_pronouns,
        )
        .await
    }

    // Generate multiple responses with context and select one randomly
    pub async fn generate_best_response_with_context_and_pronouns(
        &self,
        prompt: &str,
        user_name: &str,
        context_messages: &[(String, String, Option<String>, String)],
        user_pronouns: Option<&str>,
        should_respond: bool,
    ) -> Result<Option<String>> {
        Ok(self
            .generate_best_response_with_alternatives(
                prompt,
                user_name,
                context_messages,
                user_pronouns,
                should_respond,
            )
            .await?
            .map(|choice| choice.selected))
    }

    /// Same as `generate_best_response_with_context_and_pronouns`, but also
    /// returns the options that weren't selected. Callers whose selected option
    /// turns out to be unusable (e.g. a GIF request that finds no good match)
    /// can fall back to an alternative instead of sending nothing.
    pub async fn generate_best_response_with_alternatives(
        &self,
        prompt: &str,
        user_name: &str,
        context_messages: &[(String, String, Option<String>, String)],
        user_pronouns: Option<&str>,
        should_respond: bool,
    ) -> Result<Option<ResponseChoice>> {
        // Create a modified prompt that asks for multiple responses
        let pass_instruction = if should_respond {
            "You MUST respond — do not pass. If you're stuck, respond with 'GIF: [search term]' for a reaction GIF instead. Generate at least 3 options."
        } else {
            "If you decide not to respond at all, just respond with 'PASS'."
        };
        let multi_response_prompt = format!(
            "{}\n\nIMPORTANT: You are responding to {user_name}. Do not address anyone else by name unless directly relevant to your response.\n\nGenerate exactly 3-5 different response options, each on a separate line starting with 'OPTION:'. Make each response unique in tone and approach while staying in character. Make your responses about 10% funnier than usual - add wit, unexpected turns, or clever observations. {pass_instruction}",
            prompt
        );

        match self
            .generate_response_with_context_and_pronouns(
                &multi_response_prompt,
                user_name,
                context_messages,
                user_pronouns,
            )
            .await
        {
            Ok(response) => {
                let trimmed = response.trim();

                // Check if the AI decided to pass
                if trimmed.to_lowercase() == "pass" {
                    return Ok(None);
                }

                // Parse the response options
                let options: Vec<String> = trimmed
                    .lines()
                    .filter_map(|line| {
                        let line = line.trim();
                        if line.starts_with("OPTION:") {
                            let option = line.strip_prefix("OPTION:").unwrap_or(line).trim();
                            if !option.is_empty() && option.to_lowercase() != "pass" {
                                Some(option.to_string())
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    })
                    .collect();

                if options.is_empty() {
                    // Fallback: use the original response if no options were parsed
                    if should_respond {
                        Ok(Some(ResponseChoice {
                            selected: trimmed.to_string(),
                            alternatives: Vec::new(),
                        }))
                    } else {
                        Ok(None)
                    }
                } else {
                    // Weighted selection: option #2 = 75%, option #3 = 15%, rest split remaining 10%
                    let rand_val = rand::rng().random_range(0.0..1.0);
                    let selected_idx = if options.len() >= 2 && rand_val < 0.75 {
                        // 75% chance: select option #2 (index 1)
                        1
                    } else if options.len() >= 3 && rand_val < 0.90 {
                        // 15% chance: select option #3 (index 2)
                        2
                    } else {
                        // 10% chance: select from remaining options (excluding #2 and #3)
                        let remaining: Vec<usize> =
                            (0..options.len()).filter(|&i| i != 1 && i != 2).collect();
                        if remaining.is_empty() {
                            // Fallback if only 1-2 options exist
                            rand::rng().random_range(0..options.len())
                        } else {
                            remaining[rand::rng().random_range(0..remaining.len())]
                        }
                    };

                    let selected = &options[selected_idx];
                    if should_respond {
                        let alternatives = preference_order(options.len())
                            .into_iter()
                            .filter(|&i| i != selected_idx)
                            .map(|i| options[i].clone())
                            .collect();
                        Ok(Some(ResponseChoice {
                            selected: selected.clone(),
                            alternatives,
                        }))
                    } else {
                        Ok(None)
                    }
                }
            }
            Err(e) => Err(e),
        }
    }

    // New function that accepts context messages with pronouns
    pub async fn generate_response_with_context_and_pronouns(
        &self,
        prompt: &str,
        user_name: &str,
        context_messages: &[(String, String, Option<String>, String)],
        _user_pronouns: Option<&str>,
    ) -> Result<String> {
        // Check if the prompt already contains context placeholder (meaning it's a template
        // that needs format_custom) or if it's already fully formatted (preformatted=true
        // means it already has personality/context baked in and should not be re-wrapped)
        let has_context_placeholder = prompt.contains("{context}");

        // Format the context messages
        let context = if !context_messages.is_empty() {
            // Get the messages in chronological order (oldest first)
            // The database query returns newest first, so we need to reverse
            let mut chronological_messages = context_messages.to_owned();
            chronological_messages.reverse();

            // Format each message as "DisplayName (pronouns): Message" using the display_name field
            // If display_name is empty, fall back to author name
            let formatted_messages = chronological_messages
                .iter()
                .map(|(author, display_name, pronouns, msg)| {
                    let name_to_use = if !display_name.is_empty() {
                        display_name
                    } else {
                        author
                    };

                    // Mark the bot's own previous messages so the model never
                    // addresses or replies to itself.
                    let is_self =
                        name_to_use.eq_ignore_ascii_case(self.prompt_templates.bot_name());
                    if is_self {
                        format!("{name_to_use} (you): {msg}")
                    } else if let Some(pronouns) = pronouns {
                        format!("{name_to_use} ({pronouns}): {msg}")
                    } else {
                        format!("{name_to_use}: {msg}")
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");

            info!(
                "Using context for response generation: {} messages",
                context_messages.len()
            );
            formatted_messages
        } else if has_context_placeholder {
            // If the prompt already contains context placeholder but we have no messages,
            // use an empty string to avoid adding "No context available"
            info!("No database context available, but prompt contains context placeholder");
            "".to_string()
        } else {
            info!(
                "No context available for response generation to user: {}",
                user_name
            );
            "No context available.".to_string()
        };

        // Format the prompt using the wrapper or custom template
        let formatted_prompt = if has_context_placeholder {
            // If the prompt already contains {context}, use it as a custom template
            let mut values = HashMap::new();
            values.insert("context".to_string(), context);
            self.prompt_templates.format_custom(prompt, &values)
        } else {
            // Otherwise use the standard general response template
            self.prompt_templates
                .format_general_response(prompt, user_name, &context)
        };

        // Collect candidate names (addressed user + all context display names)
        // so we can escape markdown in any names the model echoes back.
        let mut candidate_names: Vec<String> = Vec::new();
        if !user_name.is_empty() {
            candidate_names.push(user_name.to_string());
        }
        for (author, display_name, _pronouns, _msg) in context_messages {
            if !display_name.is_empty() {
                candidate_names.push(display_name.clone());
            } else if !author.is_empty() {
                candidate_names.push(author.clone());
            }
        }

        let response = self.generate_content(&formatted_prompt).await?;
        Ok(crate::display_name::escape_names_in_text(
            &response,
            &candidate_names,
        ))
    }

    // Generate content with a raw prompt and retry on overload errors.
    // Automatically detects image/video URLs in context and upgrades to multimodal.
    // Media from the bot itself and stale media are excluded (see MediaContextPolicy).
    pub async fn generate_content(&self, prompt: &str) -> Result<String> {
        // Check if the prompt contains embedded media URLs from context
        let policy = crate::media_utils::MediaContextPolicy::standard(&self.bot_name);
        let context_media = crate::media_utils::fetch_media_from_context(
            &self.http_client,
            &self.media_cache,
            prompt,
            3,
            &policy,
        )
        .await;

        // Always strip the raw CDN URLs from the text, whether or not any media
        // ended up attached: the model should see "[Image: name]", not signed links.
        let clean_prompt = crate::media_utils::strip_media_urls_from_context(prompt);

        if !context_media.is_empty() {
            info!(
                "Auto-upgrading to multimodal: found {} media items in context",
                context_media.len()
            );
            return match self
                .generate_content_with_media(&clean_prompt, &context_media, &[])
                .await
            {
                // Context media is optional. If Gemini rejects the request because
                // of it (e.g. "Unable to process input image"), answer without it
                // rather than failing the whole reply.
                Err(e) if is_bad_request(&e) => {
                    error!(
                        "Gemini rejected the request with context media; retrying without it: {}",
                        e
                    );
                    self.try_text_endpoints(&clean_prompt).await
                }
                other => other,
            };
        }

        self.try_text_endpoints(&clean_prompt).await
    }

    /// Like `generate_content`, but never attaches context media. Used for
    /// spontaneous (fill-silence) interjections, where the context is stale by
    /// definition and an old image would otherwise become the thing commented on.
    pub async fn generate_content_no_media(&self, prompt: &str) -> Result<String> {
        let clean_prompt = crate::media_utils::strip_media_urls_from_context(prompt);
        self.try_text_endpoints(&clean_prompt).await
    }

    /// Try the primary text endpoint; if it fails with a transient/last-resort
    /// error (transport, overload, 503, or exhausted RECITATION — all surfaced
    /// as SILENT_ERROR), fall back once to a different model before giving up.
    /// Deliberate blocks (SAFETY) and billing errors are returned as-is.
    async fn try_text_endpoints(&self, prompt: &str) -> Result<String> {
        match self
            .generate_content_text_only(prompt, &self.api_endpoint)
            .await
        {
            Ok(text) => Ok(text),
            Err(e) => {
                let es = e.to_string();
                // Only fall back for transient/exhausted-retry failures. Don't
                // fall back for safety blocks or billing limits (same outcome).
                let should_fallback = es.contains("SILENT_ERROR")
                    && !es.contains("BILLING_ERROR")
                    && self.fallback_endpoint != self.api_endpoint;
                if should_fallback {
                    info!(
                        "Primary model failed ({}); trying fallback model at {}",
                        es, self.fallback_endpoint
                    );
                    match self
                        .generate_content_text_only(prompt, &self.fallback_endpoint)
                        .await
                    {
                        Ok(text) => {
                            info!("Fallback model succeeded");
                            Ok(text)
                        }
                        Err(fe) => {
                            error!("Fallback model also failed: {}", fe);
                            Err(fe)
                        }
                    }
                } else {
                    Err(e)
                }
            }
        }
    }

    // Text-only content generation with retry on overload/network errors
    async fn generate_content_text_only(&self, prompt: &str, endpoint: &str) -> Result<String> {
        // Maximum number of retries
        const MAX_RETRIES: usize = 5;

        // Initial delay in seconds (doubled each retry — exponential backoff).
        // Kept short since these are interactive responses.
        let mut delay_secs = 2;

        // Try up to MAX_RETRIES times
        for attempt in 1..=MAX_RETRIES {
            // Check rate limits but don't record yet — only record after successful send
            self.rate_limiter.check().await?;

            // Log the prompt if enabled
            if self.log_prompts {
                info!("Gemini API Prompt: {}", prompt);
            }

            // Prepare the request body
            let request_body = serde_json::json!({
                "contents": [{
                    "parts": [{
                        "text": prompt
                    }]
                }]
            });

            // Make the API call. Network/transport errors (connection reset,
            // DNS, timeout) are transient — retry them rather than failing the
            // whole request, which would surface "trouble thinking" to users.
            let response = match self
                .http_client
                .post(endpoint)
                .header("x-goog-api-key", &self.api_key)
                .json(&request_body)
                .timeout(Duration::from_secs(30))
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!(
                        "Gemini API request transport error (attempt {}/{}): {}",
                        attempt,
                        MAX_RETRIES,
                        e
                    );
                    if attempt < MAX_RETRIES {
                        tokio::time::sleep(Duration::from_secs(delay_secs)).await;
                        delay_secs *= 2;
                        continue;
                    }
                    return Err(anyhow::anyhow!(
                        "SILENT_ERROR: Gemini API transport error after {} retries: {}",
                        MAX_RETRIES,
                        e
                    ));
                }
            };

            // Request was sent successfully — record it for rate limiting
            self.rate_limiter.record_request().await;

            // Check HTTP status before parsing JSON
            let status = response.status();
            if !status.is_success() && status != reqwest::StatusCode::OK {
                let error_text = response
                    .text()
                    .await
                    .unwrap_or_else(|_| "<no body>".to_string());
                if status == reqwest::StatusCode::TOO_MANY_REQUESTS
                    || status == reqwest::StatusCode::SERVICE_UNAVAILABLE
                    || status == reqwest::StatusCode::INTERNAL_SERVER_ERROR
                {
                    // Retryable error
                    tracing::warn!(
                        "Gemini API returned {} (attempt {}): {}",
                        status,
                        attempt,
                        &error_text[..error_text.len().min(200)]
                    );
                    if attempt < MAX_RETRIES {
                        tokio::time::sleep(Duration::from_secs(delay_secs)).await;
                        delay_secs *= 2;
                        continue;
                    }
                    return Err(anyhow::anyhow!(
                        "Gemini API returned {} after {} retries",
                        status,
                        MAX_RETRIES
                    ));
                }
                return Err(anyhow::anyhow!(
                    "Gemini API returned {}: {}",
                    status,
                    &error_text[..error_text.len().min(500)]
                ));
            }

            // Parse the response
            let response_json: serde_json::Value = response.json().await?;

            // Log the full raw response if logging is enabled
            if self.log_prompts {
                if let Ok(pretty_json) = serde_json::to_string_pretty(&response_json) {
                    info!("Gemini API Raw Response: {}", pretty_json);
                } else {
                    info!("Gemini API Raw Response: {}", response_json);
                }
            }

            // Check for error in response
            if let Some(error) = response_json.get("error") {
                let error_message = error
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("Unknown API error");
                let error_code = error.get("code").and_then(|c| c.as_u64()).unwrap_or(0);

                // Check for billing/spending cap errors - return a friendly message
                if error_message.contains("spending cap")
                    || error_message.contains("BillingHardLimit")
                {
                    error!(
                        "Gemini API billing error (code {}): {}",
                        error_code, error_message
                    );
                    return Err(anyhow::anyhow!(
                        "BILLING_ERROR: The Gemini API quota or billing limit has been reached. The bot will continue working once the limit resets."
                    ));
                }

                // Check if this is a retryable error
                if error_message.contains("overloaded")
                    || error_message.contains("try again later")
                    || (error_code == 500 && error_message.contains("Internal error encountered"))
                {
                    if attempt < MAX_RETRIES {
                        // Log that we're retrying
                        info!(
                            "Gemini API retryable error (attempt {}/{}): {} (code {}), retrying in {} seconds...",
                            attempt, MAX_RETRIES, error_message, error_code, delay_secs
                        );

                        // Wait before retrying
                        tokio::time::sleep(Duration::from_secs(delay_secs)).await;

                        // Double the delay for next attempt (exponential backoff)
                        delay_secs *= 2;

                        // Continue to the next retry attempt
                        continue;
                    } else {
                        // If we've exhausted retries, return a special error
                        // that callers can check for to avoid showing error messages to users
                        error!(
                            "Gemini API retryable error, maximum retries ({}) exceeded: {} (code {})",
                            MAX_RETRIES, error_message, error_code
                        );
                        return Err(anyhow::anyhow!(
                            "SILENT_ERROR: Gemini API retryable error after {} retries: {}",
                            MAX_RETRIES,
                            error_message
                        ));
                    }
                }

                // If it's not a retryable error, return the error
                error!("Gemini API error (code {}): {}", error_code, error_message);
                return Err(anyhow::anyhow!("Gemini API error: {}", error_message));
            }

            // Check for finish reason
            if let Some(candidates) = response_json.get("candidates") {
                if let Some(candidate) = candidates.get(0) {
                    if let Some(finish_reason) = candidate.get("finishReason") {
                        if finish_reason != "STOP" {
                            let reason = finish_reason.as_str().unwrap_or("UNKNOWN");
                            error!("Gemini API response has non-STOP finish reason: {}", reason);
                            if reason == "SAFETY" {
                                // Deliberate content block — not retryable.
                                return Err(anyhow::anyhow!("Gemini API safety filters triggered. The prompt may contain inappropriate content."));
                            } else if reason == "RECITATION" || reason == "OTHER" {
                                // Often transient / prompt-specific. Regenerating
                                // usually yields a clean response, so retry rather
                                // than surfacing an error to the user.
                                if attempt < MAX_RETRIES {
                                    tracing::warn!(
                                        "Gemini API finish reason {} (attempt {}/{}), retrying",
                                        reason,
                                        attempt,
                                        MAX_RETRIES
                                    );
                                    tokio::time::sleep(Duration::from_secs(delay_secs)).await;
                                    delay_secs *= 2;
                                    continue;
                                }
                                return Err(anyhow::anyhow!(
                                    "SILENT_ERROR: Gemini API returned {} after {} retries",
                                    reason,
                                    MAX_RETRIES
                                ));
                            }
                        }
                    }
                }
            }

            // Extract the generated text (all of it: a reply can arrive in several parts)
            if let Some(text) = response_text(&response_json) {
                let text = text.as_str();
                // Log the response if enabled
                if self.log_prompts {
                    info!("Gemini API Response Text: {}", text);
                } else {
                    info!("Successfully generated content from Gemini API");
                }

                // Strip surrounding quotes if present
                let cleaned_text =
                    if text.starts_with('"') && text.ends_with('"') && text.len() >= 2 {
                        // Remove the first and last character (the quotes)
                        &text[1..text.len() - 1]
                    } else {
                        text
                    };

                // Success! Return the text with spacing fixes
                return Ok(crate::text_formatting::fix_sentence_spacing(cleaned_text));
            } else {
                // Check for prompt feedback
                let prompt_feedback = if let Some(feedback) = response_json.get("promptFeedback") {
                    if let Some(block_reason) = feedback.get("blockReason") {
                        let block_reason_str = block_reason.as_str().unwrap_or("UNKNOWN");
                        format!("Prompt blocked: {block_reason_str}")
                    } else {
                        "Prompt feedback present but no block reason specified".to_string()
                    }
                } else {
                    "No prompt feedback available".to_string()
                };

                error!(
                    "Failed to extract text from Gemini API response: {}",
                    prompt_feedback
                );
                return Err(anyhow::anyhow!(
                    "Failed to extract text from Gemini API response: {}",
                    prompt_feedback
                ));
            }
        }

        // This should never be reached due to the return statements above,
        // but we need it for the compiler
        Err(anyhow::anyhow!("Maximum retry attempts exceeded"))
    }

    /// Generate content with text and media (images/video) using multimodal input
    pub async fn generate_content_with_media(
        &self,
        prompt: &str,
        media: &[crate::media_utils::MediaItem],
        youtube_urls: &[crate::media_utils::YouTubeUrl],
    ) -> Result<String> {
        if media.is_empty() && youtube_urls.is_empty() {
            return self.try_text_endpoints(prompt).await;
        }

        self.rate_limiter.acquire().await?;

        if self.log_prompts {
            info!(
                "Gemini API Multimodal Prompt: {} ({} media items, {} YouTube URLs)",
                prompt,
                media.len(),
                youtube_urls.len()
            );
        }

        // Build parts array: media first, then text.
        // Each authored image is preceded by a text label so the model knows who
        // posted it — this prevents misattributing the image to the wrong person.
        let mut parts = Vec::new();

        for item in media {
            if let Some(author) = &item.author {
                parts.push(serde_json::json!({
                    "text": format!("The following image was posted by {author}:")
                }));
            }
            parts.push(serde_json::json!({
                "inline_data": {
                    "mime_type": item.mime_type,
                    "data": item.data
                }
            }));
        }

        for yt in youtube_urls {
            parts.push(serde_json::json!({
                "file_data": {
                    "mime_type": "video/*",
                    "file_uri": yt.url
                }
            }));
        }

        parts.push(serde_json::json!({"text": prompt}));

        let request_body = serde_json::json!({
            "contents": [{"parts": parts}]
        });

        const MAX_RETRIES: usize = 5;
        let mut delay_secs = 2u64;

        for attempt in 1..=MAX_RETRIES {
            let response = match self
                .http_client
                .post(&self.api_endpoint)
                .header("x-goog-api-key", &self.api_key)
                .json(&request_body)
                .timeout(Duration::from_secs(60))
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!(
                        "Gemini multimodal transport error (attempt {}/{}): {}",
                        attempt,
                        MAX_RETRIES,
                        e
                    );
                    if attempt < MAX_RETRIES {
                        tokio::time::sleep(Duration::from_secs(delay_secs)).await;
                        delay_secs *= 2;
                        continue;
                    }
                    return Err(anyhow::anyhow!(
                        "SILENT_ERROR: Gemini multimodal transport error after {} retries: {}",
                        MAX_RETRIES,
                        e
                    ));
                }
            };

            // Check HTTP status before parsing JSON
            let status = response.status();
            if !status.is_success() && status != reqwest::StatusCode::OK {
                let error_text = response
                    .text()
                    .await
                    .unwrap_or_else(|_| "<no body>".to_string());
                if status == reqwest::StatusCode::TOO_MANY_REQUESTS
                    || status == reqwest::StatusCode::SERVICE_UNAVAILABLE
                    || status == reqwest::StatusCode::INTERNAL_SERVER_ERROR
                {
                    // Retryable error
                    tracing::warn!(
                        "Gemini multimodal API returned {} (attempt {}): {}",
                        status,
                        attempt,
                        &error_text[..error_text.len().min(200)]
                    );
                    if attempt < MAX_RETRIES {
                        tokio::time::sleep(Duration::from_secs(delay_secs)).await;
                        delay_secs *= 2;
                        self.rate_limiter.acquire().await?;
                        continue;
                    }
                    return Err(anyhow::anyhow!(
                        "Gemini API returned {} after {} retries",
                        status,
                        MAX_RETRIES
                    ));
                }
                return Err(anyhow::anyhow!(
                    "Gemini API returned {}: {}",
                    status,
                    &error_text[..error_text.len().min(500)]
                ));
            }

            let response_json: serde_json::Value = response.json().await?;

            if self.log_prompts {
                if let Ok(pretty) = serde_json::to_string_pretty(&response_json) {
                    info!("Gemini API Multimodal Response: {}", pretty);
                }
            }

            // Check for errors
            if let Some(error) = response_json.get("error") {
                let msg = error
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("Unknown API error");
                let error_code = error.get("code").and_then(|c| c.as_u64()).unwrap_or(0);

                // Check for billing/spending cap errors (not retryable)
                if msg.contains("spending cap") || msg.contains("BillingHardLimit") {
                    error!("Gemini multimodal API billing error: {}", msg);
                    return Err(anyhow::anyhow!(
                        "BILLING_ERROR: The Gemini API quota or billing limit has been reached."
                    ));
                }

                // Check if retryable
                if msg.contains("overloaded")
                    || msg.contains("try again later")
                    || msg.contains("high demand")
                    || (error_code == 500 && msg.contains("Internal error encountered"))
                {
                    if attempt < MAX_RETRIES {
                        info!(
                            "Gemini multimodal retryable error (attempt {}/{}): {}, retrying in {}s...",
                            attempt, MAX_RETRIES, msg, delay_secs
                        );
                        tokio::time::sleep(Duration::from_secs(delay_secs)).await;
                        delay_secs *= 2;
                        self.rate_limiter.acquire().await?;
                        continue;
                    } else {
                        error!(
                            "Gemini multimodal retryable error, max retries exceeded: {}",
                            msg
                        );
                        return Err(anyhow::anyhow!(
                            "SILENT_ERROR: Gemini API overloaded after {} retries",
                            MAX_RETRIES
                        ));
                    }
                }

                error!("Gemini multimodal API error: {}", msg);
                return Err(anyhow::anyhow!("Gemini API error: {}", msg));
            }

            // Check finish reason: retry transient RECITATION/OTHER, treat
            // SAFETY as a deliberate (non-retryable) block.
            if let Some(reason) = response_json
                .pointer("/candidates/0/finishReason")
                .and_then(|r| r.as_str())
            {
                if reason != "STOP" {
                    if reason == "SAFETY" {
                        return Err(anyhow::anyhow!("Gemini API safety filters triggered."));
                    } else if reason == "RECITATION" || reason == "OTHER" {
                        if attempt < MAX_RETRIES {
                            tracing::warn!(
                                "Gemini multimodal finish reason {} (attempt {}/{}), retrying",
                                reason,
                                attempt,
                                MAX_RETRIES
                            );
                            tokio::time::sleep(Duration::from_secs(delay_secs)).await;
                            delay_secs *= 2;
                            self.rate_limiter.acquire().await?;
                            continue;
                        }
                        return Err(anyhow::anyhow!(
                            "SILENT_ERROR: Gemini multimodal returned {} after {} retries",
                            reason,
                            MAX_RETRIES
                        ));
                    }
                }
            }

            // Extract text from response
            if let Some(text) = response_text(&response_json) {
                return Ok(crate::text_formatting::fix_sentence_spacing(&text));
            } else {
                return Err(anyhow::anyhow!(
                    "Failed to extract text from multimodal response"
                ));
            }
        }

        Err(anyhow::anyhow!("Maximum retry attempts exceeded"))
    }
}

/// Request body for a structured (JSON schema) generateContent call.
fn structured_request_body(prompt: &str, schema: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "contents": [{ "parts": [{ "text": prompt }] }],
        "generationConfig": {
            "responseMimeType": "application/json",
            "responseSchema": schema,
            "temperature": 0.0
        }
    })
}

/// The text of a generateContent response: the first candidate's text parts,
/// joined in order.
///
/// The API may return one reply split across several parts, cut at arbitrary
/// points and even mid-word (`"P"` then `"igeon-Powered Hard Drive..."`), so
/// reading only the first part silently drops the rest. Thought parts
/// (reasoning summaries) are not part of the reply and are skipped. `None` if
/// there is no text part at all.
pub(crate) fn response_text(response: &serde_json::Value) -> Option<String> {
    let parts = response
        .pointer("/candidates/0/content/parts")?
        .as_array()?;
    let mut text = String::new();
    let mut text_parts = 0;
    for part in parts {
        if part.get("thought").and_then(|t| t.as_bool()) == Some(true) {
            continue;
        }
        if let Some(piece) = part.get("text").and_then(|t| t.as_str()) {
            text.push_str(piece);
            text_parts += 1;
        }
    }
    if text_parts > 1 {
        info!("Gemini response arrived in {text_parts} text parts; joined them");
    }
    (text_parts > 0).then_some(text)
}

/// Pull the JSON answer out of a structured generateContent response.
/// Text parts are joined (thought parts skipped) and parsed as JSON.
fn parse_structured_response(
    http_success: bool,
    body: &serde_json::Value,
) -> Result<serde_json::Value> {
    if !http_success {
        let message = body
            .pointer("/error/message")
            .and_then(|m| m.as_str())
            .unwrap_or("no error message");
        return Err(anyhow::anyhow!(
            "Gemini structured request failed: {}",
            &message[..message.len().min(200)]
        ));
    }

    let text = response_text(body).unwrap_or_default();
    if text.is_empty() {
        return Err(anyhow::anyhow!("Gemini structured response had no text"));
    }

    serde_json::from_str(&text)
        .map_err(|e| anyhow::anyhow!("Gemini structured response was not valid JSON: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_invalid_requests_are_retried_without_media() {
        let rejected = anyhow::anyhow!(
            "Gemini API returned 400 Bad Request: {{\"error\": {{\"message\": \"Unable to process input image.\"}}}}"
        );
        assert!(is_bad_request(&rejected));
        for other in [
            "Gemini API returned 429 Too Many Requests after 3 retries",
            "Gemini API returned 500 Internal Server Error after 3 retries",
            "Daily rate limit reached",
        ] {
            assert!(!is_bad_request(&anyhow::anyhow!("{other}")), "{other}");
        }
    }

    #[test]
    fn preference_order_matches_selection_weighting() {
        assert_eq!(preference_order(0), Vec::<usize>::new());
        assert_eq!(preference_order(1), vec![0]);
        assert_eq!(preference_order(2), vec![1, 0]);
        assert_eq!(preference_order(3), vec![1, 2, 0]);
        assert_eq!(preference_order(5), vec![1, 2, 0, 3, 4]);
    }

    #[tokio::test]
    async fn test_image_quota_exhaustion() {
        let client = GeminiClient::new(GeminiConfig {
            api_key: "test_key".to_string(),
            api_endpoint: None,
            prompt_wrapper: None,
            bot_name: "TestBot".to_string(),
            rate_limit_minute: 15,
            rate_limit_day: 1500,
            image_rate_limit_minute: 5,
            image_rate_limit_day: 100,
            context_messages: 5,
            log_prompts: false,
            personality_description: None,
        });

        // Initially, quota should not be exhausted
        assert!(!client.is_image_quota_exhausted().await);
    }

    #[tokio::test]
    async fn test_image_quota_reset_logic() {
        let client = GeminiClient::new(GeminiConfig {
            api_key: "test_key".to_string(),
            api_endpoint: None,
            prompt_wrapper: None,
            bot_name: "TestBot".to_string(),
            rate_limit_minute: 15,
            rate_limit_day: 1500,
            image_rate_limit_minute: 5,
            image_rate_limit_day: 100,
            context_messages: 5,
            log_prompts: false,
            personality_description: None,
        });

        // Manually set the exhaustion time to yesterday (simulating time passage)
        {
            let mut quota_lock = client.image_quota_exhausted_until.lock().await;
            *quota_lock = Some(Utc::now() - chrono::Duration::days(1));
        }

        // Quota should not be exhausted (time has passed)
        assert!(!client.is_image_quota_exhausted().await);
    }

    #[tokio::test]
    async fn test_separate_rate_limiters() {
        let client = GeminiClient::new(GeminiConfig {
            api_key: "test_key".to_string(),
            api_endpoint: None,
            prompt_wrapper: None,
            bot_name: "TestBot".to_string(),
            rate_limit_minute: 10,
            rate_limit_day: 1000,
            image_rate_limit_minute: 2,
            image_rate_limit_day: 50,
            context_messages: 5,
            log_prompts: false,
            personality_description: None,
        });

        assert!(!client.is_image_quota_exhausted().await);
    }

    // --- Structured (JSON schema) requests ---

    #[test]
    fn structured_request_body_asks_for_json_matching_the_schema() {
        let schema = serde_json::json!({ "type": "OBJECT" });
        let body = structured_request_body("pick a card", schema.clone());
        assert_eq!(body["contents"][0]["parts"][0]["text"], "pick a card");
        let cfg = &body["generationConfig"];
        assert_eq!(cfg["responseMimeType"], "application/json");
        assert_eq!(cfg["responseSchema"], schema);
        assert_eq!(cfg["temperature"], 0.0);
    }

    #[test]
    fn parse_structured_response_reads_a_real_shaped_response() {
        // Shape taken from live responses: a text part carrying a thoughtSignature.
        let body = serde_json::json!({
            "candidates": [{
                "content": {
                    "parts": [{
                        "text": "{\"last\": 3, \"reason\": \"payoff\"}",
                        "thoughtSignature": "abc"
                    }],
                    "role": "model"
                },
                "finishReason": "STOP"
            }],
            "modelVersion": "gemini-3.5-flash-lite"
        });
        let v = parse_structured_response(true, &body).unwrap();
        assert_eq!(v["last"], 3);
        assert_eq!(v["reason"], "payoff");
    }

    #[test]
    fn parse_structured_response_skips_thought_parts() {
        let body = serde_json::json!({
            "candidates": [{ "content": { "parts": [
                { "text": "thinking out loud", "thought": true },
                { "text": "{\"last\": 1, \"reason\": \"x\"}" }
            ]}}]
        });
        assert_eq!(parse_structured_response(true, &body).unwrap()["last"], 1);
    }

    #[test]
    fn parse_structured_response_reports_failures() {
        let err = serde_json::json!({ "error": { "message": "quota exceeded" } });
        let msg = parse_structured_response(false, &err)
            .unwrap_err()
            .to_string();
        assert!(msg.contains("quota exceeded"));

        let empty = serde_json::json!({ "candidates": [{ "content": { "parts": [] } }] });
        assert!(parse_structured_response(true, &empty).is_err());

        let not_json = serde_json::json!({
            "candidates": [{ "content": { "parts": [{ "text": "pass" }] } }]
        });
        assert!(parse_structured_response(true, &not_json).is_err());
    }

    fn response_with_parts(parts: serde_json::Value) -> serde_json::Value {
        serde_json::json!({ "candidates": [{
            "content": { "parts": parts, "role": "model" },
            "finishReason": "STOP"
        }]})
    }

    #[test]
    fn a_reply_split_across_parts_is_joined_not_truncated() {
        // Real responses from the logs: the API cut the text into two parts, once
        // mid-word. Reading only the first part posted "P" and "Finding".
        let news = response_with_parts(serde_json::json!([
            { "text": "P" },
            { "text": "igeon-Powered Hard Drive Sneakernet Outperforms Local Fiber Internet: https://example.com/a" }
        ]));
        assert_eq!(
            response_text(&news).unwrap(),
            "Pigeon-Powered Hard Drive Sneakernet Outperforms Local Fiber Internet: https://example.com/a"
        );
        let quip = response_with_parts(serde_json::json!([
            { "text": "Finding" },
            { "text": " out about new seasons years late is just time travel for lazy people." }
        ]));
        assert_eq!(
            response_text(&quip).unwrap(),
            "Finding out about new seasons years late is just time travel for lazy people."
        );
    }

    #[test]
    fn many_parts_are_joined_in_order_without_separators() {
        let r = response_with_parts(serde_json::json!([
            { "text": "Smart To" }, { "text": "aster Hacks " }, { "text": "Wi-Fi" }
        ]));
        assert_eq!(response_text(&r).unwrap(), "Smart Toaster Hacks Wi-Fi");
    }

    #[test]
    fn a_single_part_and_edge_cases_still_work() {
        let one = response_with_parts(serde_json::json!([{ "text": "pass" }]));
        assert_eq!(response_text(&one).unwrap(), "pass");
        // Non-text parts (e.g. a function call) and thought summaries aren't reply text.
        let mixed = response_with_parts(serde_json::json!([
            { "text": "thinking about it", "thought": true },
            { "functionCall": { "name": "x", "args": {} } },
            { "text": "The answer." }
        ]));
        assert_eq!(response_text(&mixed).unwrap(), "The answer.");
        // An empty text part is still a (blank) reply; no text part at all is not.
        assert_eq!(
            response_text(&response_with_parts(serde_json::json!([{ "text": "" }]))).unwrap(),
            ""
        );
        assert!(response_text(&response_with_parts(serde_json::json!([]))).is_none());
        assert!(response_text(&response_with_parts(
            serde_json::json!([{ "thought": true, "text": "t" }])
        ))
        .is_none());
        assert!(response_text(&serde_json::json!({ "candidates": [] })).is_none());
        assert!(response_text(&serde_json::json!({ "promptFeedback": {} })).is_none());
    }

    #[test]
    fn structured_responses_split_across_parts_still_parse() {
        let r = response_with_parts(serde_json::json!([
            { "text": "{\"matc" }, { "text": "h\": true}" }
        ]));
        assert_eq!(
            parse_structured_response(true, &r).unwrap(),
            serde_json::json!({ "match": true })
        );
    }
}
