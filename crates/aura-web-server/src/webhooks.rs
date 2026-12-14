//! The URLs a start asks AURA to post its run's events to: the server's
//! allowlist of where AURA may post, reading a start's `x-aura-webhook`
//! headers into the webhooks its run's `Accepted` records, and posting an
//! event to a webhook ([`WebhookDelivery`]).

use std::collections::BTreeSet;

use aura_config::UrlOriginPattern;
use aura_events::event_types::EventType;
use aura_events::header_names::WEBHOOK;
use aura_events::webhooks::Webhook;
use axum::http::HeaderMap;
use reqwest::Url;

mod delivery;

pub(crate) use delivery::WebhookOfRun;
pub use delivery::{DeliveryPolicy, WebhookDelivery};

/// The setting that lists where AURA may post a run's events.
pub const ALLOWLIST_SETTING: &str = "AURA_WEBHOOK_ALLOWLIST";

/// The event types no webhook may ask for: a run sends one for every piece
/// of text or reasoning the model streams.
const STREAMED_PIECE_TYPES: [&str; 2] = ["text_delta", "reasoning"];

/// The most webhooks one start may name.
pub const MOST_WEBHOOKS: usize = 8;

/// The `scheme://host[:port]` patterns of the URLs AURA may post a run's
/// events to.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WebhookAllowlist(Vec<UrlOriginPattern>);

impl WebhookAllowlist {
    pub fn new(patterns: Vec<UrlOriginPattern>) -> Self {
        Self(patterns)
    }

    /// Whether a pattern matches the given URL's scheme, host and port.
    fn admits(&self, url: &Url) -> bool {
        match (url.host_str(), url.port_or_known_default()) {
            (Some(host), Some(port)) => self
                .0
                .iter()
                .any(|pattern| pattern.matches(url.scheme(), host, port)),
            _ => false,
        }
    }
}

/// Reads one pattern of the webhook allowlist setting, with the spaces
/// around it trimmed.
pub fn allowlist_pattern(text: &str) -> Result<UrlOriginPattern, String> {
    UrlOriginPattern::new(text.trim()).map_err(|error| format!("{ALLOWLIST_SETTING}: {error}"))
}

/// Why a start's `x-aura-webhook` headers name no webhook AURA posts to.
///
/// No message repeats a URL, which may hold a secret in its path or query.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidWebhook {
    #[error("this server posts to no webhook: it sets no `{ALLOWLIST_SETTING}`")]
    WebhooksOff,
    #[error("`{WEBHOOK}` must be visible ASCII text")]
    NotText,
    #[error(
        "`{WEBHOOK}` has an item before any webhook's URL: each webhook is \
         `<url>; events=<type>,<type>`"
    )]
    NoUrl,
    #[error("webhook {webhook} has `;` with no `events=` after it, or more than one `;`")]
    NoEvents { webhook: usize },
    #[error("webhook {webhook}'s URL holds a space")]
    SpaceInUrl { webhook: usize },
    #[error("webhook {webhook}'s events hold an empty name")]
    EmptyEventName { webhook: usize },
    #[error(
        "webhook {webhook}'s events hold an item that is not an event type's name: \
         each webhook is `<url>; events=<type>,<type>`"
    )]
    NotAName { webhook: usize },
    #[error("webhook {webhook} names `{name}`, which is not an event type")]
    UnknownEventType { webhook: usize, name: String },
    #[error("webhook {webhook} names `{name}`, which no webhook is sent: a run sends too many")]
    StreamedPieceType { webhook: usize, name: String },
    #[error("a start names at most {MOST_WEBHOOKS} webhooks")]
    TooMany,
    #[error("webhook {webhook}'s URL is not a URL: {reason}")]
    Url { webhook: usize, reason: String },
    #[error("webhook {webhook}'s URL is not an `http` or `https` URL with a host")]
    NotHttp { webhook: usize },
    #[error("webhook {webhook}'s URL carries a user or password")]
    CredentialsInUrl { webhook: usize },
    #[error("webhook {webhook}'s origin `{origin}` matches no pattern in `{ALLOWLIST_SETTING}`")]
    NotAllowed { webhook: usize, origin: String },
}

/// Reads every `x-aura-webhook` header of a start into the webhooks its
/// run posts to. No header gives none.
///
/// Each header holds one webhook or more, separated by commas, so a client
/// whose HTTP stack joins repeated headers into one line with `, ` sends the
/// same webhooks as one that sends a header each. A header is split at each
/// `,`, and each item has the spaces and tabs around it trimmed:
///
/// ```text
/// item  = url OWS ";" OWS "events=" name   ; begins a webhook
///       / name                             ; one more event type of the webhook before it
/// url   = 1*( VCHAR except "," and ";" )
/// name  = 1*( ALPHA / DIGIT / "_" )
/// ```
///
/// So `https://a.example.com/h; events=finished,failed, https://b.example.com/h; events=failed`
/// is two webhooks, as are the same two in a header each.
///
/// A header is refused when it is not visible ASCII, starts with an item
/// that begins no webhook, or holds an item that is neither form. A start
/// naming more than [`MOST_WEBHOOKS`] webhooks is refused. A
/// webhook is refused when it names an empty name, a name that is not an
/// [`EventType`], or `text_delta` or `reasoning`, which a run sends for
/// every piece the model streams. Its URL is refused when it is not an
/// `http` or `https` URL with a host, carries a user or password, or has
/// an origin no pattern of the given allowlist matches. With an empty
/// allowlist, any webhook is refused. A refusal names a webhook by its
/// place among the start's, counted from 1 across every header in order.
pub fn webhooks_from_headers(
    headers: &HeaderMap,
    allowlist: &WebhookAllowlist,
) -> Result<Vec<Webhook>, InvalidWebhook> {
    let mut lines = headers.get_all(WEBHOOK).iter().peekable();
    if lines.peek().is_none() {
        return Ok(Vec::new());
    }
    if allowlist.0.is_empty() {
        return Err(InvalidWebhook::WebhooksOff);
    }
    let mut webhooks_as_written: Vec<WebhookAsWritten<'_>> = Vec::new();
    for line in lines {
        let line = line.to_str().map_err(|_| InvalidWebhook::NotText)?;
        let mut webhook_begun_on_this_line = false;
        for item in line.split(',').map(|item| item.trim_matches([' ', '\t'])) {
            match item.split_once(';') {
                Some((url, events)) => {
                    let webhook = webhooks_as_written.len() + 1;
                    if webhook > MOST_WEBHOOKS {
                        return Err(InvalidWebhook::TooMany);
                    }
                    let first_event_name = events
                        .trim_start_matches([' ', '\t'])
                        .strip_prefix("events=")
                        .filter(|name| !name.contains(';'))
                        .ok_or(InvalidWebhook::NoEvents { webhook })?;
                    let url = url.trim_end_matches([' ', '\t']);
                    if url.contains([' ', '\t']) {
                        return Err(InvalidWebhook::SpaceInUrl { webhook });
                    }
                    webhooks_as_written.push(WebhookAsWritten {
                        url,
                        event_names: vec![first_event_name],
                    });
                    webhook_begun_on_this_line = true;
                }
                None => match webhooks_as_written.last_mut() {
                    Some(webhook) if webhook_begun_on_this_line => webhook.event_names.push(item),
                    _ => return Err(InvalidWebhook::NoUrl),
                },
            }
        }
    }
    webhooks_as_written
        .into_iter()
        .enumerate()
        .map(|(index, written)| webhook(index + 1, &written, allowlist))
        .collect()
}

/// A webhook as a start's header writes it, before its URL and event types
/// are read.
struct WebhookAsWritten<'header> {
    url: &'header str,
    event_names: Vec<&'header str>,
}

/// The webhook at the given place among a start's, read from the way its
/// header writes it.
fn webhook(
    webhook: usize,
    written: &WebhookAsWritten<'_>,
    allowlist: &WebhookAllowlist,
) -> Result<Webhook, InvalidWebhook> {
    let events = written
        .event_names
        .iter()
        .map(|name| event_type(webhook, name))
        .collect::<Result<BTreeSet<_>, _>>()?;
    let url = Url::parse(written.url).map_err(|error| InvalidWebhook::Url {
        webhook,
        reason: error.to_string(),
    })?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(InvalidWebhook::NotHttp { webhook });
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(InvalidWebhook::CredentialsInUrl { webhook });
    }
    // The refusal names the origin the allowlist matched against and not
    // the whole URL, so a path or query never reaches a client or a log.
    if !allowlist.admits(&url) {
        return Err(InvalidWebhook::NotAllowed {
            webhook,
            origin: url.origin().ascii_serialization(),
        });
    }
    Ok(Webhook {
        url: url.to_string(),
        events,
    })
}

/// The event type the given name names, for the webhook at the given place.
/// A name of anything but letters, digits and `_` is never repeated in the
/// refusal, since it may be a URL.
fn event_type(webhook: usize, name: &str) -> Result<EventType, InvalidWebhook> {
    if name.is_empty() {
        return Err(InvalidWebhook::EmptyEventName { webhook });
    }
    if !name
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || character == '_')
    {
        return Err(InvalidWebhook::NotAName { webhook });
    }
    if STREAMED_PIECE_TYPES.contains(&name) {
        return Err(InvalidWebhook::StreamedPieceType {
            webhook,
            name: name.to_owned(),
        });
    }
    EventType::known(name).ok_or_else(|| InvalidWebhook::UnknownEventType {
        webhook,
        name: name.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    fn allowlist(patterns: &[&str]) -> WebhookAllowlist {
        WebhookAllowlist::new(
            patterns
                .iter()
                .map(|pattern| allowlist_pattern(pattern).expect("a pattern"))
                .collect(),
        )
    }

    fn headers(lines: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for line in lines {
            headers.append(
                WEBHOOK,
                HeaderValue::from_str(line).expect("a header value"),
            );
        }
        headers
    }

    fn read(lines: &[&str]) -> Result<Vec<Webhook>, InvalidWebhook> {
        webhooks_from_headers(
            &headers(lines),
            &allowlist(&["https://*.example.com", "http://127.0.0.1:8080"]),
        )
    }

    fn webhook_to(url: &str, names: &[&str]) -> Webhook {
        Webhook {
            url: url.to_owned(),
            events: names
                .iter()
                .map(|name| EventType::known(name).expect("an event type"))
                .collect(),
        }
    }

    #[test]
    fn no_header_is_no_webhook_whatever_the_allowlist() {
        assert_eq!(read(&[]), Ok(Vec::new()));
        assert_eq!(
            webhooks_from_headers(&HeaderMap::new(), &WebhookAllowlist::default()),
            Ok(Vec::new())
        );
    }

    #[test]
    fn a_header_each_reads_as_the_same_webhooks_joined_into_one_line() {
        let separate = read(&[
            "https://a.example.com/hook?team=sre; events=finished,failed",
            "http://127.0.0.1:8080/h; events=tool_complete",
        ]);
        let expected = vec![
            webhook_to(
                "https://a.example.com/hook?team=sre",
                &["finished", "failed"],
            ),
            webhook_to("http://127.0.0.1:8080/h", &["tool_complete"]),
        ];
        assert_eq!(separate, Ok(expected.clone()));
        for merged in [
            "https://a.example.com/hook?team=sre; events=finished,failed, http://127.0.0.1:8080/h; events=tool_complete",
            "https://a.example.com/hook?team=sre;events=finished,failed,http://127.0.0.1:8080/h;events=tool_complete",
            " https://a.example.com/hook?team=sre ;\tevents=finished , failed ,\thttp://127.0.0.1:8080/h; events=tool_complete ",
        ] {
            assert_eq!(read(&[merged]), Ok(expected.clone()), "{merged}");
        }
    }

    #[test]
    fn a_start_names_at_most_eight_webhooks() {
        let webhooks = |count: usize| {
            (1..=count)
                .map(|n| format!("https://a.example.com/{n}; events=finished"))
                .collect::<Vec<_>>()
        };
        let eight = webhooks(MOST_WEBHOOKS);
        let eight: Vec<&str> = eight.iter().map(String::as_str).collect();
        assert_eq!(read(&eight).map(|read| read.len()), Ok(MOST_WEBHOOKS));
        let nine = webhooks(MOST_WEBHOOKS + 1);
        assert_eq!(read(&[&nine.join(", ")]), Err(InvalidWebhook::TooMany));
    }

    #[test]
    fn a_name_given_twice_is_one_event_type() {
        assert_eq!(
            read(&["https://a.example.com/h; events=finished,finished"]),
            Ok(vec![webhook_to("https://a.example.com/h", &["finished"])])
        );
    }

    #[test]
    fn with_no_allowlist_any_webhook_is_refused() {
        assert_eq!(
            webhooks_from_headers(
                &headers(&["https://a.example.com/h; events=finished"]),
                &WebhookAllowlist::default()
            ),
            Err(InvalidWebhook::WebhooksOff)
        );
    }

    #[test]
    fn a_malformed_header_is_refused_without_repeating_a_url() {
        let secret = "https://a.example.com/h?key=SECRET";
        for (line, refusal) in [
            (secret.to_owned(), InvalidWebhook::NoUrl),
            (
                format!("finished, {secret}; events=finished"),
                InvalidWebhook::NoUrl,
            ),
            (
                format!("{secret}; types=finished"),
                InvalidWebhook::NoEvents { webhook: 1 },
            ),
            (
                format!("{secret}; events=finished; events=failed"),
                InvalidWebhook::NoEvents { webhook: 1 },
            ),
            (
                format!("{secret}; events="),
                InvalidWebhook::EmptyEventName { webhook: 1 },
            ),
            (
                format!("{secret}; events=finished,,failed"),
                InvalidWebhook::EmptyEventName { webhook: 1 },
            ),
            (
                format!("{secret}; events=finished, {secret}"),
                InvalidWebhook::NotAName { webhook: 1 },
            ),
            (
                format!("{secret}/a b; events=finished"),
                InvalidWebhook::SpaceInUrl { webhook: 1 },
            ),
        ] {
            let refused = read(&[&line]).expect_err(&line);
            assert_eq!(refused, refusal, "{line}");
            assert!(!refused.to_string().contains("SECRET"), "{refused}");
        }
    }

    #[test]
    fn an_event_type_that_is_unknown_or_streamed_in_pieces_is_refused() {
        for (name, refusal) in [
            (
                "text_delta",
                InvalidWebhook::StreamedPieceType {
                    webhook: 2,
                    name: "text_delta".to_owned(),
                },
            ),
            (
                "reasoning",
                InvalidWebhook::StreamedPieceType {
                    webhook: 2,
                    name: "reasoning".to_owned(),
                },
            ),
            (
                "tool_call_delta",
                InvalidWebhook::UnknownEventType {
                    webhook: 2,
                    name: "tool_call_delta".to_owned(),
                },
            ),
        ] {
            let line = format!(
                "https://a.example.com/h; events=finished, https://b.example.com/h; events=failed,{name}"
            );
            assert_eq!(read(&[&line]), Err(refusal), "{line}");
        }
    }

    #[test]
    fn the_refused_streamed_piece_types_are_event_types() {
        for name in STREAMED_PIECE_TYPES {
            assert!(EventType::known(name).is_some(), "{name}");
        }
    }

    #[test]
    fn a_url_aura_may_not_post_to_is_refused_naming_its_origin_at_most() {
        for (url, refusal) in [
            (
                "ftp://a.example.com/h",
                InvalidWebhook::NotHttp { webhook: 1 },
            ),
            (
                "https://user:SECRET@a.example.com/h",
                InvalidWebhook::CredentialsInUrl { webhook: 1 },
            ),
            (
                "https://other.test/h?key=SECRET",
                InvalidWebhook::NotAllowed {
                    webhook: 1,
                    origin: "https://other.test".to_owned(),
                },
            ),
            (
                "http://a.example.com/h?key=SECRET",
                InvalidWebhook::NotAllowed {
                    webhook: 1,
                    origin: "http://a.example.com".to_owned(),
                },
            ),
            (
                "http://127.0.0.1:9090/h",
                InvalidWebhook::NotAllowed {
                    webhook: 1,
                    origin: "http://127.0.0.1:9090".to_owned(),
                },
            ),
        ] {
            let line = format!("{url}; events=finished");
            let refused = read(&[&line]).expect_err(&line);
            assert_eq!(refused, refusal, "{line}");
            assert!(!refused.to_string().contains("SECRET"), "{refused}");
        }
        assert!(matches!(
            read(&["not a url; events=finished"]),
            Err(InvalidWebhook::SpaceInUrl { webhook: 1 })
        ));
        assert!(matches!(
            read(&["/relative; events=finished"]),
            Err(InvalidWebhook::Url { webhook: 1, .. })
        ));
    }

    #[test]
    fn a_header_that_is_not_visible_ascii_is_refused() {
        let mut headers = HeaderMap::new();
        headers.append(
            WEBHOOK,
            HeaderValue::from_bytes(b"https://a.example.com/\xff; events=finished")
                .expect("a header value"),
        );
        assert_eq!(
            webhooks_from_headers(&headers, &allowlist(&["https://*.example.com"])),
            Err(InvalidWebhook::NotText)
        );
    }

    #[test]
    fn an_allowlist_pattern_is_trimmed_and_a_bad_one_names_the_setting() {
        assert_eq!(
            allowlist_pattern(" https://hooks.example.com ")
                .expect("a pattern")
                .as_str(),
            "https://hooks.example.com"
        );
        let refused = allowlist_pattern("hooks.example.com").expect_err("no scheme");
        assert!(refused.starts_with(ALLOWLIST_SETTING), "{refused}");
    }
}
