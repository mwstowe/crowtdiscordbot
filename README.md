# Crow Discord Bot

A Discord bot that follows specific channels and responds to various triggers including commands, mentions, and keywords.

## Features

- Responds to commands starting with `!`
- Responds to direct mentions
- Responds to messages starting with the bot's name
- Detects and responds to specific keywords
- Performs searches via DuckDuckGo
- Generates AI responses using Google's Gemini API with conversation context
- Understands images and videos via multimodal Gemini API (attachments and the still images of GIF and link embeds in recent conversation context are automatically included; a file is only sent if its bytes are actually an image or video, and if Gemini still rejects one the reply is generated without it)
- YouTube URL passthrough for video understanding
- Stores message history and attachment metadata in a SQLite database
- Automatically trims the database to prevent excessive growth
- Can follow multiple channels simultaneously
- Maintains channel-specific conversation contexts
- Configurable random interjections with separate probability controls
- Supports "quiet channels" where the bot only responds when directly addressed
- Tracks processed message IDs to prevent duplicate responses

## Installation and Setup

### 1. Discord Bot Setup

1. Go to the [Discord Developer Portal](https://discord.com/developers/applications)
2. Click "New Application" and give your bot a name
3. Go to the "Bot" section in the left sidebar
4. Click "Add Bot" to create a bot user
5. Under the bot's username, find and copy your bot token (you'll need this for `DISCORD_TOKEN` in config)
6. Enable the "Message Content Intent" under "Privileged Gateway Intents"
7. Go to the "OAuth2" section in the left sidebar
8. Under "Scopes", select:
   - `bot`
   - `messages.read`
   - `applications.commands`
9. Under "Bot Permissions", select the permissions your bot needs:
   - Read Messages/View Channels
   - Send Messages
   - Read Message History
   - Add Reactions
   - View Channel
   - Send Messages in Threads
10. Copy the generated OAuth2 URL at the bottom of the "Scopes" section
11. Open this URL in a browser to invite the bot to your server
    - You must have "Manage Server" permission in the Discord server

### 2. Bot Configuration

1. Create a `CrowConfig.toml` file based on the `CrowConfig.toml.example` template
2. Add your Discord bot token to the `DISCORD_TOKEN` field
3. Configure channels to follow using one of these options:
   - Single channel: `FOLLOWED_CHANNEL_ID` or `FOLLOWED_CHANNEL_NAME`
   - Multiple channels: `FOLLOWED_CHANNEL_IDS` or `FOLLOWED_CHANNEL_NAMES` (comma-separated)
4. Optionally specify `FOLLOWED_SERVER_NAME` to limit channel search to a specific server
5. Set the bot's name with the `BOT_NAME` field (defaults to "Crow" if not specified)
6. Set the message history limit with the `MESSAGE_HISTORY_LIMIT` field (defaults to 10000)
7. Set how often to trim the database with `DB_TRIM_INTERVAL_SECS` (defaults to 3600 seconds / 1 hour)
8. Configure Gemini API rate limits with `GEMINI_RATE_LIMIT_MINUTE` and `GEMINI_RATE_LIMIT_DAY` fields
9. Configure the number of context messages with `GEMINI_CONTEXT_MESSAGES` (defaults to 5)
10. Configure interjection probabilities with the `INTERJECTION_*_PROBABILITY` fields
11. For database functionality, add MySQL credentials
12. To enable/disable search, set `GOOGLE_SEARCH_ENABLED` to "true" or "false" (defaults to "true")
13. For AI responses, add Gemini API key

## Available Commands

- `!help` - Show help
- `!hello` - Say hello
- `!buzz` - Generate corporate buzzwords
- `!fightcrime` - Generate a crime fighting duo
- `!trump` - Generate a Trump insult
- `!bandname [name]` - Generate music genre for a band
- `!lastseen [name]` - Find when a user was last active
- `!quote [term]` - Get a random quote
- `!quote -show [show]` - Get quote from specific show
- `!quote -show [show] [term]` - Get a random quote from a specific show containing a term
- `!quote -add -show [show] -episode [ep] [quote]` - Add a new quote (all three elements required; the show and episode must already exist)
- `!quote -id [term]` - Get a random quote labelled with its number, e.g. `(Quote #1234, 5 of 300)`. Combines with `-show`. Without `-id`, numbers aren't shown.
- `!quote -id [number]` - Get one quote by its number (`1234` or `#1234`)
- `!quote -edit [number] [text] [-show show] [-episode ep]` - Change a quote's text, move it to another episode, or both. The reply shows the old and new text.
- `!quote -undo [number]` - Undo the most recent edit of a quote; run it again to undo the edit before that
- `!quote -history [number]` - List a quote's five most recent edits and undos, with who made them and when
- `!help quotes` - Step-by-step guide to adding and fixing a quote, show, or episode
- `!shows` - List every show with its episode count
- `!shows -add [title]` - Add a show (quote the title if you like: `!shows -add "Space Ghost"`)
- `!episodes -show [show]` - List a show's episodes
- `!episodes -show [show] -episode [ep]` - Check whether an episode exists
- `!episodes -add -show [show] -episode [ep] [title]` - Add an episode (the title is optional; the code is at most 10 characters with no spaces)
- `!quote -dud [user]` - Get random message from a user (or random user if no username provided)
- `!slogan [term]` - Get a random slogan
- `!slogan -add [slogan]` - Add a new slogan
- `!frinkiac [term]` - Get a Simpsons animated GIF with subtitles
- `!morbotron [term]` - Get a Futurama animated GIF with subtitles
- `!masterofallscience [term]` - ⚠️ **Deprecated** - Service has been shut down (suggests alternatives)
- `!imagine [text]` - Generate an image (if configured)
- `!alive [name]` - Check if a celebrity is alive or dead
- `!interpret` - Crow's best guess at what the last thing said in the channel means (the speaker's latest uninterrupted run of messages)
- `!interpret [name]` - The same for the last thing that person said (a name, part of one, or an @mention). Reply to a message with `!interpret` to pick the run it belongs to instead. See [Interpreting Messages](#interpreting-messages).
- `!info` - Show bot statistics

## AI Response Feature

When the bot is directly mentioned in a message or when a message starts with the bot's name, it will:
1. Show a typing indicator while waiting for the API response
2. Send the content to Google's Gemini API with conversation context
3. Apply a realistic typing delay based on response length (0.2 seconds per word, minimum 2s, maximum 5s)
4. Post the AI-generated response as a reply to the user's message

When directly addressed (via mention or when a message starts with the bot's name), the bot will reply to the message, making it clear which message it's responding to. For other triggers like keyword detection, the bot will respond with a regular message.

### Conversation Context

The bot includes conversation context when making API calls to Gemini. This means:

1. The bot retrieves the last 5 messages from the conversation history
2. These messages are included in the prompt sent to Gemini
3. Gemini can generate more contextually relevant responses based on the conversation flow
4. The bot appears more coherent and can maintain conversation threads

This feature makes the bot feel more natural in conversations and helps it remember what was previously discussed.

### Replies Without Its Name

Nobody wants to type "Crow" every turn, so the bot also answers when someone is clearly replying to it:

- **A Discord reply to one of the bot's messages** is always treated as addressed to it.
- **A follow-up in the channel** is answered only when it passes both of these checks. The bias is toward silence.
  1. *A simple gate.* The bot spoke last in the channel, within the last 90 seconds, in answer to this same person, and nobody else has spoken since. IRC users arriving through a gateway bot are told apart by name.
  2. *A strict judgment by the model.* It is shown the recent conversation and must say the message is plainly directed at the bot: a direct answer to its question, a rebuttal or reaction aimed at what it said ("I already told you, dingus"), or an obvious follow-up question. General chatter, remarks to or about someone else, a change of subject, and bare reactions that invite no answer ("lol", "thanks") are not answered. If the model is unavailable, times out, or is unsure, the bot stays quiet.

If someone else speaks, the bot talks on its own initiative, or a minute and a half passes, the next message must use the bot's name again. Quiet channels follow the same rules. Set `CONVERSATION_FOLLOWUPS = "false"` to turn all of this off (the bot then answers only to its name and @mentions).

### Customizing Prompts and Models

The prompt sent to Gemini can be customized by setting the `GEMINI_PROMPT_WRAPPER` in your `CrowConfig.toml` file. The wrapper should include placeholders:
- `{message}` - The user's message
- `{bot_name}` - The bot's name
- `{user}` - The user's display name
- `{context}` - Recent conversation history (last 5 messages)

You can also configure which Gemini model to use by setting the `GEMINI_API_ENDPOINT` in your `CrowConfig.toml` file. This allows you to switch between different models like `gemini-3.5-flash-lite`, `gemini-2.5-flash` or `gemini-2.5-pro`.

## Interpreting Messages

`!interpret` asks Crow what someone probably meant, for when a message is cryptic.
What it interprets is "the last thing said": a person's latest uninterrupted run of
messages, since people often say one thing across several lines.

- `!interpret` alone: the last thing said in the channel, by anyone.
- `!interpret shining`: the last thing said by anyone whose username or display name
  contains "shining", so one person's similarly named accounts are all covered. An
  @mention picks that exact account.
- Replying to a message with `!interpret`: the run that message belongs to, however old.

A run ends at a message from anyone else (Crow included), at a pause of more than 15
minutes between two of the person's messages, or at 12 messages. The person's own
commands and blank messages don't end a run and aren't part of it. Crow's messages and
commands are never picked as the latest thing said. The name lookup and runs use the
message history database; without it, replying still works on the single message.

Crow sees the eight messages before the run and the names of people recently active in
the channel, because a cryptic message is usually a reaction to something just said.
YouTube links are described by their titles, looked up through YouTube's oEmbed endpoint
(the bot never fetches the posted URL itself), and recently posted images are passed
to the model. The answer is a short, dry, sincere guess. The prompt forbids comments on the
writer's health, sobriety or intelligence, and forbids inventing references.

The reply quotes what is being interpreted (messages separated by " / "), with links
wrapped so Discord doesn't embed them again, and pings only the person who asked.

## Quiet Channels

The bot supports "quiet channels" where it will only respond when directly addressed. This is useful for channels where you want the bot available but don't want it to randomly interject or respond to keywords.

### Configuration

Configure quiet channels in your `CrowConfig.toml` file:

```toml
# Single quiet channel
QUIET_CHANNEL_NAME = "serious-discussion"

# Multiple quiet channels
QUIET_CHANNEL_NAMES = "serious-discussion,work-chat,announcements"
```

### Behavior in Quiet Channels

In quiet channels, the bot will **only** respond to:

1. **Direct mentions** - `@BotName what's the weather?`
2. **Messages starting with the bot's name** - `Crow, tell me a joke`
3. **Commands** - `!help`, `!quote`, etc.

The bot will **not** respond to:
- Random interjections
- Keyword triggers
- Special responses (like "whoa" → "I know kung fu!")
- AI-generated conversation starters

This allows you to have the bot available for explicit requests while keeping channels focused and distraction-free.

## Random Interjections

The bot occasionally makes random interjections in the conversation. There are five types of interjections, each with its own configurable probability:

### Configuration

Each interjection type can be configured separately in the `CrowConfig.toml` file:

```toml
# Random Interjection Probabilities (chance per message)
# Each type has its own probability - set to 0 to disable
INTERJECTION_MST3K_PROBABILITY = "0.005"  # Default: 0.5% chance (1 in 200)
INTERJECTION_PONDERING_PROBABILITY = "0.005"  # Default: 0.5% chance (1 in 200)
INTERJECTION_AI_PROBABILITY = "0.005"  # Default: 0.5% chance (1 in 200)
INTERJECTION_FACT_PROBABILITY = "0.005"  # Default: 0.5% chance (1 in 200)
INTERJECTION_NEWS_PROBABILITY = "0.005"  # Default: 0.5% chance (1 in 200)
```

Setting any probability to 0 will disable that type of interjection completely.

### Interjection Types

1. **MST3K Quotes** - Random quotes from Mystery Science Theater 3000, a cult classic TV show. The bot will occasionally interject with one of these quotes, adding humor to the conversation.

2. **Message Pondering** - Thoughtful comments about the conversation, such as "That's an interesting point" or "I was just thinking about that." These interjections make the bot feel more engaged in the conversation.

3. **AI Interjection** - AI-generated comments using the Gemini API. The bot analyzes the most recent message and conversation context, providing a comment that feels like a natural part of the discussion. Responses are held to a high quality bar — the bot will only interject if it has something genuinely clever or relevant to say, and never generates fake quotes.

4. **Fact Interjection** - AI-generated interesting facts related to the conversation. Unlike the general AI interjection, fact interjections are specifically focused on providing informative content that adds NEW information not already mentioned in the conversation, using a search-first approach to find relevant URLs.

5. **News Interjection** - Shares interesting technology or weird news articles (excluding sports) sourced from real RSS feeds (Ars Technica, BBC News Tech, Slashdot, Gizmodo, NYT, them., Oddity Central) with commentary on why they're interesting and how they relate to the conversation. The feed list is configurable via `NEWS_FEEDS`. The format looks like: "Article title: https://example.com/article-path This shows how [technology/topic] is advancing in interesting ways."

## Display Name Handling

The bot uses a sophisticated approach to determine the best display name for users:

1. **Server Nickname** - First priority, if the user has set a nickname in the server
2. **Global Display Name** - Second priority, if the user has set a global display name
3. **Username** - Last resort, if no other display name is available

This ensures that users are addressed by their preferred name in the server context, improving the personalization of the bot's responses.

## Database Structure

### Message History Database

The bot maintains a comprehensive SQLite database to store user message history with all Discord metadata:

```sql
CREATE TABLE IF NOT EXISTS messages (
    id INTEGER PRIMARY KEY,
    message_id TEXT NOT NULL,
    channel_id TEXT NOT NULL,
    guild_id TEXT,
    author_id TEXT NOT NULL,
    author TEXT NOT NULL,
    display_name TEXT,
    content TEXT NOT NULL,
    timestamp INTEGER NOT NULL,
    referenced_message_id TEXT
);
```

This enhanced schema allows the bot to:
1. Store complete message objects with all Discord metadata
2. Provide rich context for AI responses
3. Support the `!quote -dud` command to retrieve random messages from users
4. Maintain conversation threads and references
5. Track edited messages to maintain accurate conversation context

The bot automatically manages its message history:
1. New messages are stored as they arrive with all metadata
2. Edited messages are updated to maintain accurate conversation context
3. The database is periodically trimmed to keep only the most recent messages (up to `MESSAGE_HISTORY_LIMIT`)
4. The trim interval can be configured with `DB_TRIM_INTERVAL_SECS` (defaults to 3600 seconds / 1 hour)
5. Existing databases are automatically migrated to the enhanced schema

The same SQLite file also holds the quote edit log (`quote_edits`, see
[Editing quotes](#editing-quotes)), the bot's rate-limit counters and the topics of
recent fact interjections.

### Quote Database Tables

The quote system uses MySQL and requires three related tables. Only the columns
below are required by the bot; the production tables carry extra columns
(descriptions, DVD links, etc.) that all have defaults, so they can be left out
of a fresh install.

1. **masterlist_shows** - Contains information about TV shows
   ```sql
   CREATE TABLE masterlist_shows (
       show_id INT NOT NULL AUTO_INCREMENT PRIMARY KEY,
       show_title VARCHAR(255) NOT NULL DEFAULT ''
   );
   ```

2. **masterlist_episodes** - Contains information about episodes
   ```sql
   CREATE TABLE masterlist_episodes (
       episode_id INT NOT NULL AUTO_INCREMENT PRIMARY KEY,
       show_id INT UNSIGNED NOT NULL DEFAULT 0,
       sort TINYINT NOT NULL DEFAULT 0,
       show_ep VARCHAR(10) NOT NULL DEFAULT '',
       title VARCHAR(255) NOT NULL DEFAULT '',
       KEY (show_id, show_ep)
   );
   ```
   `sort` groups episodes into sections (for example MST3K keeps its `K` experiment
   episodes, regular episodes, `S` shorts, and `M`/`T` extras in separate groups) and
   is the first key episode lists are ordered by.

3. **masterlist_quotes** - Contains the actual quotes
   ```sql
   CREATE TABLE masterlist_quotes (
       quote_id INT UNSIGNED NOT NULL AUTO_INCREMENT PRIMARY KEY,
       show_id INT UNSIGNED NOT NULL DEFAULT 0,
       show_ep VARCHAR(10) NOT NULL DEFAULT '',
       quote TEXT NOT NULL
   );
   ```

Notes:
- Nothing enforces uniqueness of `(show_id, show_ep)` or of `show_title`, so the bot
  checks for duplicates itself when adding shows and episodes (in a single atomic
  statement, so simultaneous adds can't create duplicates).
- Show titles are short codes in practice (`MST3K`, `SG`). A show is found by exact
  title (case-insensitive) first, then by words that appear in order in the title. If
  more than one show matches (`MST3K` also appears in `MST3K60m`), the bot asks for a
  more specific name rather than guessing.
- The tables use `utf8mb4` / `utf8mb4_unicode_ci`, so emoji and any script can be
  stored. Comparisons ignore case and accents (`cafe` finds `Café`). They were
  converted from `latin1` by `migrations/2026-11-utf8mb4.sql`, which also repaired
  text that had been stored double-encoded; `migrations/2026-11-utf8mb4-rollback.sql`
  undoes it while the backup tables exist.
- Anyone who can run bot commands can add shows, episodes, and quotes, and can
  edit or undo edits to quotes. There is no delete command.

#### Editing quotes

`!quote -edit` changes a quote in place (same number). A new show or episode must
already exist, the same as for `-add`. A text-only edit leaves the episode alone,
so old quotes whose episode was never listed can still be fixed. The quote's
`time` column keeps its original value.

Every edit and undo is recorded in the bot's SQLite database, in the `quote_edits`
table, with the old and new text and episode, who made it and when. That record is
what makes `!quote -undo` and `!quote -history` possible:

- The record is written before the quote is changed, and removed if the change
  doesn't happen. If it can't be written, the edit is refused, because it could
  never be undone. Without the SQLite database the edit commands are unavailable.
- An edit or undo only goes through if the quote still holds exactly what the bot
  read (compared byte for byte, since the column collation ignores case and
  accents). If someone changed it in the meantime, the bot says so and changes
  nothing. In particular, undo never overwrites a later change made outside the bot.
- Undo restores the most recent edit that hasn't been undone. Each undo is itself
  recorded, so an unwanted undo can be fixed with another edit.

#### Running the database tests

The tests that exercise the SQL are ignored by default. To run them, point
`CROW_TEST_MYSQL_URL` at a scratch database whose name starts with `crow_test`. They
drop and recreate the `masterlist_*` tables, and refuse to run against any other
database name:

```bash
CROW_TEST_MYSQL_URL=mysql://root@127.0.0.1:3306/crow_test \
    cargo test db_ -- --ignored --test-threads=1
```

### Slogan Database Table

The slogan system uses a single MySQL table:

```sql
CREATE TABLE nuke_quotes (
    pn_id INT PRIMARY KEY AUTO_INCREMENT,
    pn_quote TEXT NOT NULL
);
```

## Configuration Options

The bot can be configured through the `CrowConfig.toml` file:

- `DISCORD_TOKEN` - Your Discord bot token
- `FOLLOWED_CHANNEL_ID` - ID of a single channel to follow
- `FOLLOWED_CHANNEL_NAME` - Name of a single channel to follow
- `FOLLOWED_CHANNEL_IDS` - Comma-separated list of channel IDs to follow
- `FOLLOWED_CHANNEL_NAMES` - Comma-separated list of channel names to follow
- `FOLLOWED_SERVER_NAME` - Name of the server to look for channels in
- `QUIET_CHANNEL_NAME` - Name of a single quiet channel (bot only responds when directly addressed)
- `QUIET_CHANNEL_NAMES` - Comma-separated list of quiet channel names
- `BOT_NAME` - Name of the bot (defaults to "Crow")
- `MESSAGE_HISTORY_LIMIT` - Maximum number of messages to store (defaults to 10000)
- `DB_TRIM_INTERVAL_SECS` - How often to trim the database (defaults to 3600 seconds)
- `GEMINI_RATE_LIMIT_MINUTE` - Maximum Gemini API calls per minute (defaults to 15)
- `GEMINI_RATE_LIMIT_DAY` - Maximum Gemini API calls per day (defaults to 500)
- `GEMINI_IMAGE_RATE_LIMIT_MINUTE` - Maximum Gemini image generation calls per minute (defaults to 5)
- `GEMINI_IMAGE_RATE_LIMIT_DAY` - Maximum Gemini image generation calls per day (defaults to 25)
- `GEMINI_API_KEY` - Your Gemini API key
- `GEMINI_API_ENDPOINT` - Custom Gemini API endpoint
- `GEMINI_PROMPT_WRAPPER` - Custom prompt wrapper for Gemini API calls
- `GOOGLE_SEARCH_ENABLED` - Enable or disable DuckDuckGo search feature (defaults to "true") (Note: Despite the name, this controls DuckDuckGo search)
- `IMAGINE_CHANNELS` - Comma-separated list of channel names where image generation is allowed (if empty, allowed in all channels)
- `POLLINATIONS_API_KEY` - Pollinations API key for image generation (primary provider)
- `TOGETHER_API_KEY` - Together.ai API key for image generation (fallback when Pollinations fails; uses FLUX.1 schnell)
- `GIPHY_API_KEY` - Giphy API key for GIF responses (get one free at https://developers.giphy.com)
- `NEWS_FEEDS` - Comma-separated list of RSS feed URLs for news interjections (prefix with "+" to append to defaults; format: "url|Name" or just "url")
- `DB_HOST`, `DB_NAME`, `DB_USER`, `DB_PASSWORD` - MySQL database credentials

## GIF Responses

The bot can occasionally respond with a reaction GIF instead of text when it determines a GIF would be funnier or more expressive. This uses the Giphy API.

### Configuration

1. Create an app at [developers.giphy.com](https://developers.giphy.com)
2. Copy your API key
3. Add `GIPHY_API_KEY = "your-key"` to your `CrowConfig.toml`

If no key is configured, the bot will never use GIF responses.

### How a GIF is chosen

The model suggests several reply options, some of them GIF searches (`GIF: facepalm`).
Giphy ranks by hidden tags, while the bot judges relevance from each result's title, so a
good GIF can have a title that shares only a word with the search. When someone talks to
the bot directly it works down this list until something is usable:

1. The chosen GIF search, requiring most of its keywords in the title.
2. Each of the model's other GIF searches, the same way.
3. An MST3K-themed GIF. Giphy has no MST3K channel, but a search for `mst3k <mood>` finds
   the show's GIFs, and `@rifftrax <mood>` searches the official RiffTrax channel (the
   MST3K cast's spin-off, with the same old-movie footage). The mood is searched
   alongside each, and a GIF is used only if its title matches the mood, so nothing is
   posted just for being on theme. The pool is small (a few dozen MST3K GIFs plus about
   190 from RiffTrax), so many moods have no match.
4. **A web search for GIFs**, for specific things Giphy lacks (a movie quote, a particular
   scene, a meme). The bot reads Bing's public image results with its animated-GIF filter
   and SafeSearch set to strict (Microsoft retired the official Bing Image Search API and
   Google closed its Custom Search API to new customers, so there is no sanctioned
   alternative that needs no account). Results are judged the same way as Giphy's, by the
   page title and file name. The best ones are then fetched and used only if the file
   really is a GIF (its first bytes say so), is under 8 MB, and sits on a public web
   address; hosts that block hotlinking or serve a web page instead are skipped, and the
   bot never fetches IP addresses, `localhost` or internal-looking names. This is an
   unofficial source and may break or be blocked without notice. When it fails the bot
   simply moves to the next step. Turn it off with `GIF_WEB_SEARCH = "false"`.
5. A text option from the model, if it offered one.
6. The GIF searches again, accepting any result whose title shares at least one keyword.
7. A short "couldn't find a GIF" reply, so a direct request is never left unanswered.

Spontaneous interjections stop after step 2: with nothing good to post they stay silent
rather than guess.

## Image Generation

The bot supports AI-powered image generation via the `!imagine [text]` command. It uses a multi-provider approach with automatic fallback (ordering based on live quality testing):

1. **Cloudflare Workers AI** (primary) — FLUX.2 klein 4B (~96 free images/day), falling back to FLUX.1 schnell; best observed quality and text rendering
2. **Pollinations** — paid gptimage/zimage/flux (if a funded key is set), then the free flux endpoint
3. **Together.ai** (last resort) — FLUX.1 schnell / SDXL if all other providers fail

### Configuration

- Set `IMAGINE_CHANNELS` in your config to restrict image generation to specific channels
- Requires at least one of Cloudflare credentials, `POLLINATIONS_API_KEY`, or `TOGETHER_API_KEY` to be configured
- Uses separate rate limiting from text generation via `GEMINI_IMAGE_RATE_LIMIT_MINUTE` and `GEMINI_IMAGE_RATE_LIMIT_DAY`
- Default image generation limits are more conservative: 5 calls per minute, 25 calls per day

### Rate Limiting

Image generation has its own separate rate limiting system:

- **Per-minute limits**: When the per-minute limit is reached, the bot will automatically retry after the rate limit resets
- **Daily limits**: When the daily limit is reached, image generation is disabled for the rest of the day
- Rate limits are configurable via `GEMINI_IMAGE_RATE_LIMIT_MINUTE` and `GEMINI_IMAGE_RATE_LIMIT_DAY`

### Quota Management

The image generation feature includes automatic quota management:

- If the API returns a `RESOURCE_EXHAUSTED` error with status code 429 indicating quota exhaustion, the bot will automatically disable image generation for the rest of the day
- Users will receive a message: "Image generation quota has been exceeded for today. This feature will be available again tomorrow."
- The quota resets automatically at midnight UTC
- This prevents unnecessary API calls and provides clear feedback to users when the daily quota is reached
