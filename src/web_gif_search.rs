//! General web search for GIFs: a last-resort source when Giphy has nothing.
//!
//! Microsoft retired the Bing Image Search API and Google closed its Custom
//! Search API to new customers, so this reads Bing's public image results page
//! with its "animated GIF" filter and SafeSearch set to strict. That is
//! unofficial and may break or be blocked without notice, so everything here is
//! best effort: any failure means "no result" and the caller moves on.
//!
//! Results come from arbitrary websites, so each candidate is checked before it
//! is ever posted: the URL must point at a public host (the bot fetches it, so
//! it must not be turned against internal addresses), and the file's first
//! bytes must really be a GIF of a size Discord will show.

use anyhow::Result;
use regex::Regex;
use serde::Deserialize;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tracing::warn;

const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
    (KHTML, like Gecko) Chrome/121.0.0.0 Safari/537.36";

/// Largest GIF worth posting; Discord's own upload limit is in this range.
pub const MAX_GIF_BYTES: u64 = 8 * 1024 * 1024;

/// Redirects followed while checking a candidate.
const MAX_REDIRECTS: usize = 4;

/// A result page this large that yields nothing means Bing changed its markup.
const SUSPICIOUSLY_LARGE_PAGE: usize = 50_000;

/// A GIF found by the search, before it has been checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebGif {
    /// Direct URL of the media file.
    pub url: String,
    /// Title of the page it appears on.
    pub title: String,
}

/// The URL for a SafeSearch-strict, animated-GIF image search.
pub fn search_url(query: &str) -> String {
    format!(
        "https://www.bing.com/images/search?q={}&qft=%2Bfilterui%3Aphoto-animatedgif\
         &form=IRFLTR&first=1&count=35&adlt=strict",
        urlencoding::encode(query)
    )
}

/// Each result is an `<a class="iusc" m="{json}">`, the JSON HTML-escaped.
static RESULT_ATTRIBUTE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"class="iusc"[^>]*?\sm="([^"]+)""#).expect("valid regex"));

#[derive(Deserialize)]
struct RawResult {
    /// Media URL.
    murl: Option<String>,
    /// Page title.
    t: Option<String>,
}

/// Pull the results out of a Bing image results page, in page order, skipping
/// duplicates and anything that isn't a public http(s) URL.
pub fn parse_results(html: &str) -> Vec<WebGif> {
    let mut found: Vec<WebGif> = Vec::new();
    for capture in RESULT_ATTRIBUTE.captures_iter(html) {
        let json = html_escape::decode_html_entities(&capture[1]);
        let Ok(raw) = serde_json::from_str::<RawResult>(&json) else {
            continue;
        };
        let Some(url) = raw.murl.filter(|u| is_public_http_url(u)) else {
            continue;
        };
        if found.iter().any(|g| g.url == url) {
            continue;
        }
        found.push(WebGif {
            url,
            title: html_escape::decode_html_entities(&raw.t.unwrap_or_default()).into_owned(),
        });
    }
    found
}

/// Search Bing for animated GIFs matching `query`.
pub async fn search(client: &reqwest::Client, query: &str) -> Result<Vec<WebGif>> {
    let response = client
        .get(search_url(query))
        .header("User-Agent", USER_AGENT)
        .header("Accept-Language", "en-US,en;q=0.9")
        .send()
        .await?
        .error_for_status()?;
    let body = response.text().await?;
    let results = parse_results(&body);
    if results.is_empty() && body.len() > SUSPICIOUSLY_LARGE_PAGE {
        warn!(
            "Bing image search returned a normal-sized page with no results for {:?}; its markup may have changed",
            query
        );
    }
    Ok(results)
}

/// Is this an http(s) URL on a public-looking domain? Rejects IP addresses,
/// `localhost`, single-label and internal-looking names, odd ports and embedded
/// credentials, so a search result can't aim the bot at an internal address.
/// A public-looking name that resolves to a private address is caught later, by
/// [`PublicOnlyResolver`], when the connection is made.
pub fn is_public_http_url(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || !matches!(parsed.port(), None | Some(80) | Some(443))
    {
        return false;
    }
    let Some(url::Host::Domain(domain)) = parsed.host() else {
        return false; // an IP address, or no host at all
    };
    // "localhost." and "printer.local." are the same hosts as without the dot.
    let domain = domain.to_ascii_lowercase();
    let domain = domain.trim_end_matches('.');
    let internal_suffixes = [
        ".localhost",
        ".local",
        ".internal",
        ".lan",
        ".home",
        ".corp",
        ".localdomain",
        ".intranet",
    ];
    domain.contains('.')
        && domain != "localhost"
        && !internal_suffixes.iter().any(|s| domain.ends_with(s))
}

/// Do these bytes begin a GIF file?
pub fn looks_like_gif(bytes: &[u8]) -> bool {
    bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")
}

/// The file's full size, from a ranged (206) or full (200) response.
pub fn total_size(
    status: u16,
    content_range: Option<&str>,
    content_length: Option<u64>,
) -> Option<u64> {
    if status == 206 {
        // "bytes 0-2047/1234567"
        let total = content_range?.rsplit('/').next()?.trim();
        return total.parse().ok(); // "*" (unknown) parses to None
    }
    content_length
}

/// Is this a globally routable address? Loopback, private, link-local,
/// carrier-grade NAT, multicast, documentation, reserved and unspecified
/// addresses are not, and neither are IPv6 forms that embed an IPv4 address.
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || a == 0 // "this network"
                || a >= 240 // reserved
                || (a == 100 && (64..=127).contains(&b)) // carrier-grade NAT
                || (a == 198 && (b == 18 || b == 19))) // benchmarking
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(v4));
            }
            let segments = v6.segments();
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (segments[0] & 0xfe00) == 0xfc00 // unique local
                || (segments[0] & 0xffc0) == 0xfe80 // link-local
                || (segments[0] == 0x2001 && segments[1] == 0x0db8) // documentation
                || segments[0] == 0x2002 // 6to4, embeds an IPv4 address
                || (segments[0] == 0x0064 && segments[1] == 0xff9b)) // NAT64
        }
    }
}

/// The public addresses `host` resolves to (possibly none).
async fn resolve_public(host: &str) -> std::io::Result<Vec<SocketAddr>> {
    let host = host.to_string();
    let all = tokio::task::spawn_blocking(move || {
        (host.as_str(), 0u16)
            .to_socket_addrs()
            .map(|addrs| addrs.collect::<Vec<_>>())
    })
    .await
    .map_err(std::io::Error::other)??;
    Ok(all.into_iter().filter(|a| is_public_ip(a.ip())).collect())
}

/// Resolves names for the checking client, refusing any that point at a
/// non-public address. The connection uses the addresses returned here, so a
/// name can't resolve to one thing for the check and another for the request.
struct PublicOnlyResolver;

impl reqwest::dns::Resolve for PublicOnlyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs = resolve_public(&host).await?;
            if addrs.is_empty() {
                return Err(format!("{host} resolves only to non-public addresses").into());
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// A client for checking candidates: short timeouts, only public addresses,
/// and redirects only to other public http(s) URLs.
pub fn checking_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .dns_resolver(Arc::new(PublicOnlyResolver))
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= MAX_REDIRECTS {
                attempt.error("too many redirects")
            } else if is_public_http_url(attempt.url().as_str()) {
                attempt.follow()
            } else {
                attempt.stop() // leaves a 3xx, which is not a usable GIF
            }
        }))
        .build()
        .expect("Failed to create the GIF checking client")
}

/// Is `url` a real, reachable GIF of a postable size? Reads only the first
/// few bytes. Hosts that block hotlinking or serve a web page fail this.
pub async fn is_usable_gif(client: &reqwest::Client, url: &str) -> bool {
    if !is_public_http_url(url) {
        return false;
    }
    let Ok(mut response) = client
        .get(url)
        .header("Range", "bytes=0-2047")
        .header("Accept", "image/gif,image/*;q=0.8,*/*;q=0.5")
        .send()
        .await
    else {
        return false;
    };
    if !response.status().is_success() {
        return false;
    }
    let headers = response.headers();
    let size = total_size(
        response.status().as_u16(),
        headers
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok()),
        response.content_length(),
    );
    if size.is_some_and(|s| s > MAX_GIF_BYTES) {
        return false;
    }

    // The first chunk may be tiny; gather a few bytes before judging.
    let mut head: Vec<u8> = Vec::new();
    while head.len() < 6 {
        match response.chunk().await {
            Ok(Some(chunk)) => head.extend_from_slice(&chunk),
            _ => break,
        }
    }
    looks_like_gif(&head)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One result as Bing writes it: JSON inside an HTML attribute.
    fn anchor(json: &str) -> String {
        format!(
            r#"<li><div class="imgpt"><a class="iusc" style="height:200px" m="{}" href="/images/search?view=detail">x</a></div></li>"#,
            json.replace('"', "&quot;")
        )
    }

    #[test]
    fn parses_results_skipping_junk_and_duplicates() {
        let page = [
            "<html><body><ul>".to_string(),
            anchor(r#"{"cid":"a","purl":"https://tenor.com/view/x","murl":"https://media.tenor.com/abc/facepalm.gif","t":"Facepalm GIFs | Tenor"}"#),
            anchor(r#"{"murl":"https://media.tenor.com/abc/facepalm.gif","t":"The same GIF again"}"#),
            anchor(r#"{"t":"No media URL"}"#),
            anchor(r#"{"murl":"data:image/gif;base64,R0lGOD","t":"Inline data"}"#),
            anchor(r#"{"murl":"http://127.0.0.1/secret.gif","t":"Internal"}"#),
            "<a class=\"iusc\" m=\"not json\">x</a>".to_string(),
            anchor(r#"{"murl":"http://old.example.com/a/b.gif","t":"Tom &amp; Jerry&#39;s \"best\""}"#),
            "</ul></body></html>".to_string(),
        ]
        .concat();
        assert_eq!(
            parse_results(&page),
            vec![
                WebGif {
                    url: "https://media.tenor.com/abc/facepalm.gif".into(),
                    title: "Facepalm GIFs | Tenor".into()
                },
                WebGif {
                    url: "http://old.example.com/a/b.gif".into(),
                    title: "Tom & Jerry's \"best\"".into()
                },
            ]
        );
        assert!(parse_results("<html>nothing here</html>").is_empty());
    }

    #[test]
    fn the_search_is_strict_safesearch_and_animated_only() {
        let url = search_url("jack sparrow & friends");
        assert!(
            url.starts_with("https://www.bing.com/images/search?q=jack%20sparrow%20%26%20friends&")
        );
        assert!(url.contains("qft=%2Bfilterui%3Aphoto-animatedgif"));
        assert!(url.contains("adlt=strict"));
    }

    #[test]
    fn only_public_web_addresses_are_fetched() {
        for ok in [
            "https://media.tenor.com/abc/x.gif",
            "http://old.example.com/a.gif",
            "https://i.kym-cdn.com/photos/images/original/001/x.gif",
            "https://example.com:443/a.gif",
            "https://64.media.tumblr.com/6/s500",
        ] {
            assert!(is_public_http_url(ok), "{ok}");
        }
        for bad in [
            "",
            "not a url",
            "ftp://example.com/a.gif",
            "file:///etc/passwd",
            "data:image/gif;base64,R0lGOD",
            "http://127.0.0.1/a.gif",
            "http://[::1]/a.gif",
            "http://10.0.0.5/a.gif",
            "http://169.254.169.254/latest/meta-data",
            "http://2130706433/a.gif",
            "http://localhost/a.gif",
            "http://LOCALHOST./a.gif",
            "http://localhost./a.gif",
            "http://printer.local./a.gif",
            "http://intranet./a.gif",
            "http://intranet/a.gif",
            "http://printer.local/a.gif",
            "http://db.internal/a.gif",
            "https://example.com:8080/a.gif",
            "https://user:pw@example.com/a.gif",
            "https://user@example.com/a.gif",
        ] {
            assert!(!is_public_http_url(bad), "{bad}");
        }
    }

    #[test]
    fn recognises_gif_bytes() {
        assert!(looks_like_gif(b"GIF89a\x01\x00"));
        assert!(looks_like_gif(b"GIF87a"));
        for not in [
            &b"<!DOCTYPE html>"[..],
            b"\x89PNG\r\n\x1a\n",
            b"GIF8",
            b"",
            b"gif89a",
        ] {
            assert!(!looks_like_gif(not), "{not:?}");
        }
    }

    #[test]
    fn size_comes_from_the_range_or_the_length() {
        assert_eq!(
            total_size(206, Some("bytes 0-2047/1234567"), Some(2048)),
            Some(1234567)
        );
        assert_eq!(total_size(206, Some("bytes 0-2047/*"), Some(2048)), None);
        assert_eq!(total_size(206, None, Some(2048)), None);
        assert_eq!(total_size(200, None, Some(900)), Some(900));
        assert_eq!(total_size(200, None, None), None);
        // A server that ignores Range and sends everything reports the true size.
        assert_eq!(
            total_size(200, Some("bytes 0-1/99"), Some(5_000_000)),
            Some(5_000_000)
        );
        assert!(total_size(200, None, Some(MAX_GIF_BYTES + 1)).unwrap() > MAX_GIF_BYTES);
    }

    #[tokio::test]
    async fn unfetchable_addresses_are_refused_without_a_request() {
        let client = checking_client();
        for url in [
            "http://127.0.0.1/a.gif",
            "http://localhost/a.gif",
            "ftp://example.com/a.gif",
            "nonsense",
        ] {
            assert!(!is_usable_gif(&client, url).await, "{url}");
        }
    }

    #[test]
    fn only_globally_routable_addresses_count_as_public() {
        for public in [
            "8.8.8.8",
            "93.184.216.34",
            "104.18.0.1",
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
        ] {
            assert!(is_public_ip(public.parse().unwrap()), "{public}");
        }
        for private in [
            "127.0.0.1",
            "127.8.8.8",
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "0.0.0.0",
            "0.1.2.3",
            "255.255.255.255",
            "224.0.0.1",
            "240.0.0.1",
            "100.64.0.1",
            "100.127.255.255",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.9",
            "198.18.0.1",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "fd12:3456::1",
            "ff02::1",
            "2001:db8::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
            "2002:7f00:1::1",
            "64:ff9b::7f00:1",
        ] {
            assert!(!is_public_ip(private.parse().unwrap()), "{private}");
        }
        // Just outside the private ranges.
        for edge in [
            "172.15.255.255",
            "172.32.0.1",
            "100.63.255.255",
            "100.128.0.1",
            "198.17.0.1",
            "198.20.0.1",
        ] {
            assert!(is_public_ip(edge.parse().unwrap()), "{edge}");
        }
    }

    #[tokio::test]
    async fn names_that_resolve_only_to_this_machine_are_refused() {
        // "localhost" comes from the hosts file, so this needs no network.
        assert!(resolve_public("localhost").await.unwrap().is_empty());
        let client = checking_client();
        assert!(!is_usable_gif(&client, "http://localhost.example.com/a.gif").await);
    }
}
