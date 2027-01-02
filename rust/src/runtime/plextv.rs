//! rex's side of plex.tv: `claim.py`, `heartbeat.py` and `accountstate.py`.
//!
//! The Python modules are the oracle, request for request: the same hosts, paths,
//! query order, headers in the order they are set, the same claim file beside the
//! catalog, the same threads and cadences and the same log lines. The docs for WHY
//! each request is shaped as it is live on the Python side and in docs/findings.md;
//! this file cites them rather than repeating them.
//!
//! Every URL goes through [`plextv_url`], which `REX_PLEXTV_URL` redirects to a
//! local stub (`tests/test_plextv.py`): these flows WRITE to a plex.tv account, and a
//! test identity claiming or announcing against the real one is what reset the
//! account's tokens on 2026-09-11.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

use super::logging::{error, info, warning};
use crate::hotrow::Field;
use super::upstream;
use super::SharedRuntime;

const EXCHANGE_URL: &str = "https://plex.tv/api/claim/exchange";
const CONNECTIVITY_URL: &str = "https://plex.tv/api/servers/%s/connectivity";
const FEATURES_URL: &str = "https://servers.plex.tv/api/v2/features";
const ACCOUNT_URL: &str = "https://servers.plex.tv/api/v2/user";
const ANNOUNCE_BASE: &str = "https://servers.plex.tv";
const RESOURCES_URL: &str =
    "https://plex.tv/api/v2/resources?includeHttps=1&includeRelay=1&includeIPv6=1";
const CONSENT_URL: &str = "https://servers.plex.tv/api/v2/server/users/%s/view_state_sync";
const STATE_URL: &str = "https://scrobbles.plex.tv/state/%s";
/// The scrobbling state WRITE (#515): a real PMS POSTs the owner's watched/rating
/// changes here -- no account id in the path, the owner is in the body (measured:
/// 201, `tests/fixtures` capture; docs/findings.md). The symmetric write of STATE_URL.
const STATE_PUSH_URL: &str = "https://scrobbles.plex.tv/state";
const SERVICES_URL: &str = "https://servers.plex.tv/api/v2/server/users/services";
const SERVERS_URL: &str = "https://plex.tv/servers.xml";
const PUBSUB_URL: &str = "https://pubsub.plex.tv/sub/eventsource/%s/%s";
const ACCESS_TOKENS_URL: &str = "https://plex.tv/api/v2/server/access_tokens";
const WEBHOOKS_URL: &str = "https://plex.tv/api/v2/server/webhooks";
/// The public, unauthenticated release list a PMS's updater reads.
const DOWNLOADS_URL: &str = "https://plex.tv/api/downloads/5.json";
/// Public Linux release captured in `tests/fixtures/plex_downloads_2026_10_22.json`.
/// Used only until a valid release list or a persisted last-known version is available.
pub(crate) const PMS_VERSION_FALLBACK: &str = "1.43.5.11029-6bf8af3f0";
const VERSION_REREAD: Duration = Duration::from_secs(24 * 3600);
/// `claim.ACCESS_REFRESH_WINDOW`: the 1.42.2 reference's 1.42.2 PMS re-reads the
/// access-token list for an unknown token unless its last read finished about 6 s ago or
/// less (tests/fixtures/plextv_access_tokens_s1422.json).
const ACCESS_REFRESH_WINDOW: Duration = Duration::from_secs(6);
/// `claim.PUBSUB_TIMEOUT` / `PUBSUB_RETRY` (the probe PMS, measured).
const PUBSUB_TIMEOUT: u64 = 20;
const PUBSUB_RETRY: u64 = 15;
const SERVERS_REPUBLISH: u64 = 24 * 3600;
/// Seconds before a new mapping's `servers.xml` plex.tv did not take is sent again;
/// `REX_MAPPING_RETRY_S` shortens it for the suite.
const MAPPING_RETRY: u64 = 60;
/// The least time between two of `suspect`'s checks, doubled up to `SUSPECT_GAP_MAX` while they
/// fail without a 401 and back to this once one is answered: a pubsub refused every PUBSUB_RETRY
/// seconds has plex.tv asked once a minute at most.
const SUSPECT_GAP: Duration = Duration::from_secs(60);
const SUSPECT_GAP_MAX: Duration = Duration::from_secs(600);
/// How long after `notifyFavoritesChange` `suspect` asks: it came in the second of a device's
/// removal, before the DELETE had returned (2026-11-16).
const SUSPECT_NOTIFY_DELAY: Duration = Duration::from_secs(5);

/// `heartbeat.DEFAULT_INTERVAL`: a registration lease is ~40 minutes (measured).
pub(crate) const HEARTBEAT_INTERVAL: u64 = 600;
/// `accountstate.DEFAULT_INTERVAL`.
pub(crate) const ACCOUNT_STATE_INTERVAL: u64 = 1800;
const ACCOUNT_REFRESH_INTERVAL: i64 = 86400;
/// Cycle 47: the owner read and the feature read are 10.8--11.45 s apart.
const ACCOUNT_FEATURE_DELAY: u64 = 11;
pub(crate) const DECRYPT_SECRET_ENV: &str = "REX_SCROBBLING_DECRYPT_SECRET_B64";
const PLEXTV_URL_ENV: &str = "REX_PLEXTV_URL";

/// `claim.plextv_url`: unset is the real service; set, `<base>/<host><path>`.
pub(crate) fn plextv_url(url: &str) -> String {
    match std::env::var(PLEXTV_URL_ENV) {
        Ok(base) if !base.is_empty() => format!(
            "{}/{}",
            base.trim_end_matches('/'),
            url.split_once("://").map_or(url, |(_, rest)| rest)
        ),
        _ => url.to_string(),
    }
}

use super::now;

// -- urllib ------------------------------------------------------------------

/// `urllib.parse.urlencode` over ordered pairs.
fn urlencode(pairs: &[(&str, String)]) -> String {
    pairs
        .iter()
        .map(|(name, value)| {
            format!(
                "{}={}",
                upstream::quote_plus(name),
                upstream::quote_plus(value)
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn reason(status: u16) -> &'static str {
    match status {
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    }
}

/// An `HTTPError` keeps its status and body; anything else is a transport failure.
#[derive(Debug)]
enum Failure {
    Http(u16, Vec<u8>),
    Other(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::Http(status, _) => {
                write!(formatter, "HTTP Error {status}: {}", reason(*status))
            }
            Failure::Other(message) => formatter.write_str(message),
        }
    }
}

/// `urllib.request.urlopen(...).read()`: a status of 400 or more raises.
fn urlopen(
    method: &str,
    url: &str,
    headers: &[(&str, String)],
    body: Option<&[u8]>,
    timeout: u64,
) -> Result<(u16, Vec<u8>), Failure> {
    let (status, response_headers, payload) = upstream::fetch(
        method,
        &plextv_url(url),
        headers,
        body.unwrap_or(b""),
        Duration::from_secs(timeout),
    )
    .map_err(|error| Failure::Other(format!("<urlopen error {error}>")))?;
    if status >= 400 {
        return Err(Failure::Http(status, payload));
    }
    Ok((status, inflate(&response_headers, payload).map_err(Failure::Other)?))
}

/// `claim.read_body`: plex.tv gzips its answer whenever a PMS's `Accept-Encoding: gzip`
/// asks for it (the device PUT and the claim exchange both, in the fixture).
fn inflate(headers: &[(String, String)], payload: Vec<u8>) -> Result<Vec<u8>, String> {
    let gzipped = headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("content-encoding") && value.eq_ignore_ascii_case("gzip")
    });
    if !gzipped {
        return Ok(payload);
    }
    let mut out = Vec::new();
    let mut decoded = flate2::read::GzDecoder::new(payload.as_slice())
        .take((upstream::MAX_BODY_BYTES + 1) as u64);
    std::io::Read::read_to_end(&mut decoded, &mut out).map_err(|error| error.to_string())?;
    if out.len() > upstream::MAX_BODY_BYTES {
        return Err("upstream body too large".to_string());
    }
    Ok(out)
}

/// `repr(bytes)`, which is what `"%s" % body` prints for a response body.
fn bytes_repr(bytes: &[u8]) -> String {
    let quote = if bytes.contains(&b'\'') && !bytes.contains(&b'"') {
        '"'
    } else {
        '\''
    };
    let mut out = format!("b{quote}");
    for &byte in bytes {
        match byte {
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            _ if byte as char == quote => {
                out.push('\\');
                out.push(quote);
            }
            0x20..=0x7e => out.push(byte as char),
            _ => out.push_str(&format!("\\x{byte:02x}")),
        }
    }
    out.push(quote);
    out
}

// -- ElementTree, as far as these documents need it ----------------------------

#[derive(Debug, Clone)]
struct Element {
    name: String,
    attrs: HashMap<String, String>,
    children: Vec<Element>,
}

impl Element {
    fn get(&self, name: &str) -> Option<&str> {
        self.attrs.get(name).map(String::as_str)
    }

    /// `Element.iter(tag)`: this element and every descendant, document order.
    fn iter<'a>(&'a self, tag: &str, out: &mut Vec<&'a Element>) {
        if self.name == tag {
            out.push(self);
        }
        for child in &self.children {
            child.iter(tag, out);
        }
    }

    fn all(&self, tag: &str) -> Vec<&Element> {
        let mut out = Vec::new();
        self.iter(tag, &mut out);
        out
    }
}

fn unescape(text: &str) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = text;
    while let Some(index) = rest.find('&') {
        out.push_str(&rest[..index]);
        let end = rest[index..]
            .find(';')
            .ok_or_else(|| "not well-formed (invalid token)".to_string())?;
        let entity = &rest[index + 1..index + end];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ => {
                let code = if let Some(hex) = entity.strip_prefix("#x") {
                    u32::from_str_radix(hex, 16).ok()
                } else if let Some(decimal) = entity.strip_prefix('#') {
                    decimal.parse().ok()
                } else {
                    None
                };
                out.push(
                    code.and_then(char::from_u32)
                        .ok_or_else(|| format!("undefined entity &{entity};"))?,
                );
            }
        }
        rest = &rest[index + end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// `ET.fromstring`: the root element, or the parse error that raises there.
fn parse_xml(bytes: &[u8]) -> Result<Element, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "not well-formed (invalid token)")?;
    let mut stack: Vec<Element> = Vec::new();
    let mut root = None;
    let mut rest = text;
    loop {
        let Some(start) = rest.find('<') else {
            if !rest.trim().is_empty() && root.is_some() {
                return Err("junk after document element".to_string());
            }
            break;
        };
        if root.is_some() && !rest[..start].trim().is_empty() {
            return Err("junk after document element".to_string());
        }
        rest = &rest[start..];
        if rest.starts_with("<?") {
            let end = rest.find("?>").ok_or("unclosed token")?;
            rest = &rest[end + 2..];
            continue;
        }
        if rest.starts_with("<!--") {
            let end = rest.find("-->").ok_or("unclosed token")?;
            rest = &rest[end + 3..];
            continue;
        }
        if rest.starts_with("<!") {
            let end = rest.find('>').ok_or("unclosed token")?;
            rest = &rest[end + 1..];
            continue;
        }
        let end = find_tag_end(rest).ok_or("unclosed token")?;
        let tag = &rest[1..end];
        rest = &rest[end + 1..];
        if let Some(name) = tag.strip_prefix('/') {
            let element = stack.pop().ok_or("not well-formed (invalid token)")?;
            if element.name != name.trim() {
                return Err("mismatched tag".to_string());
            }
            match stack.last_mut() {
                Some(parent) => parent.children.push(element),
                None => root = Some(element),
            }
            continue;
        }
        if root.is_some() {
            return Err("junk after document element".to_string());
        }
        let closed = tag.ends_with('/');
        let body = tag.trim_end_matches('/');
        let name_end = body.find(|c: char| c.is_whitespace()).unwrap_or(body.len());
        let name = &body[..name_end];
        if name.is_empty() {
            return Err("not well-formed (invalid token)".to_string());
        }
        let mut attrs = HashMap::new();
        let mut rest_attrs = body[name_end..].trim_start();
        while !rest_attrs.is_empty() {
            let equals = rest_attrs
                .find('=')
                .ok_or("not well-formed (invalid token)")?;
            let key = rest_attrs[..equals].trim();
            let after = rest_attrs[equals + 1..].trim_start();
            let quote = after
                .chars()
                .next()
                .ok_or("not well-formed (invalid token)")?;
            if quote != '"' && quote != '\'' {
                return Err("not well-formed (invalid token)".to_string());
            }
            let close = after[1..]
                .find(quote)
                .ok_or("not well-formed (invalid token)")?;
            attrs.insert(key.to_string(), unescape(&after[1..1 + close])?);
            rest_attrs = after[close + 2..].trim_start();
        }
        let element = Element {
            name: name.to_string(),
            attrs,
            children: Vec::new(),
        };
        if closed {
            match stack.last_mut() {
                Some(parent) => parent.children.push(element),
                None => root = Some(element),
            }
        } else {
            stack.push(element);
        }
    }
    if !stack.is_empty() {
        return Err("no element found".to_string());
    }
    root.ok_or_else(|| "no element found".to_string())
}

fn find_tag_end(text: &str) -> Option<usize> {
    let mut quote = None;
    for (index, c) in text.char_indices().skip(1) {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(open), _) if c == open => quote = None,
            (None, '>') => return Some(index),
            _ => {}
        }
    }
    None
}

// -- claim.py --------------------------------------------------------------------

/// `claim.Claim`: the claimed identity, persisted in `claim_state.json`.
#[derive(Debug, Clone)]
pub(crate) struct Claim {
    pub machine: String,
    pub name: String,
    pub version: String,
    path: PathBuf,
    pub token: Option<String>,
    pub owner: Option<String>,
    pub email: Option<String>,
    pub feature_uuids: Vec<String>,
    pub account_id: Option<i64>,
    pub view_state_cursor: Option<String>,
    /// The access-token list as last read, sorted: kept in the claim file, so a start whose
    /// read fails still lets the owner's and shared users' clients in.
    pub access_tokens: Vec<String>,
    /// The shares among them, by token: whose account each is and what it grants
    /// (`accounts::Grant`), so a start whose read fails still knows who is asking.
    pub access_grants: Vec<(String, super::accounts::Grant)>,
    /// When plex.tv first answered 401 to a call made with `token` (`verdict`), until one is
    /// answered 2xx again. Memory only: a start finds out again on its first calls.
    pub refused_since: Option<i64>,
    /// When `suspect` last asked plex.tv, and how long until it may ask again, and whether a check
    /// is waiting to. Memory only.
    pub suspected: Option<(std::time::Instant, Duration)>,
    pub suspect_pending: bool,
    /// The SHA-256 of the last `REX_CLAIM` code sent to plex.tv (`claim_on_start`), which a
    /// restart still carries and must not send again.
    pub tried_claim: Option<String>,
    /// The owner signed rex out (`DELETE /rex/claim`): the next start drops the claim.
    signed_out: bool,
    /// The public IPv4 and port rex-direct's name points at (`rexdirect::public_mapping`), which
    /// the SERVER record carries as a real PMS's carries its Remote Access mapping (`publish`).
    /// Memory only: a start reads it from the provider or the kept answer.
    pub public: Option<(String, u16)>,
}

pub(crate) type SharedClaim = Arc<Mutex<Claim>>;

fn optional_string(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) => Some(text.clone()),
        _ => None,
    }
}

impl Claim {
    pub(crate) fn load(machine: &str, path: PathBuf, name: &str, version: &str) -> Self {
        let mut claim = Self {
            machine: machine.to_string(),
            name: name.to_string(),
            version: version.to_string(),
            path,
            token: None,
            owner: None,
            email: None,
            feature_uuids: Vec::new(),
            account_id: None,
            view_state_cursor: None,
            access_tokens: Vec::new(),
            access_grants: Vec::new(),
            refused_since: None,
            suspected: None,
            suspect_pending: false,
            tried_claim: None,
            signed_out: false,
            public: None,
        };
        if !claim.path.exists() {
            return claim;
        }
        let state = std::fs::read(&claim.path)
            .map_err(|error| error.to_string())
            .and_then(|bytes| {
                serde_json::from_slice::<Value>(&bytes).map_err(|error| error.to_string())
            });
        match state {
            Ok(state) if state.get("machine").and_then(Value::as_str) == Some(machine) => {
                if let Some(version) = state.get("version").and_then(Value::as_str).filter(|version| {
                    pms_version_shape(version)
                        && pms_version_numbers(version) > pms_version_numbers(&claim.version)
                }) {
                    claim.version = version.to_string();
                }
                claim.token = optional_string(state.get("token"));
                claim.owner = optional_string(state.get("owner"));
                claim.email = optional_string(state.get("email"));
                let mut uuids = state
                    .get("feature_uuids")
                    .and_then(Value::as_array)
                    .map(|rows| {
                        rows.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                uuids.sort();
                uuids.dedup();
                claim.feature_uuids = uuids;
                claim.tried_claim = optional_string(state.get("tried_claim"));
                claim.account_id = state.get("account_id").and_then(Value::as_i64);
                claim.view_state_cursor = optional_string(state.get("view_state_cursor"));
                let mut tokens = state
                    .get("access_tokens")
                    .and_then(Value::as_array)
                    .map(|rows| {
                        rows.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                tokens.sort();
                tokens.dedup();
                claim.access_tokens = tokens;
                claim.access_grants = state
                    .get("access_grants")
                    .and_then(Value::as_object)
                    .map(|grants| {
                        grants
                            .iter()
                            .filter_map(|(token, grant)| Some((token.clone(), super::accounts::Grant::from_value(grant)?)))
                            .collect()
                    })
                    .unwrap_or_default();
                claim.access_grants.sort_by(|left, right| left.0.cmp(&right.0));
                if state.get("signed_out").and_then(Value::as_bool) == Some(true) {
                    // Before anything reads the token: nothing of this start is the old account's.
                    info!("signed out of Plex: the claim by {} is dropped", claim.owner.as_deref().unwrap_or("None"));
                    claim.drop_account();
                    claim.save();
                    return claim;
                }
                info!(
                    "loaded claim for {} (owner {})",
                    claim.machine,
                    claim.owner.as_deref().unwrap_or("None")
                );
            }
            Ok(_) => {
                // A different machineIdentifier is a different server; its claim does
                // not transfer.
                warning!("stored claim is for another machineIdentifier; ignoring");
            }
            Err(message) => error!("could not read claim state: {message}"),
        }
        claim
    }

    pub(crate) fn claimed(&self) -> bool {
        self.token.as_deref().is_some_and(|token| !token.is_empty())
    }

    /// Records that the owner, who holds the claim's own `token`, signed rex out. Whether it is on
    /// disk; None for any other token, checked here as another claim can take this one's place.
    fn sign_out(&mut self, token: &str) -> Option<bool> {
        if !self.claimed() || self.token.as_deref() != Some(token) {
            return None;
        }
        // Failing to write it a second time takes back nothing already written.
        let before = std::mem::replace(&mut self.signed_out, true);
        let saved = self.save();
        if !saved {
            self.signed_out = before;
        }
        Some(saved)
    }

    /// What goes with a dropped claim: its account, token and lists. The machineIdentifier, the
    /// version and the spent claim code stay.
    fn drop_account(&mut self) {
        self.token = None;
        self.owner = None;
        self.email = None;
        self.account_id = None;
        self.feature_uuids.clear();
        self.view_state_cursor = None;
        self.access_tokens.clear();
        self.access_grants.clear();
        self.refused_since = None;
        self.signed_out = false;
    }

    /// `json.dump` of the state, in its key order and separators, then `chmod 0600`. Whether it
    /// was written.
    fn save(&self) -> bool {
        let string = |value: &Option<String>| {
            value
                .as_ref()
                .map_or_else(|| "null".to_string(), |text| python_json_string(text))
        };
        let document = format!(
            "{{\"machine\": {}, \"version\": {}, \"token\": {}, \"owner\": {}, \"email\": {}, \"feature_uuids\": [{}], \"account_id\": {}, \"view_state_cursor\": {}, \"access_tokens\": [{}]{}{}{}}}",
            python_json_string(&self.machine),
            python_json_string(&self.version),
            string(&self.token),
            string(&self.owner),
            string(&self.email),
            self.feature_uuids
                .iter()
                .map(|uuid| python_json_string(uuid))
                .collect::<Vec<_>>()
                .join(", "),
            self.account_id
                .map_or_else(|| "null".to_string(), |id| id.to_string()),
            string(&self.view_state_cursor),
            self.access_tokens
                .iter()
                .map(|token| python_json_string(token))
                .collect::<Vec<_>>()
                .join(", "),
            // Only once there are shares, so a file with none is byte for byte the old one.
            if self.access_grants.is_empty() {
                String::new()
            } else {
                format!(
                    ", \"access_grants\": {}",
                    Value::Object(
                        self.access_grants.iter().map(|(token, grant)| (token.clone(), grant.to_value())).collect()
                    )
                )
            },
            self.tried_claim
                .as_ref()
                .map_or_else(String::new, |tried| format!(", \"tried_claim\": {}", python_json_string(tried))),
            if self.signed_out { ", \"signed_out\": true" } else { "" },
        );
        // The claim holds the server's token: owner-only from its first byte, and whole or as
        // it was -- a claim cut short by a crash is a server to claim again, the exchange that
        // reset the account's tokens on 2026-09-11.
        let result = crate::platform::write_atomic(&self.path, document.as_bytes(), true);
        if let Err(message) = &result {
            error!("could not persist claim state: {message}");
        }
        result.is_ok()
    }

    /// `Claim._headers`, in its order.
    fn headers(&self) -> Vec<(&'static str, String)> {
        vec![
            ("X-Plex-Client-Identifier", self.machine.clone()),
            ("X-Plex-Product", "Plex Media Server".to_string()),
            ("X-Plex-Version", self.version.clone()),
            ("X-Plex-Platform", "Linux".to_string()),
            ("X-Plex-Platform-Version", "6.1".to_string()),
            ("X-Plex-Device", "PC".to_string()),
            ("X-Plex-Device-Name", self.name.clone()),
            ("X-Plex-Provides", "server".to_string()),
            ("Accept", "application/xml".to_string()),
        ]
    }

    /// `Claim.pms_headers`: what a real PMS sends on every claim and registration call,
    /// in its order (tests/fixtures/plextv_registration_s1422.json).
    pub(super) fn pms_headers(&self, agent: &str, accept_encoding: bool) -> Vec<(&'static str, String)> {
        let mut headers = vec![
            ("User-Agent", format!("{agent}/{}", self.version)),
            ("Accept", "*/*".to_string()),
        ];
        if accept_encoding {
            headers.push(("Accept-Encoding", "gzip".to_string()));
        }
        headers.extend([
            ("X-Plex-Client-Identifier", self.machine.clone()),
            ("X-Plex-Version", self.version.clone()),
            ("X-Plex-Provides", "server".to_string()),
            ("X-Plex-Platform", "Linux".to_string()),
            ("X-Plex-Product", "Plex Media Server".to_string()),
            ("X-Plex-Platform-Version", "6.1".to_string()),
            ("X-Plex-Device-Name", self.name.clone()),
            ("X-Plex-Device", "PC".to_string()),
            ("X-Plex-Model", "x86_64".to_string()),
            ("X-Plex-Device-Vendor", "Docker".to_string()),
        ]);
        headers
    }

    /// `owner_features`: the named defaults unioned with the account's UUIDs, sorted.
    pub(crate) fn owner_features(&self, named: &str) -> String {
        let mut values = named
            .split(',')
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>();
        values.extend(self.feature_uuids.iter().cloned());
        values.sort();
        values.dedup();
        values.join(",")
    }
}

/// `json.dumps` of a string: ASCII only, `\uXXXX` for the rest.
fn python_json_string(text: &str) -> String {
    let mut out = String::from("\"");
    for unit in text.encode_utf16() {
        match unit {
            0x22 => out.push_str("\\\""),
            0x5c => out.push_str("\\\\"),
            0x0a => out.push_str("\\n"),
            0x0d => out.push_str("\\r"),
            0x09 => out.push_str("\\t"),
            0x08 => out.push_str("\\b"),
            0x0c => out.push_str("\\f"),
            0x20..=0x7e => out.push(unit as u8 as char),
            _ => out.push_str(&format!("\\u{unit:04x}")),
        }
    }
    out.push('"');
    out
}

fn snapshot(claim: &SharedClaim) -> Claim {
    claim
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// The claim's own server token, the only token rex asks plex.tv, Plex's agent and
/// rex-direct's provider with; rex reads no account token (2026-10-19). Measured 2026-10-15
/// (findings, "A claimed server needs no account token"): it answers the announce,
/// `/api/v2/resources` and Plex's metadata agent as the account token does. An announce with
/// the account token rewrote the account's "zurg" device row on 2026-09-11 (findings,
/// "Collateral change to the Plex account"; card #293), as plex.tv applies `PUT /devices/{id}`
/// to the device that owns the token.
pub(crate) fn claim_token(claim: &SharedClaim) -> Option<String> {
    snapshot(claim).token.filter(|token| !token.is_empty())
}

/// plex.tv's answer to a call made with the claim's server token `token`. Measured 2026-11-16
/// (findings, "A claim whose device was removed"): once the server's device is removed on
/// plex.tv, every call rex makes with that token is a 401 -- the access-token list, the owner
/// read, the webhooks, the resources check, the device PUT, `servers.xml` -- and pubsub a 403;
/// the features read still answered 200, so only the calls passed here count. A 401 marks the
/// claim refused, a 2xx clears it; a 403, a 5xx and a network failure say nothing about the
/// token. Under the claim's lock and only for the token it still holds, so three threads
/// refused in the same second log once and an old call's 401 never marks a newer claim.
pub(crate) fn verdict(claim: &SharedClaim, token: &str, status: u16) {
    let mut state = claim.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if token.is_empty() || state.token.as_deref() != Some(token) {
        return;
    }
    match status {
        401 if state.refused_since.is_none() => {
            state.refused_since = Some(now());
            warning!(
                "plex.tv refused the claim's server token (401): the claim by {} no longer works and the Plex apps cannot see rex; claim it again (POST /myplex/claim?token=<code from https://www.plex.tv/claim>) to replace it",
                state.owner.as_deref().unwrap_or("None")
            );
        }
        200..=299 if state.refused_since.take().is_some() => {
            info!("plex.tv accepts the claim's server token again");
        }
        _ => {}
    }
}

/// When plex.tv refused the claim's token (`verdict`), if it still does.
pub(crate) fn refused_since(claim: &SharedClaim) -> Option<i64> {
    let state = claim.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    state.refused_since.filter(|_| state.claimed())
}

/// A sign that plex.tv may no longer take the claim's server token, from something that cannot say
/// so itself: pubsub's `notifyFavoritesChange`, its 403, and rex-direct's provider refusing the token.
/// Measured 2026-11-16 (findings, "A claim whose device was removed"): removing the server's device
/// left rex's pubsub stream open, with no 403, and sent `notifyFavoritesChange` on it in the second of
/// the removal; the same message comes when another device of the account is added, a fresh token's
/// first calls can answer 403, and the provider's 401 is also a wrong key's, so none marks the claim.
/// Each has plex.tv asked, `delay` on, on a thread of its own, with the access-token read, whose 401
/// `verdict` takes as it takes any: seen within seconds, not at the next heartbeat (up to 10 min).
/// One check at a time, at most once per gap (`SUSPECT_GAP`, doubling to `SUSPECT_GAP_MAX` while the
/// read fails without a 401); a sign inside the gap waits for its end rather than being lost. None
/// while the claim is already refused (the heartbeat sees it accepted again); nothing is exchanged
/// or dropped.
pub(crate) fn suspect(claim: &SharedClaim, why: &str, delay: Duration) {
    let wait = {
        let mut state = claim.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        // ponytail: a sign arriving while a check waits is folded into it; a removal's notice in the
        // second before that check asks can be answered 200 and wait for the heartbeat. Narrow (it
        // needs another notice 5 s before); run the check again for such a sign if it is ever seen.
        if !state.claimed() || state.refused_since.is_some() || state.suspect_pending {
            return;
        }
        state.suspect_pending = true;
        state.suspected.map_or(Duration::ZERO, |(at, gap)| gap.saturating_sub(at.elapsed())).max(delay)
    };
    let (claim, why) = (Arc::clone(claim), why.to_string());
    let _ = thread::Builder::new().name("rex-claim-check".to_string()).spawn(move || {
        thread::sleep(wait);
        {
            let mut state = claim.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            state.suspect_pending = false;
            if !state.claimed() || state.refused_since.is_some() {
                return;
            }
            let gap = state.suspected.map_or(SUSPECT_GAP, |(_, gap)| gap);
            state.suspected = Some((std::time::Instant::now(), gap));
        }
        info!("{why}; asking plex.tv whether the claim's server token still works");
        let read = fetch_access_tokens(&claim, None);
        if let Err(message) = &read {
            error!("access tokens read failed: {message}");
        }
        if let Some((_, gap)) = &mut claim.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).suspected {
            *gap = if read.is_ok() { SUSPECT_GAP } else { (*gap * 2).min(SUSPECT_GAP_MAX) };
        }
    });
}

/// `urlopen` for a call made with the claim's server token `token`, telling `verdict` its answer.
fn urlopen_as(
    claim: &SharedClaim,
    token: &str,
    method: &str,
    url: &str,
    headers: &[(&str, String)],
    body: Option<&[u8]>,
    timeout: u64,
) -> Result<(u16, Vec<u8>), Failure> {
    let result = urlopen(method, url, headers, body, timeout);
    if let Ok((status, _)) | Err(Failure::Http(status, _)) = &result {
        verdict(claim, token, *status);
    }
    result
}

/// Read only the shared wire identity, not a copy of the credentials and grants.
pub(crate) fn version(claim: &SharedClaim) -> String {
    claim.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).version.clone()
}

fn pms_version_numbers(version: &str) -> Option<[u64; 4]> {
    let mut parts = version.split_once('-')?.0.split('.');
    let numbers = [
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    ];
    parts.next().is_none().then_some(numbers)
}

/// A PMS version as plex.tv's release list spells one: `1.43.4.10903-e5521bd8c`.
fn pms_version_shape(version: &str) -> bool {
    version.split_once('-').is_some_and(|(number, build)| {
        pms_version_numbers(version).is_some()
            && number.split('.').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
            && !build.is_empty()
            && build.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

/// Only the public Linux PMS entry describes the server identity we advertise.
/// NAS builds, Plex clients and unsupported download entries must not select it.
fn release_version(list: &Value) -> Option<&str> {
    list["computer"]["Linux"]["version"]
        .as_str()
        .filter(|version| pms_version_shape(version))
}

fn latest_pms_version(claim: &Claim) -> Option<String> {
    let headers = claim.pms_headers("PlexMediaServer", true);
    let (status, body) = urlopen("GET", DOWNLOADS_URL, &headers, None, 10).ok()?;
    if status != 200 {
        return None;
    }
    let list: Value = serde_json::from_slice(&body).ok()?;
    release_version(&list).map(str::to_string)
}

/// Refresh the single identity used by clients, discovery and plex.tv, and keep it.
pub(crate) fn refresh_version(claim: &SharedClaim) {
    if read_version(claim) {
        claim.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).save();
    }
}

/// `refresh_version` for a command beside a running rex, which owns `claim_state.json`: a copy read
/// before a sign-out or a new claim and written after it would undo that. Whether it changed.
pub(crate) fn read_version(claim: &SharedClaim) -> bool {
    let current = snapshot(claim);
    let Some(latest) = latest_pms_version(&current) else {
        warning!("plex.tv's release list did not answer; retaining PMS {}", current.version);
        return false;
    };
    let mut state = claim.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    // An older/stale release-list response must not roll back a last-known newer build.
    if pms_version_numbers(&latest) < pms_version_numbers(&state.version) {
        warning!("plex.tv's release list returned older PMS {latest}; retaining {}", state.version);
        return false;
    }
    if latest != state.version {
        info!("reporting Plex Media Server version {latest} to clients");
        state.version = latest;
        return true;
    }
    false
}

/// Re-read the release list every day; the server starts this once, claimed or not.
pub(crate) fn watch_version(claim: &SharedClaim) {
    let claim = Arc::clone(claim);
    let _ = thread::Builder::new().name("rex-pms-version".to_string()).spawn(move || loop {
        thread::sleep(VERSION_REREAD);
        refresh_version(&claim);
    });
}

/// `Claim.exchange`: redeem a `claim-…` token for this server's own token.
pub(crate) fn exchange(claim: &SharedClaim, claim_token: &str) -> Result<(), String> {
    let current = snapshot(claim);
    let url = format!(
        "{EXCHANGE_URL}?{}",
        urlencode(&[("token", claim_token.to_string())])
    );
    let headers = current.pms_headers("PlexMediaServer", true);
    let (_, body) =
        urlopen("POST", &url, &headers, Some(b""), 30).map_err(|failure| failure.to_string())?;
    let root = parse_xml(&body)?;
    let token = root
        .get("authToken")
        .filter(|token| !token.is_empty())
        .or_else(|| root.get("authenticationToken"))
        .filter(|token| !token.is_empty())
        .ok_or_else(|| "claim exchange returned no authToken".to_string())?
        .to_string();
    let owner = {
        let mut state = claim
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.token = Some(token);
        state.owner = root.get("username").map(str::to_string);
        state.email = root.get("email").map(str::to_string);
        // The pubsub path names the account; the exchange answer already carries it.
        state.account_id = root
            .get("id")
            .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|id| id.parse::<i64>().ok());
        // Nothing of a refused claim this one replaces carries over: its account's features,
        // cloud cursor and the tokens it let in are another claim's, maybe another account's.
        state.feature_uuids.clear();
        state.view_state_cursor = None;
        state.access_tokens.clear();
        state.access_grants.clear();
        state.refused_since = None;
        state.signed_out = false;
        state.suspected = None;
        state.save();
        state.owner.clone()
    };
    info!(
        "CLAIMED by {}; server token stored",
        owner.as_deref().unwrap_or("None")
    );
    Ok(())
}

fn fetch_features(claim: &Claim) -> Result<Vec<String>, String> {
    let Some(token) = claim.token.clone().filter(|token| !token.is_empty()) else {
        return Ok(Vec::new());
    };
    let url = format!("{FEATURES_URL}?{}", urlencode(&[("X-Plex-Token", token)]));
    let (_, body) =
        urlopen("GET", &url, &claim.headers(), None, 30).map_err(|failure| failure.to_string())?;
    let root = parse_xml(&body)?;
    let mut uuids = root
        .all("feature")
        .into_iter()
        .filter_map(|node| node.get("uuid").filter(|uuid| !uuid.is_empty()))
        .map(str::to_string)
        .collect::<Vec<_>>();
    uuids.sort();
    uuids.dedup();
    Ok(uuids)
}

fn fetch_account_id(claim: &SharedClaim) -> Result<Option<i64>, String> {
    fetch_account(claim).map(|(id, _)| id)
}

/// The owner's id and track settings from the one `/api/v2/user` read.
fn fetch_account(shared: &SharedClaim) -> Result<(Option<i64>, Option<crate::mediainfo::TrackPrefs>), String> {
    let claim = &snapshot(shared);
    let Some(token) = claim.token.clone().filter(|token| !token.is_empty()) else {
        return Ok((None, None));
    };
    let url = format!(
        "{ACCOUNT_URL}?{}",
        urlencode(&[
            ("includeSubscriptions", "1".to_string()),
            ("includeProviders", "1".to_string())
        ])
    );
    let mut headers = claim.headers();
    headers.push(("X-Plex-Token", token.clone()));
    let (_, body) =
        urlopen_as(shared, &token, "GET", &url, &headers, None, 30).map_err(|failure| failure.to_string())?;
    let root = parse_xml(&body)?;
    let id = root
        .get("id")
        .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|id| id.parse::<i64>().ok())
        .ok_or_else(|| "account response returned no numeric id".to_string())?;
    let prefs = root.all("profile").first().map(|profile| profile_prefs(profile));
    Ok((Some(id), prefs))
}

/// `ensure_account_id`: acquire and persist the owner id an older claim file lacks.
fn ensure_account_id(claim: &SharedClaim) -> Result<Option<i64>, String> {
    let current = snapshot(claim);
    if current.account_id.is_some() || !current.claimed() {
        return Ok(current.account_id);
    }
    let fetched = fetch_account_id(claim)?;
    let mut state = claim
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if state.account_id.is_none() {
        state.account_id = fetched;
        state.save();
    }
    Ok(state.account_id)
}

pub(super) fn uuid4() -> String {
    let mut bytes = [0_u8; 16];
    // `platform::random_bytes` has the Windows half: `/dev/urandom` does not open there, and
    // every uuid -- a minted `transient-` token among them -- was all zeros.
    crate::platform::random_bytes(&mut bytes).expect("the OS random source");
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// `announce_connectivity`: `PUT /api/servers/{id}/connectivity`, a real PMS asking plex.tv
/// to test its reachability under an asyncIdentifier of its own; the verdict comes back
/// over pubsub. `(status, body[:200])`; an HTTP error is an answer, a transport failure
/// is not.
pub(crate) fn announce_connectivity(
    claim: &SharedClaim,
    async_identifier: &str,
) -> Result<(String, String), String> {
    let current = snapshot(claim);
    let Some(token) = current.token.clone().filter(|token| !token.is_empty()) else {
        return Ok(("None".to_string(), "not claimed".to_string()));
    };
    let url = format!(
        "{}?{}",
        CONNECTIVITY_URL.replace("%s", &current.machine),
        urlencode(&[
            ("X-Plex-Token", token),
            ("asyncIdentifier", async_identifier.to_string())
        ])
    );
    let clip = |body: &[u8]| bytes_repr(&body[..body.len().min(200)]);
    let headers = current.pms_headers("PlexMediaServer", true);
    match urlopen("PUT", &url, &headers, Some(b""), 30) {
        Ok((status, body)) => Ok((status.to_string(), clip(&body))),
        Err(Failure::Http(status, body)) => Ok((status.to_string(), clip(&body))),
        Err(Failure::Other(message)) => Err(message),
    }
}

/// `Claim.fetch_access_tokens`: every token plex.tv lets reach this server -- its own, the
/// owner's devices' and shared users' -- one `<token>` row each; `tokenDisabled="1"` is not
/// let in. Each maps to its account: an owned `type="device"` row is the owner's, a
/// `type="server"` row a share, named by its `<invited>` user and granting its `<sections>`
/// and `<settings>` (`tests/fixtures/plextv_access_tokens_shared_s1434.json`).
fn fetch_access_tokens(shared: &SharedClaim, unknown: Option<&str>) -> Result<HashMap<String, super::accounts::Grant>, String> {
    let claim = &snapshot(shared);
    let token = claim.token.clone().unwrap_or_default();
    let mut pairs = vec![("auth_token", token.clone())];
    if let Some(unknown) = unknown.filter(|unknown| !unknown.is_empty()) {
        pairs.push(("unknownToken", unknown.to_string()));
    }
    let url = format!("{ACCESS_TOKENS_URL}?{}", urlencode(&pairs));
    let mut headers = claim.pms_headers("PlexMediaServer", true);
    headers.push(("X-Plex-Token", token.clone()));
    let (_, body) =
        urlopen_as(shared, &token, "GET", &url, &headers, None, 30).map_err(|failure| failure.to_string())?;
    Ok(parse_xml(&body)?
        .all("token")
        .into_iter()
        .filter(|row| row.get("tokenDisabled") != Some("1"))
        .filter_map(|row| Some((row.get("token").filter(|token| !token.is_empty())?.to_string(), grant_of(row))))
        .collect())
}

/// The account behind one `<token>` row.
fn grant_of(row: &Element) -> super::accounts::Grant {
    let mut grant = super::accounts::Grant::owner();
    let Some(invited) = row.all("invited").into_iter().next().filter(|_| row.get("owned") != Some("1")) else {
        return grant;
    };
    let Some(id) = invited.get("id").and_then(|id| id.parse::<i64>().ok()) else {
        return grant;
    };
    grant.id = id;
    grant.title = invited.get("title").or(invited.get("username")).unwrap_or_default().to_string();
    grant.thumb = invited.get("thumb").unwrap_or_default().to_string();
    grant.prefs = invited.all("profile").first().map(|profile| profile_prefs(profile));
    grant.sections = Some(
        row.all("section")
            .into_iter()
            .filter_map(|section| section.get("key").map(str::to_string))
            .collect(),
    );
    if let Some(settings) = row.all("settings").first() {
        let flag = |name: &str| settings.get(name) == Some("1");
        grant.filter_movies = settings.get("filterMovies").unwrap_or_default().to_string();
        grant.filter_television = settings.get("filterTelevision").unwrap_or_default().to_string();
        grant.allow_sync = flag("allowSync");
        grant.allow_camera_upload = flag("allowCameraUpload");
        grant.allow_channels = flag("allowChannels");
        grant.allow_tuners = flag("allowTuners");
    }
    grant
}

/// An account's track settings, from its plex.tv `<profile>`.
fn profile_prefs(profile: &Element) -> crate::mediainfo::TrackPrefs {
    let language = |name: &str| profile.get(name).filter(|code| !code.is_empty()).map(str::to_string);
    crate::mediainfo::TrackPrefs {
        auto_audio: profile.get("autoSelectAudio") == Some("1"),
        audio: language("defaultAudioLanguage"),
        subtitles: profile.get("autoSelectSubtitle").and_then(|mode| mode.parse().ok()).unwrap_or(0),
        subtitle: language("defaultSubtitleLanguage"),
    }
}

/// The webhooks of every account with access, one `<user>` each with its plex.tv id and
/// `owner` flag (rex-fun's live list, `tests/fixtures/plextv_server_webhooks_shared_s1022.xml`),
/// as a claimed 1.42.2 PMS read them at its start: `GET
/// plex.tv/api/v2/server/webhooks?X-Plex-Token=<server token>`, answered `<users><user>
/// <webhooks>` (`tests/fixtures/plextv_registration_s1422.json`, claimed_start). That list was
/// empty; Plex Web's WebhookModel reads `url` off each entry, so any element under
/// `<webhooks>` with a `url` is one.
fn fetch_webhooks(shared: &SharedClaim) -> Result<Vec<Webhook>, String> {
    let claim = &snapshot(shared);
    let token = claim.token.clone().unwrap_or_default();
    let url = format!("{WEBHOOKS_URL}?{}", urlencode(&[("X-Plex-Token", token.clone())]));
    let headers = claim.pms_headers("PlexMediaServer", true);
    let (_, body) =
        urlopen_as(shared, &token, "GET", &url, &headers, None, 30).map_err(|failure| failure.to_string())?;
    webhooks_in(&body)
}

fn webhooks_in(body: &[u8]) -> Result<Vec<Webhook>, String> {
    let root = parse_xml(body)?;
    Ok(root
        .all("user")
        .into_iter()
        .flat_map(|user| {
            // `owner="1"` is the owner; another `<user>` is an account the server is shared with.
            let owner = user.get("owner") == Some("1");
            let account = user.get("id").and_then(|id| id.parse().ok());
            user.all("webhooks")
                .into_iter()
                .flat_map(|list| &list.children)
                .filter_map(|hook| hook.get("url").filter(|url| !url.is_empty()))
                .map(move |url| Webhook { url: url.to_string(), owner, account })
                .collect::<Vec<_>>()
        })
        .collect())
}

/// One URL off plex.tv's list, and whose it is.
#[derive(Debug, Clone, PartialEq)]
struct Webhook {
    url: String,
    owner: bool,
    account: Option<i64>,
}

impl Webhook {
    /// Plex's rule (support.plex.tv, "Webhooks"): the owner's webhooks hear everything on the
    /// server; a shared user's hear only that user's own playback, never library events (rex #10).
    fn wants(&self, payload: &Value) -> bool {
        self.owner
            || (payload.get("event").and_then(Value::as_str).is_some_and(|event| event.starts_with("media."))
                && self.account.is_some()
                && payload.pointer("/Account/id").and_then(Value::as_i64) == self.account)
    }
}

/// How long a read of the webhook list is used before the next event reads it again.
/// ponytail: a real PMS read it at its start only (how it learns of a change is unmeasured).
const WEBHOOKS_REFRESH: Duration = Duration::from_secs(300);

/// Webhook events, posted in order by one thread off the request path; a burst past the
/// queue (a source's first snapshot announcing thousands of rows) drops the rest.
#[derive(Debug, Default)]
pub(crate) struct Webhooks {
    queue: Mutex<Option<mpsc::SyncSender<WebhookEvent>>>,
    local: Arc<Mutex<Vec<String>>>,
}

#[derive(Debug)]
struct WebhookEvent {
    payload: Value,
    thumb: Option<WebhookThumb>,
}

#[derive(Debug)]
enum WebhookThumb {
    Bytes(Vec<u8>),
    Url(String),
}

fn webhook_url(url: &str) -> bool {
    url.len() <= 8192
        && !url.contains(['#', '@', '\\'])
        && upstream::scheme_host(url).is_some_and(|(_, host)| {
            (!host.is_empty() && !host.contains(['%', ':'])) || host.parse::<std::net::Ipv6Addr>().is_ok()
        })
}

impl Webhooks {
    fn set_local(&self, urls: Vec<String>) {
        *self.local.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = urls;
    }

    fn send(&self, claim: &SharedClaim, local: Vec<String>, event: WebhookEvent) {
        let empty = local.is_empty();
        self.set_local(local);
        if empty && !snapshot(claim).claimed() {
            return;
        }
        let mut queue = self.queue.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let sender = queue.get_or_insert_with(|| {
            let (sender, events) = mpsc::sync_channel(256);
            let claim = Arc::clone(claim);
            let local = Arc::clone(&self.local);
            let _ = thread::Builder::new()
                .name("rex-webhooks".to_string())
                .spawn(move || deliver_webhooks(&claim, &local, events));
            sender
        });
        if sender.try_send(event).is_err() {
            warning!("webhook queue full; an event was dropped");
        }
    }
}

fn deliver_webhooks(claim: &SharedClaim, local: &Mutex<Vec<String>>, events: mpsc::Receiver<WebhookEvent>) {
    let mut urls = Vec::new();
    let mut read: Option<std::time::Instant> = None;
    for event in events {
        if read.is_none_or(|at| at.elapsed() >= WEBHOOKS_REFRESH) {
            match if snapshot(claim).claimed() { fetch_webhooks(claim) } else { Ok(Vec::new()) } {
                Ok(found) => urls = found,
                Err(message) => error!("webhooks read failed: {message}"),
            }
            read = Some(std::time::Instant::now());
        }
        if local.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).is_empty()
            && !urls.iter().any(|hook| hook.wants(&event.payload)) { continue; }
        let thumb = event.thumb.and_then(webhook_thumbnail);
        let version = version(claim);
        // Snapshot after any network read, so replacing/removing local hooks takes effect
        // even for an event that was queued before the configuration changed.
        let local = local.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
        let mut delivered = std::collections::HashSet::new();
        for url in local.iter().map(String::as_str)
            .chain(urls.iter().filter(|hook| hook.wants(&event.payload)).map(|hook| hook.url.as_str()))
            .filter(|url| webhook_url(url))
        {
            if delivered.insert(url) {
                post_webhook(url, &event.payload, thumb.as_deref(), &version);
            }
        }
    }
}

/// Artwork is resolved before enqueueing, but read only on the worker. Never attach
/// the rex owner's token to an artwork request (including redirects).
fn webhook_thumbnail(source: WebhookThumb) -> Option<Vec<u8>> {
    const LIMIT: usize = 4 * 1024 * 1024;
    let bytes = match source {
        WebhookThumb::Bytes(bytes) => bytes,
        WebhookThumb::Url(url) => {
            if !webhook_url(&url) { return None; }
            let mut response = upstream::open("GET", &url, &[], b"", Duration::from_secs(3)).ok()?;
            if response.status != 200 { return None; }
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let mut bytes = Vec::new();
            let mut chunk = [0; 16384];
            loop {
                if std::time::Instant::now() >= deadline { return None; }
                let count = response.read(&mut chunk).ok()?;
                if count == 0 { break; }
                if bytes.len() + count > LIMIT { return None; }
                bytes.extend_from_slice(&chunk[..count]);
            }
            bytes
        }
    };
    // Keep the original encoding; don't label PNG artwork as a JPEG.
    (bytes.len() <= LIMIT && webhook_image_type(&bytes).is_some()).then_some(bytes)
}

fn webhook_image_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) && bytes.ends_with(&[0xff, 0xd9]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else {
        None
    }
}

/// Plex's documented multipart JSON payload and optional JPEG thumb.
fn post_webhook(url: &str, payload: &Value, thumb: Option<&[u8]>, version: &str) {
    let boundary = uuid4();
    let mut body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"payload\"\r\nContent-Type: application/json\r\n\r\n{payload}\r\n"
    ).into_bytes();
    if let Some(thumb) = thumb {
        let content_type = webhook_image_type(thumb).unwrap_or("application/octet-stream");
        let filename = if content_type == "image/png" { "thumb.png" } else { "thumb.jpg" };
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"thumb\"; filename=\"{filename}\"\r\nContent-Type: {content_type}\r\n\r\n").as_bytes());
        body.extend_from_slice(thumb);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    let headers = [
        ("User-Agent", format!("PlexMediaServer/{version}")),
        ("Accept", "*/*".to_string()),
        ("Content-Type", format!("multipart/form-data; boundary={boundary}")),
    ];
    let event = payload.get("event").and_then(Value::as_str).unwrap_or("");
    match upstream::fetch("POST", url, &headers, &body, Duration::from_secs(10)) {
        Ok((status, _, _)) => info!("webhook {event} -> {status}"),
        Err(message) => error!("webhook {event} failed: {message}"),
    }
}

/// The tokens plex.tv lets reach this server, as last read (`Claim.access_tokens`), and when
/// that read finished. Seeded from the claim file (`Claim.access_tokens`), and a read that
/// changes it saves it there.
#[derive(Debug, Default)]
pub(crate) struct Access {
    tokens: Mutex<HashMap<String, super::accounts::Grant>>,
    /// Held for a whole read, so a request arriving meanwhile waits for its answer ("Auth:
    /// tokens were just refreshed, caller should check again") instead of reading again.
    read: Mutex<Option<std::time::Instant>>,
    /// The `transient-` tokens `/security/token` minted, let back in for this run: a claimed
    /// 1.42.2 PMS admitted one to the library, sessions, prefs and account (2026-10-13).
    /// ponytail: kept until a restart; how long a real PMS keeps one is unmeasured.
    /// Each answers for the account that minted it.
    transient: Mutex<HashMap<String, super::accounts::Grant>>,
}

impl Access {
    fn seeded(tokens: &[String], grants: &[(String, super::accounts::Grant)]) -> Self {
        let access = Self::default();
        {
            let mut held = access.tokens.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            held.extend(tokens.iter().map(|token| (token.clone(), super::accounts::Grant::owner())));
            held.extend(grants.iter().cloned());
        }
        access
    }

    pub(crate) fn mint(&self, grant: super::accounts::Grant) -> String {
        let token = format!("transient-{}", uuid4());
        self.transient
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(token.clone(), grant);
        token
    }

    pub(crate) fn minted(&self, token: &str) -> bool {
        self.transient
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(token)
    }

    fn holds(&self, token: &str) -> bool {
        self.tokens
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(token)
    }

    /// The account `token` belongs to, as last read; `None` for one this server does not know.
    pub(crate) fn grant(&self, token: &str) -> Option<super::accounts::Grant> {
        if let Some(grant) = self.transient.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).get(token) {
            return Some(grant.clone());
        }
        self.tokens.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).get(token).cloned()
    }

    /// Every account the list names, the owner's devices included.
    pub(crate) fn grants(&self) -> Vec<super::accounts::Grant> {
        self.tokens.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).values().cloned().collect()
    }

    /// Drop the list as last read: it was a replaced claim's.
    fn forget(&self) {
        self.tokens.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clear();
        self.transient.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clear();
    }

    /// Read the list again now: plex.tv sent `notifySharingChange` or `notifyHomeChange`.
    pub(crate) fn reread(&self, claim: &SharedClaim) {
        let mut read = self.read.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        self.refresh(claim, None, &mut read);
    }

    /// `Claim.refresh_access_tokens`, with the read lock already held: a failed read keeps
    /// the last list.
    fn refresh(&self, claim: &SharedClaim, unknown: Option<&str>, read: &mut Option<std::time::Instant>) {
        match fetch_access_tokens(claim, unknown) {
            Ok(tokens) => {
                info!("plex.tv lists {} access tokens", tokens.len());
                let mut sorted = tokens.keys().cloned().collect::<Vec<_>>();
                sorted.sort();
                let mut grants = tokens
                    .iter()
                    .filter(|(_, grant)| !grant.is_owner())
                    .map(|(token, grant)| (token.clone(), grant.clone()))
                    .collect::<Vec<_>>();
                grants.sort_by(|left, right| left.0.cmp(&right.0));
                {
                    let mut state = claim.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    if state.access_tokens != sorted || state.access_grants != grants {
                        state.access_tokens = sorted;
                        state.access_grants = grants;
                        state.save();
                    }
                }
                *self
                    .tokens
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = tokens;
            }
            Err(message) => error!("access tokens read failed: {message}"),
        }
        *read = Some(std::time::Instant::now());
    }

    /// Whether `token` opens this claimed server, without asking plex.tv: its own token or
    /// one in the list as last read. The request router asks this under the runtime lock.
    pub(crate) fn knows(&self, claim: &SharedClaim, token: &str) -> bool {
        let claimed = claim
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .token
            .as_deref()
            .filter(|own| !own.is_empty())
            .map(|own| own == token);
        !token.is_empty() && claimed.is_some_and(|own| own || self.holds(token))
    }

    /// `Claim.admits`: `knows`, after re-reading the list for an unknown token unless that
    /// was done within ACCESS_REFRESH_WINDOW. Asks plex.tv, so it runs before the runtime
    /// lock is taken.
    pub(crate) fn admits(&self, claim: &SharedClaim, token: &str) -> bool {
        let claimed = claim
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .claimed();
        if token.is_empty() || !claimed {
            return false;
        }
        if self.minted(token) || self.knows(claim, token) {
            return true;
        }
        let mut read = self.read.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.knows(claim, token) {
            return true;
        }
        if read.is_some_and(|at| at.elapsed() < ACCESS_REFRESH_WINDOW) {
            return false;
        }
        self.refresh(claim, Some(token), &mut read);
        self.knows(claim, token)
    }
}

/// `xml.sax.saxutils.escape` with `"` too, inside double quotes.
fn xml_attr(value: &str) -> String {
    format!(
        "\"{}\"",
        value
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    )
}

/// One `<Directory>` per library after the `<Server>`, as a real 1.43.4 PMS sends them
/// (`tests/fixtures/plextv_servers_xml_sections_s1434.json`): plex.tv keeps them as the
/// server's Sections, and sharing a server offers only those. `pathHash` is the SHA-256
/// of the location's path. `sections` are `/library/sections` rows.
fn section_directories(sections: &[Value]) -> String {
    use sha2::{Digest, Sha256};
    let text = |row: &Value, field: &str| match row.get(field) {
        Some(Value::Bool(flag)) => u8::from(*flag).to_string(),
        Some(value) => super::string_value(value),
        None => String::new(),
    };
    let mut out = String::new();
    for row in sections {
        out.push_str("<Directory");
        for field in [
            "key", "type", "title", "agent", "scanner", "language", "metadataAgentProviderGroupId", "uuid",
            "updatedAt", "createdAt", "scannedAt", "content", "directory", "contentChangedAt", "hidden",
        ] {
            out.push_str(&format!(" {field}={}", xml_attr(&text(row, field))));
        }
        out.push_str(">\n");
        for location in row.get("Location").and_then(Value::as_array).into_iter().flatten() {
            let hash = Sha256::digest(text(location, "path").as_bytes());
            let hex: String = hash.iter().map(|byte| format!("{byte:02x}")).collect();
            out.push_str(&format!("<Location id={} pathHash=\"{hex}\" />\n", xml_attr(&text(location, "id"))));
        }
        out.push_str("</Directory>\n");
    }
    out
}

/// `Claim.publish`: `POST /servers.xml`, which creates and then updates plex.tv's SERVER
/// record. plex.tv answers it 422 every time, for a real PMS too, and writes the record
/// anyway (docs/findings.md). The status, as a string.
fn publish(claim: &SharedClaim, local_address: &str, sections: &[Value]) -> Result<String, String> {
    // One at a time, each reading the claim once it has the turn: the start's, the daily, a
    // library change's and a new mapping's run on threads of their own, and an older snapshot sent
    // last would leave plex.tv holding the address rex had before.
    static PUBLISHING: Mutex<()> = Mutex::new(());
    let _turn = PUBLISHING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let current = snapshot(claim);
    let micros = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros();
    let body = server_record(&current, local_address, sections, micros);
    let token = current.token.clone().unwrap_or_default();
    let url = format!("{SERVERS_URL}?{}", urlencode(&[("auth_token", token.clone())]));
    let mut headers = current.pms_headers("PlexMediaServer", true);
    headers.push(("Content-Type", "application/xml".to_string()));
    match urlopen_as(claim, &token, "POST", &url, &headers, Some(body.as_bytes()), 30) {
        Ok((status, _)) | Err(Failure::Http(status, _)) => Ok(status.to_string()),
        Err(Failure::Other(message)) => Err(message),
    }
}

/// The `servers.xml` body. With a public mapping (`Claim::public`) the `<Server>` carries
/// `address` after `host` and `port` after `localAddresses`, as a 1.43.6 PMS with Remote Access
/// on a manually specified port sends them (`tests/fixtures/plextv_remote_access_s1436.json`):
/// plex.tv then answers 201, sets the record's address, port and host, and lists the server in
/// `/api/servers`, which it leaves out with neither (rex#40: Trakt's Plex Sync read that record as
/// "not reachable from the internet"). plex.tv tests nothing: it wrote a port nothing reached.
/// `relay` stays 0: that PMS's `relay="1" relayProtocols="ssh"` offers Plex's relay, which rex
/// does not run.
fn server_record(claim: &Claim, local_address: &str, sections: &[Value], micros: u128) -> String {
    let (address, port) = match &claim.public {
        Some((address, port)) => (format!(" address={}", xml_attr(address)), format!(" port=\"{port}\"")),
        None => (String::new(), String::new()),
    };
    format!(
        "<MediaContainer size=\"{}\">\n<Server relay=\"0\" name={} host=\"\"{address} localAddresses={}{port} machineIdentifier={} version={} date=\"{micros}\" />\n{}</MediaContainer>\n",
        1 + sections.len(),
        xml_attr(&claim.name),
        xml_attr(local_address),
        xml_attr(&claim.machine),
        xml_attr(&claim.version),
        section_directories(sections),
    )
}

/// `Claim.subscribe`: one pubsub subscription, read until plex.tv or the network ends
/// it. `presence` is this stream (docs/findings.md).
fn subscribe(claim: &SharedClaim, access: Option<&Arc<Access>>) -> Result<(), String> {
    let account_id = ensure_account_id(claim)?;
    let current = snapshot(claim);
    let url = format!(
        "{}?{}",
        PUBSUB_URL
            .replacen("%s", &account_id.map_or_else(|| "None".to_string(), |id| id.to_string()), 1)
            .replacen("%s", &current.machine, 1),
        urlencode(&[("X-Plex-Token", current.token.clone().unwrap_or_default())])
    );
    let headers = current.pms_headers("PlexMediaServer-EventSourceClient", false);
    let response = upstream::open(
        "GET",
        &plextv_url(&url),
        &headers,
        b"",
        Duration::from_secs(PUBSUB_TIMEOUT),
    )
    .map_err(|error| format!("<urlopen error {error}>"))?;
    if response.status >= 400 {
        if matches!(response.status, 401 | 403) {
            suspect(claim, &format!("pubsub answered {}", response.status), Duration::ZERO);
        }
        return Err(Failure::Http(response.status, Vec::new()).to_string());
    }
    info!("pubsub subscribed for {}", current.machine);
    // Online: PMS requests a reachability check 2 ms later (`Claim.subscribe`).
    let (status, body) = announce_connectivity(claim, &uuid4())?;
    info!("connectivity PUT -> {status} {body}");
    let mut lines = std::io::BufRead::lines(std::io::BufReader::new(response));
    while let Some(line) = lines.next() {
        let line = line.map_err(|error| error.to_string())?;
        if let Some(payload) = line.strip_prefix("data:") {
            command(payload.trim(), claim, access);
        }
    }
    Ok(())
}

/// `Claim._command`: the one measured message is `notifyConnectivity`, plex.tv's verdict.
fn command(payload: &str, claim: &SharedClaim, access: Option<&Arc<Access>>) {
    let Ok(message) = parse_xml(payload.as_bytes()) else {
        let clip: String = payload.chars().take(200).collect();
        warning!("pubsub: unparsable message {clip:?}");
        return;
    };
    match message.get("command") {
        Some("notifyConnectivity") => info!(
            "pubsub: reachability {} for asyncIdentifier {}",
            message.get("connectivity").unwrap_or("None"),
            message.get("asyncIdentifier").unwrap_or("None")
        ),
        // plex.tv sent these to rex-fun the moment a Home user was added (notifyHomeChange,
        // with notifyAccountChange) and a share's settings were changed (notifySharingChange),
        // 2026-10-17: the access-token list is what changed.
        Some(name @ ("notifySharingChange" | "notifyHomeChange")) => {
            info!("pubsub: {name}; re-reading the access tokens");
            if let Some(access) = access {
                access.reread(claim);
            }
        }
        // Sent on the stream of a server whose device was just removed, which plex.tv leaves open
        // (2026-11-16), and to the account's other servers when a device is added or removed.
        // notifyResetToken: sent to every server of the account when it signs out of all devices
        // (the account page's resetDevices, 2026-11-16), its token 401 a quarter second later.
        Some(name @ ("notifyFavoritesChange" | "notifyResetToken")) => {
            info!("pubsub: {name}");
            suspect(claim, &format!("pubsub: {name}"), SUSPECT_NOTIFY_DELAY);
        }
        // ponytail: other commands are logged, not acted on.
        other => info!("pubsub: unhandled command {}", other.unwrap_or("None")),
    }
}

/// `Claim.start_registration`: the SERVER record (`publish`), the device PUT after a claim
/// when there is a URL to announce, and the pubsub stream, resubscribed `PUBSUB_RETRY`
/// seconds after it drops. `republish_daily` sends the record again every 24 h.
/// `access`: a claimed START reads the access-token list first, the recording's first call
/// there; the claim itself did not.
pub(crate) fn start_registration(
    claim: SharedClaim,
    local_address: String,
    sections: Vec<Value>,
    beat: Option<Beat>,
    access: Option<Arc<Access>>,
) {
    let _ = thread::Builder::new()
        .name("rex-registration".to_string())
        .spawn(move || {
            if let Some(access) = &access {
                let mut read = access.read.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                access.refresh(&claim, None, &mut read);
                drop(read);
                if drop_refused_claim(&claim, access) {
                    return;
                }
            }
            register(&claim, &local_address, &sections, beat.as_ref());
            loop {
                match subscribe(&claim, access.as_ref()) {
                    Ok(()) => warning!("pubsub stream ended; resubscribing in {PUBSUB_RETRY}s"),
                    Err(message) => {
                        error!("pubsub failed: {message}; resubscribing in {PUBSUB_RETRY}s")
                    }
                }
                thread::sleep(Duration::from_secs(PUBSUB_RETRY));
            }
        });
}

/// A claimed start whose first call, the access-token read, plex.tv answered 401 (`verdict`) drops
/// the claim, as plexlab's PMS did (findings, "A claim whose device was removed": restarted on a
/// removed device's claim it logged "Token was invalid, resetting security" and answered
/// `claimed="0"`). The machineIdentifier, version and library stay; the claim's account, token and
/// lists go, so the apps offer Sign in to Plex. Its `/myplex/account` (`signInState="invalid"`,
/// `mappingError="badauth"`) is not mirrored: an unclaimed rex answers that path 401 to everyone. A 403, a 5xx or no answer marks nothing and keeps
/// it. A running server only marks a refusal (`verdict`) or a sign-out (`route_sign_out`); a start
/// is the only place a claim drops.
fn drop_refused_claim(claim: &SharedClaim, access: &Access) -> bool {
    {
        let mut state = claim.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if !state.claimed() || state.refused_since.is_none() {
            return false;
        }
        warning!(
            "Token was invalid, resetting security: plex.tv refused the server token of the claim by {} (401), so rex is unclaimed again; claim it again (POST /myplex/claim?token=<code from https://www.plex.tv/claim>)",
            state.owner.as_deref().unwrap_or("None")
        );
        state.drop_account();
        state.save();
    }
    access.forget();
    true
}

/// The SERVER record and, with a URL to announce, the device PUT.
fn register(claim: &SharedClaim, local_address: &str, sections: &[Value], beat: Option<&Beat>) {
    match publish(claim, local_address, sections) {
        Ok(status) => info!("servers.xml POST -> {status}"),
        Err(message) => error!("registration failed: {message}"),
    }
    if let Some(beat) = beat {
        if let Err(message) = beat.beat(claim) {
            error!("registration failed: {message}");
        }
    }
}

/// A claimed server's `POST /servers.xml` every 24 h, as plexlab's PMS sends it (94 POSTs in
/// `capture/outbound.jsonl`, 24.0 h apart between its starts; the hour-long probe was too
/// short to see one). plex.tv stops publishing the server's `accessToken` in
/// `/api/v2/resources` when the record goes stale: a rex up since 2026-11-08 was listed with
/// `accessToken: null` by 2026-11-19, Plex for iOS and Apple TV 2026.22.0 then sent
/// `X-Plex-Token: null`, and one more POST brought the token back within seconds
/// (2026-11-22). The libraries are read at each POST, so a later one never sends an older list.
/// `REX_SERVERS_REPUBLISH_S` shortens the day for the suite.
/// `mapped` wakes it early: the public mapping changed (`set_public`), so the record is sent
/// again at once, as a real PMS publishes a new mapping.
pub(crate) fn republish_daily(claim: SharedClaim, runtime: SharedRuntime, mapped: Arc<Republish>) {
    let every = std::env::var("REX_SERVERS_REPUBLISH_S")
        .ok()
        .and_then(|seconds| seconds.parse().ok())
        .filter(|seconds| *seconds > 0)
        .unwrap_or(SERVERS_REPUBLISH);
    // A change before this thread runs was in the start's own record.
    *mapped.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = false;
    let _ = thread::Builder::new().name("rex-republish-daily".to_string()).spawn(move || {
        // A new mapping plex.tv did not take (no answer, or a 5xx) is sent again a minute on, not a
        // day: nothing else would send it until the address changes again.
        let mut retry = false;
        loop {
            let again = std::env::var("REX_MAPPING_RETRY_S").ok().and_then(|seconds| seconds.parse().ok()).filter(|seconds| *seconds > 0);
            let wait = Duration::from_secs(if retry { again.unwrap_or(MAPPING_RETRY) } else { every });
            let mapping = {
                let wanted = mapped.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let (mut wanted, _) = mapped
                    .1
                    .wait_timeout_while(wanted, wait, |wanted| !*wanted)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                std::mem::take(&mut *wanted) || retry
            };
            let why = if mapping { "public address changed" } else { "daily" };
            let (local_address, sections) = {
                let guard = runtime.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                (guard.private_address.clone(), guard.published_sections())
            };
            let result = publish(&claim, &local_address, &sections);
            match &result {
                Ok(status) => info!("servers.xml POST ({why}) -> {status}"),
                Err(message) => error!("the {why} servers.xml POST failed: {message}"),
            }
            retry = mapping && result.as_deref().map_or(true, |status| status.starts_with('5'));
        }
    });
}

/// The wake-up `republish_daily` waits on beside its day.
pub(crate) type Republish = (Mutex<bool>, std::sync::Condvar);

/// The public address and port the SERVER record names (`Claim::public`), from rex-direct's
/// answer; a change sends the record again (`republish_daily`). Answers whether it changed.
pub(crate) fn set_public(plextv: &PlexTv, public: Option<(String, u16)>) -> bool {
    {
        let mut claim = plextv.claim.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if claim.public == public {
            return false;
        }
        claim.public = public;
    }
    *plextv.republish.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
    plextv.republish.1.notify_all();
    true
}

/// A claimed server's `POST /servers.xml` again, off the request path, after its
/// libraries changed.
pub(crate) fn republish(claim: SharedClaim, local_address: String, sections: Vec<Value>) {
    let _ = thread::Builder::new()
        .name("rex-republish".to_string())
        .spawn(move || match publish(&claim, &local_address, &sections) {
            Ok(status) => info!("servers.xml POST (libraries changed) -> {status}"),
            Err(message) => error!("republishing the libraries failed: {message}"),
        });
}

// -- heartbeat.py ------------------------------------------------------------------

struct Interface {
    host: String,
    port: u16,
    direct_port: Option<u16>,
}

static INTERFACE: std::sync::OnceLock<Interface> = std::sync::OnceLock::new();

pub(crate) fn announce_interface(host: &str, port: u16, direct_port: Option<u16>) {
    let _ = INTERFACE.set(Interface { host: host.to_string(), port, direct_port });
}

impl Interface {
    fn connections(&self, url: &str, address: &str) -> String {
        let lan = super::lan_url(&self.host, address, self.port);
        if let Some(list) = super::with_lan_url(Some(url), lan.as_deref()) {
            return list;
        }
        // On a VPS, the provider needs a device in plex.tv's resources before
        // issuing a name, and resources needs a connection. Use HTTPS while
        // waiting so clients never send a token over public HTTP. The provider's
        // answer replaces this address as soon as the certificate arrives.
        if let Some(port) = self.direct_port {
            let bound = if self.host == "0.0.0.0" { address } else { &self.host };
            if let Some(ip) = super::public_v4(bound) {
                return format!("https://{ip}:{port}");
            }
        }
        String::new()
    }
}

fn connections(url: &str) -> String {
    match INTERFACE.get() {
        Some(interface) => interface.connections(url, &super::lan_interface_address().unwrap_or_default()),
        None => url.to_string(),
    }
}

/// The address of the LAN connection, read now, when it is RFC 1918 IPv4.
pub(crate) fn lan_ipv4() -> Option<std::net::Ipv4Addr> {
    INTERFACE.get().and_then(|i| super::lan_ipv4(&i.host, &super::lan_interface_address().unwrap_or_default()))
}

#[test]
fn a_public_only_server_can_register_before_rex_direct_issues_its_name() {
    let route: Value = serde_json::from_str(include_str!("../../../tests/fixtures/vps_route.json")).unwrap();
    let ip = route[0]["prefsrc"].as_str().unwrap();
    let mut interface = Interface { host: "0.0.0.0".into(), port: 32400, direct_port: Some(32401) };
    assert_eq!(interface.connections("", ip), format!("https://{ip}:32401"));
    assert_eq!(interface.connections("https://server.example:443", ip), "https://server.example:443");
    assert_eq!(interface.connections("", "192.168.1.3"), "http://192.168.1.3:32400");
    for address in ["", "0.0.0.0", "127.0.0.1", "100.64.1.1", "169.254.1.1", "192.0.2.1",
                    "198.18.1.1", "224.1.1.1", "255.255.255.255"] {
        assert_eq!(interface.connections("", address), "", "{address}");
    }
    interface.direct_port = None;
    assert_eq!(interface.connections("", ip), "");
}

/// `heartbeat.announce`: one registration PUT, byte-shaped like a real PMS's
/// (`tests/fixtures/outbound-announce.json`). `url` is a comma-separated list: a server
/// with several connections sends one `Connection[][uri]` pair each, in a row
/// (`tests/fixtures/pms_announce_connections_s1422.json`).
fn announce(claim: &SharedClaim, token: &str, machine: &str, url: &str, name: &str, version: &str) -> Result<(), String> {
    let url = connections(url);
    if url.is_empty() {
        return Err("no address to announce yet".to_string());
    }
    let mut pairs = url
        .split(',')
        .filter(|uri| !uri.is_empty())
        .map(|uri| ("Connection[][uri]", uri.to_string()))
        .collect::<Vec<_>>();
    pairs.extend([
        ("httpsEnabled", "1".to_string()),
        ("httpsRequired", "0".to_string()),
        ("dnsRebindingProtection", "0".to_string()),
        ("X-Plex-Token", token.to_string()),
    ]);
    let query = urlencode(&pairs);
    let version = version.to_string();
    let headers = [
        ("User-Agent", format!("PlexMediaServer/{version}")),
        ("Accept", "*/*".to_string()),
        ("Accept-Encoding", "gzip".to_string()),
        ("X-Plex-Client-Identifier", machine.to_string()),
        ("X-Plex-Version", version),
        ("X-Plex-Provides", "server".to_string()),
        ("X-Plex-Platform", "Linux".to_string()),
        ("X-Plex-Product", "Plex Media Server".to_string()),
        ("X-Plex-Platform-Version", "6.1".to_string()),
        ("X-Plex-Device-Name", name.to_string()),
        ("X-Plex-Device", "PC".to_string()),
        ("X-Plex-Model", "x86_64".to_string()),
        ("X-Plex-Device-Vendor", "Docker".to_string()),
    ];
    let (_, body) = urlopen_as(
        claim,
        token,
        "PUT",
        &format!("{ANNOUNCE_BASE}/devices/{machine}?{query}"),
        &headers,
        Some(b""),
        25,
    )
    .map_err(|failure| failure.to_string())?;
    parse_xml(&body).map(|_| ())
}

/// `heartbeat.is_visible`: is the server in the list every client reads?
/// Asked as this server (`machine`), as a real PMS asks plex.tv everything; one fixed
/// identifier shared by every install was trivial for plex.tv to single out. Matched on the
/// machine, not the name: an account can hold several servers named alike ("Pixel 6").
fn is_visible(claim: &SharedClaim, token: &str, machine: &str) -> Result<bool, String> {
    let headers = [
        ("X-Plex-Token", token.to_string()),
        ("X-Plex-Client-Identifier", machine.to_string()),
        ("Accept", "application/json".to_string()),
    ];
    let (_, body) =
        urlopen_as(claim, token, "GET", RESOURCES_URL, &headers, None, 25).map_err(|failure| failure.to_string())?;
    let rows: Value = serde_json::from_slice(&body).map_err(|error| error.to_string())?;
    let rows = rows
        .as_array()
        .ok_or_else(|| "'dict' object has no attribute 'get'".to_string())?;
    Ok(rows.iter().any(|row| {
        row.get("clientIdentifier").and_then(Value::as_str) == Some(machine)
            && row
                .get("provides")
                .and_then(Value::as_str)
                .is_some_and(|provides| provides.contains("server"))
    }))
}

/// `heartbeat.Heartbeat`'s target. Announced with the claim's own token only, so a claim
/// made after the start announces without a restart and an unclaimed server never does.
#[derive(Debug, Clone)]
pub(crate) struct Beat {
    pub machine: String,
    pub url: String,
    pub name: String,
}

impl Beat {
    /// `Heartbeat.beat`: one announce.
    fn beat(&self, claim: &SharedClaim) -> Result<(), String> {
        let token = claim_token(claim).ok_or("no claim to announce with")?;
        announce(claim, &token, &self.machine, &self.url, &self.name, &snapshot(claim).version)
    }
}

/// rex-direct's provider asks plex.tv with the claim's token from its own address, and plex.tv
/// takes that address for the server's (`publicAddress`) and drops it from /api/v2/resources until
/// rex announces again (zen, 2026-11-16: 5 of 5 asked after the announce, 3 of 8 claims where the
/// provider's write landed up to ~7 s after the claim's announce; the Cube waited for its next
/// beat). So after each provider call rex looks for itself there and announces when it is missing.
const PROVIDER_SETTLE: [Duration; 3] = [Duration::from_secs(10), Duration::from_secs(20), Duration::from_secs(40)];

pub(crate) fn settle_after_provider(plextv: Arc<PlexTv>) {
    let _ = thread::Builder::new().name("rex-direct-settle".to_string()).spawn(move || {
        for wait in PROVIDER_SETTLE {
            thread::sleep(wait);
            let beat = plextv.beat.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
            let (Some(beat), Some(token)) = (beat, claim_token(&plextv.claim)) else {
                return;
            };
            // Only a list read that leaves rex out: a refused token, plex.tv down or no address to
            // announce is the heartbeat's to report, not three more failures per provider call.
            if connections(&beat.url).is_empty() || is_visible(&plextv.claim, &token, &beat.machine) != Ok(false) {
                return;
            }
            match beat.beat(&plextv.claim) {
                Ok(()) => info!("not in /api/v2/resources after rex-direct's provider asked plex.tv; announced again"),
                Err(message) => error!("announcing again after rex-direct's provider failed: {message}"),
            }
        }
    });
}

/// `heartbeat.Heartbeat.start`: re-announce on an interval, on its own thread. The target is
/// re-read each beat: rex-direct sets it, late when its provider answered only after the start,
/// and anew if the provider ever names the server differently.
pub(crate) fn start_heartbeat(plextv: Arc<PlexTv>, interval: u64) {
    if let Some(beat) = plextv.beat.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).as_ref() {
        info!("heartbeat every {interval}s for machine {} -> {}", beat.machine, connections(&beat.url));
    }
    let claim = Arc::clone(&plextv.claim);
    let _ = thread::Builder::new()
        .name("rex-heartbeat".to_string())
        .spawn(move || {
            let mut failures = 0_u64;
            let mut waiting = false;
            loop {
                let beat = plextv.beat.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
                // Nothing yet: no configured or usable interface address.
                let Some(beat) = beat.filter(|beat| !connections(&beat.url).is_empty()) else {
                    thread::sleep(Duration::from_secs(interval));
                    continue;
                };
                // Unclaimed there is nothing to announce with yet; said once,
                // and the claim itself announces at once (`finish_claim`). Announcing nothing
                // before the claim also keeps the account-token device row that made the
                // 2026-09-11 claim answer the account token from ever being written.
                let Some(token) = claim_token(&claim) else {
                    if !std::mem::replace(&mut waiting, true) {
                        info!("waiting for a claim before announcing {}: copy a code from https://www.plex.tv/claim and POST it to /myplex/claim?token=<code> at rex's LAN IP", connections(&beat.url));
                    }
                    thread::sleep(Duration::from_secs(interval));
                    continue;
                };
                let result = announce(&claim, &token, &beat.machine, &beat.url, &beat.name, &snapshot(&claim).version).and_then(|_| {
                    failures = 0;
                    // Verifying costs a second request but turns a silent
                    // disappearance into a log line.
                    if !is_visible(&claim, &token, &beat.machine)? {
                        warning!(
                            "announced but NOT visible in /api/v2/resources -- clients cannot see rex right now"
                        );
                    }
                    Ok(())
                });
                if let Err(message) = result {
                    failures += 1;
                    error!("heartbeat failed ({failures} in a row): {message}");
                }
                thread::sleep(Duration::from_secs(interval));
            }
        });
}

// -- accountstate.py ---------------------------------------------------------------

/// `AccountRefresh`: the owner profile and feature UUIDs, at start and once a day.
#[derive(Debug, Default)]
pub(crate) struct AccountRefresh {
    started: AtomicBool,
}

impl AccountRefresh {
    fn refresh(claim: &SharedClaim, runtime: &SharedRuntime) -> Result<bool, String> {
        let current = snapshot(claim);
        if !current.claimed() {
            return Ok(false);
        }
        let (account_id, prefs) = fetch_account(claim)?;
        if let Some(prefs) = prefs {
            runtime
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .set_track_prefs(prefs);
        }
        thread::sleep(Duration::from_secs(ACCOUNT_FEATURE_DELAY));
        let uuids = fetch_features(&snapshot(claim))?;
        let mut state = claim
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.account_id = account_id;
        state.feature_uuids = uuids;
        state.save();
        Ok(true)
    }

    pub(crate) fn start(&self, claim: SharedClaim, runtime: SharedRuntime) {
        if self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = thread::Builder::new()
            .name("rex-account-refresh".to_string())
            .spawn(move || {
                let mut failures = 0_u64;
                let mut next = 0_i64;
                loop {
                    let started = now();
                    if started >= next {
                        let result = Self::refresh(&claim, &runtime);
                        next = started + ACCOUNT_REFRESH_INTERVAL;
                        match result {
                            Ok(_) => failures = 0,
                            Err(message) => {
                                failures += 1;
                                error!(
                                    "claimed-account refresh failed ({failures} in a row): {message}"
                                );
                            }
                        }
                    }
                    thread::sleep(Duration::from_secs((next - now()).max(0) as u64));
                }
            });
    }
}

// AES-256 decryption, local for the same reason as accountstate.py's: the server
// path adds no crypto dependency. The table is the public Rijndael S-box.
const SBOX: [u8; 256] = [
    0x63, 0x7c, 0x77, 0x7b, 0xf2, 0x6b, 0x6f, 0xc5, 0x30, 0x01, 0x67, 0x2b, 0xfe, 0xd7, 0xab, 0x76,
    0xca, 0x82, 0xc9, 0x7d, 0xfa, 0x59, 0x47, 0xf0, 0xad, 0xd4, 0xa2, 0xaf, 0x9c, 0xa4, 0x72, 0xc0,
    0xb7, 0xfd, 0x93, 0x26, 0x36, 0x3f, 0xf7, 0xcc, 0x34, 0xa5, 0xe5, 0xf1, 0x71, 0xd8, 0x31, 0x15,
    0x04, 0xc7, 0x23, 0xc3, 0x18, 0x96, 0x05, 0x9a, 0x07, 0x12, 0x80, 0xe2, 0xeb, 0x27, 0xb2, 0x75,
    0x09, 0x83, 0x2c, 0x1a, 0x1b, 0x6e, 0x5a, 0xa0, 0x52, 0x3b, 0xd6, 0xb3, 0x29, 0xe3, 0x2f, 0x84,
    0x53, 0xd1, 0x00, 0xed, 0x20, 0xfc, 0xb1, 0x5b, 0x6a, 0xcb, 0xbe, 0x39, 0x4a, 0x4c, 0x58, 0xcf,
    0xd0, 0xef, 0xaa, 0xfb, 0x43, 0x4d, 0x33, 0x85, 0x45, 0xf9, 0x02, 0x7f, 0x50, 0x3c, 0x9f, 0xa8,
    0x51, 0xa3, 0x40, 0x8f, 0x92, 0x9d, 0x38, 0xf5, 0xbc, 0xb6, 0xda, 0x21, 0x10, 0xff, 0xf3, 0xd2,
    0xcd, 0x0c, 0x13, 0xec, 0x5f, 0x97, 0x44, 0x17, 0xc4, 0xa7, 0x7e, 0x3d, 0x64, 0x5d, 0x19, 0x73,
    0x60, 0x81, 0x4f, 0xdc, 0x22, 0x2a, 0x90, 0x88, 0x46, 0xee, 0xb8, 0x14, 0xde, 0x5e, 0x0b, 0xdb,
    0xe0, 0x32, 0x3a, 0x0a, 0x49, 0x06, 0x24, 0x5c, 0xc2, 0xd3, 0xac, 0x62, 0x91, 0x95, 0xe4, 0x79,
    0xe7, 0xc8, 0x37, 0x6d, 0x8d, 0xd5, 0x4e, 0xa9, 0x6c, 0x56, 0xf4, 0xea, 0x65, 0x7a, 0xae, 0x08,
    0xba, 0x78, 0x25, 0x2e, 0x1c, 0xa6, 0xb4, 0xc6, 0xe8, 0xdd, 0x74, 0x1f, 0x4b, 0xbd, 0x8b, 0x8a,
    0x70, 0x3e, 0xb5, 0x66, 0x48, 0x03, 0xf6, 0x0e, 0x61, 0x35, 0x57, 0xb9, 0x86, 0xc1, 0x1d, 0x9e,
    0xe1, 0xf8, 0x98, 0x11, 0x69, 0xd9, 0x8e, 0x94, 0x9b, 0x1e, 0x87, 0xe9, 0xce, 0x55, 0x28, 0xdf,
    0x8c, 0xa1, 0x89, 0x0d, 0xbf, 0xe6, 0x42, 0x68, 0x41, 0x99, 0x2d, 0x0f, 0xb0, 0x54, 0xbb, 0x16,
];

fn inv_sbox() -> [u8; 256] {
    let mut inverse = [0_u8; 256];
    for (index, value) in SBOX.iter().enumerate() {
        inverse[*value as usize] = index as u8;
    }
    inverse
}

fn gf_mul(mut left: u8, mut right: u8) -> u8 {
    let mut value = 0;
    for _ in 0..8 {
        if right & 1 != 0 {
            value ^= left;
        }
        let high = left & 0x80;
        left <<= 1;
        if high != 0 {
            left ^= 0x1b;
        }
        right >>= 1;
    }
    value
}

fn aes256_round_keys(key: &[u8; 32]) -> Vec<[u8; 16]> {
    let mut words: Vec<[u8; 4]> = key
        .chunks(4)
        .map(|chunk| [chunk[0], chunk[1], chunk[2], chunk[3]])
        .collect();
    let mut rcon = 1_u8;
    while words.len() < 60 {
        let index = words.len();
        let mut word = words[index - 1];
        if index % 8 == 0 {
            word = [
                SBOX[word[1] as usize] ^ rcon,
                SBOX[word[2] as usize],
                SBOX[word[3] as usize],
                SBOX[word[0] as usize],
            ];
            rcon = gf_mul(rcon, 2);
        } else if index % 8 == 4 {
            word = word.map(|value| SBOX[value as usize]);
        }
        let back = words[index - 8];
        words.push([
            back[0] ^ word[0],
            back[1] ^ word[1],
            back[2] ^ word[2],
            back[3] ^ word[3],
        ]);
    }
    words
        .chunks(4)
        .map(|chunk| {
            let mut round = [0_u8; 16];
            for (index, word) in chunk.iter().enumerate() {
                round[index * 4..index * 4 + 4].copy_from_slice(word);
            }
            round
        })
        .collect()
}

fn aes_decrypt_block(block: &[u8], keys: &[[u8; 16]], inverse: &[u8; 256]) -> [u8; 16] {
    let mut state = [0_u8; 16];
    for index in 0..16 {
        state[index] = block[index] ^ keys[14][index];
    }
    let inv_shift = |state: &[u8; 16]| {
        let mut out = *state;
        for row in 1..4 {
            for column in 0..4 {
                out[row + 4 * ((column + row) % 4)] = state[row + 4 * column];
            }
        }
        out
    };
    let inv_mix = |state: &[u8; 16]| {
        let matrix = [
            [14, 11, 13, 9],
            [9, 14, 11, 13],
            [13, 9, 14, 11],
            [11, 13, 9, 14],
        ];
        let mut out = [0_u8; 16];
        for column in 0..4 {
            for row in 0..4 {
                let mut value = 0;
                for offset in 0..4 {
                    value ^= gf_mul(matrix[row][offset], state[4 * column + offset]);
                }
                out[4 * column + row] = value;
            }
        }
        out
    };
    for round in (1..14).rev() {
        state = inv_shift(&state);
        state = state.map(|value| inverse[value as usize]);
        for index in 0..16 {
            state[index] ^= keys[round][index];
        }
        state = inv_mix(&state);
    }
    state = inv_shift(&state);
    state = state.map(|value| inverse[value as usize]);
    for index in 0..16 {
        state[index] ^= keys[0][index];
    }
    state
}

/// MD5 (RFC 1321), for PMS's key expansion only.
fn md5(input: &[u8]) -> [u8; 16] {
    const SHIFTS: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    let constants: Vec<u32> = (0..64)
        .map(|index| ((index as f64 + 1.0).sin().abs() * 4_294_967_296.0) as u32)
        .collect();
    let mut message = input.to_vec();
    let bits = (input.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bits.to_le_bytes());
    let (mut a0, mut b0, mut c0, mut d0) = (
        0x6745_2301_u32,
        0xefcd_ab89_u32,
        0x98ba_dcfe_u32,
        0x1032_5476_u32,
    );
    for chunk in message.chunks(64) {
        let words: Vec<u32> = chunk
            .chunks(4)
            .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
            .collect();
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for index in 0..64 {
            let (f, g) = match index / 16 {
                0 => ((b & c) | (!b & d), index),
                1 => ((d & b) | (!d & c), (5 * index + 1) % 16),
                2 => (b ^ c ^ d, (3 * index + 5) % 16),
                _ => (c ^ (b | !d), (7 * index) % 16),
            };
            let f = f
                .wrapping_add(a)
                .wrapping_add(constants[index])
                .wrapping_add(words[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(SHIFTS[index]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut out = [0_u8; 16];
    out[..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..].copy_from_slice(&d0.to_le_bytes());
    out
}

/// `base64.b64decode(..., validate=True)` (or the urlsafe alphabet, unvalidated
/// beyond the alphabet): `None` where Python raises.
pub(super) fn b64decode(text: &str, urlsafe: bool) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if bytes.len() % 4 != 0 {
        return None;
    }
    let value = |byte: u8| -> Option<u32> {
        Some(match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' if !urlsafe => 62,
            b'/' if !urlsafe => 63,
            b'-' if urlsafe => 62,
            b'_' if urlsafe => 63,
            _ => return None,
        } as u32)
    };
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for (index, chunk) in bytes.chunks(4).enumerate() {
        let last = index == bytes.len() / 4 - 1;
        let padding = chunk.iter().rev().take_while(|byte| **byte == b'=').count();
        if padding > 2 || (padding > 0 && !last) {
            return None;
        }
        let mut accumulator = 0_u32;
        for byte in &chunk[..4 - padding] {
            accumulator = (accumulator << 6) | value(*byte)?;
        }
        accumulator <<= 6 * padding as u32;
        let decoded = accumulator.to_be_bytes();
        out.extend_from_slice(&decoded[1..4 - padding]);
    }
    Some(out)
}

/// `_decrypt_scrobbling_token`: base64, AES-256-CBC with PMS's MD5 expansion
/// (`D1=MD5(secret)`, `D2=MD5(D1||secret)`, `D3=MD5(D2||secret)`), then PMS's
/// permissive strip of the count in the final byte.
fn decrypt_scrobbling_token(encoded: &str, secret: &[u8]) -> Result<String, String> {
    let ciphertext =
        b64decode(encoded, false).ok_or("scrobbling service token is not valid base64")?;
    if ciphertext.is_empty() || ciphertext.len() % 16 != 0 {
        return Err("scrobbling service token is not whole AES blocks".to_string());
    }
    if secret.len() != 32 {
        return Err("scrobbling decrypt secret must be exactly 32 bytes".to_string());
    }
    let mut expanded = Vec::new();
    let mut previous = Vec::new();
    while expanded.len() < 48 {
        let mut input = previous.clone();
        input.extend_from_slice(secret);
        previous = md5(&input).to_vec();
        expanded.extend_from_slice(&previous);
    }
    let mut key = [0_u8; 32];
    key.copy_from_slice(&expanded[..32]);
    let keys = aes256_round_keys(&key);
    let inverse = inv_sbox();
    let mut plaintext = Vec::with_capacity(ciphertext.len());
    let mut chain = expanded[32..48].to_vec();
    for block in ciphertext.chunks(16) {
        let decoded = aes_decrypt_block(block, &keys, &inverse);
        plaintext.extend(decoded.iter().zip(&chain).map(|(left, right)| left ^ right));
        chain = block.to_vec();
    }
    let count = *plaintext.last().unwrap_or(&0) as usize;
    if !(1..=16).contains(&count) {
        return Err("scrobbling service token has invalid padding count".to_string());
    }
    plaintext.truncate(plaintext.len() - count);
    String::from_utf8(plaintext).map_err(|_| "scrobbling service token is not UTF-8".to_string())
}

fn python_str(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "None".to_string(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Bool(true)) => "True".to_string(),
        Some(Value::Bool(false)) => "False".to_string(),
        Some(other) => other.to_string(),
    }
}

/// `ScrobblingBearerProvider`: the owner's short-lived scrobbling JWT, memory only.
#[derive(Debug, Default)]
struct BearerProvider {
    cached: Mutex<Option<(String, i64)>>,
}

impl BearerProvider {
    fn secret() -> Result<Vec<u8>, String> {
        let encoded = std::env::var(DECRYPT_SECRET_ENV).unwrap_or_default();
        if encoded.is_empty() {
            return Err(format!(
                "{DECRYPT_SECRET_ENV} is required for account-state sync"
            ));
        }
        let secret = b64decode(&encoded, false)
            .ok_or_else(|| format!("{DECRYPT_SECRET_ENV} is not valid base64"))?;
        if secret.len() != 32 {
            return Err("scrobbling decrypt secret must be exactly 32 bytes".to_string());
        }
        Ok(secret)
    }

    fn fetch(claim: &SharedClaim) -> Result<(String, i64), String> {
        let account_id =
            ensure_account_id(claim)?.ok_or("account id unavailable for scrobbling service")?;
        let current = snapshot(claim);
        let token = current.token.clone().unwrap_or_default();
        let url = format!(
            "{SERVICES_URL}?{}",
            urlencode(&[("auth_token", token.clone())])
        );
        let version = current.version.clone();
        let headers = [
            ("User-Agent", format!("PlexMediaServer/{version}")),
            ("Accept", "application/xml".to_string()),
            ("X-Plex-Client-Identifier", current.machine.clone()),
            ("X-Plex-Version", version),
            ("X-Plex-Provides", "server".to_string()),
            ("X-Plex-Platform", "Linux".to_string()),
            ("X-Plex-Product", "Plex Media Server".to_string()),
            ("X-Plex-Platform-Version", "6.1".to_string()),
            ("X-Plex-Device-Name", current.name.clone()),
            ("X-Plex-Device", "PC".to_string()),
            ("X-Plex-Token", token),
        ];
        let (_, body) =
            urlopen("GET", &url, &headers, None, 30).map_err(|failure| failure.to_string())?;
        let root = parse_xml(&body)?;
        let wanted = account_id.to_string();
        let service = root
            .all("user")
            .into_iter()
            .find(|user| python_str(user.get("id").map(|id| json!(id)).as_ref()) == wanted)
            .and_then(|user| {
                user.all("service")
                    .into_iter()
                    .find(|node| node.get("identifier") == Some("scrobbling"))
                    .cloned()
            });
        let token = service
            .as_ref()
            .and_then(|node| node.get("token"))
            .filter(|token| !token.is_empty())
            .ok_or("scrobbling service credential absent")?;
        let bearer = decrypt_scrobbling_token(token, &Self::secret()?)?;
        let parts = bearer.split('.').collect::<Vec<_>>();
        let segment = |part: &str| -> Option<Value> {
            let mut padded = part.to_string();
            while padded.len() % 4 != 0 {
                padded.push('=');
            }
            serde_json::from_slice(&b64decode(&padded, true)?).ok()
        };
        let (Some(header), Some(payload)) = (
            parts.first().and_then(|part| segment(part)),
            parts.get(1).and_then(|part| segment(part)),
        ) else {
            return Err("decrypted scrobbling credential is not a JWT".to_string());
        };
        let exp = payload.get("exp").and_then(Value::as_i64);
        if parts.len() != 3
            || header.get("alg").and_then(Value::as_str) != Some("RS256")
            || !payload.get("aud").is_some_and(Value::is_string)
            || !payload.get("iss").is_some_and(Value::is_string)
            || python_str(payload.get("userId")) != wanted
            || exp.is_none()
        {
            return Err("decrypted scrobbling JWT has an unexpected shape".to_string());
        }
        let exp = exp.unwrap_or_default();
        if exp <= now() {
            return Err("decrypted scrobbling JWT is expired".to_string());
        }
        Ok((bearer, exp))
    }

    fn bearer(&self, claim: &SharedClaim) -> Result<String, String> {
        let mut cached = self
            .cached
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((bearer, expires)) = cached.as_ref() {
            if *expires > now() + 30 {
                return Ok(bearer.clone());
            }
        }
        let fresh = Self::fetch(claim)?;
        *cached = Some(fresh.clone());
        Ok(fresh.0)
    }
}

/// `WatchStateSync`: one consent/page pair per interval, applied to the library.
#[derive(Debug)]
pub(crate) struct WatchStateSync {
    started: AtomicBool,
    interval: u64,
    provider: BearerProvider,
    failures: AtomicU64,
}

impl WatchStateSync {
    pub(crate) fn new(interval: u64) -> Self {
        Self {
            started: AtomicBool::new(false),
            interval,
            provider: BearerProvider::default(),
            failures: AtomicU64::new(0),
        }
    }

    fn read_json(url: &str, headers: &[(&str, String)]) -> Result<Value, String> {
        let (_, body) =
            urlopen("GET", url, headers, None, 30).map_err(|failure| failure.to_string())?;
        serde_json::from_slice(&body).map_err(|error| error.to_string())
    }

    fn refresh(&self, claim: &SharedClaim, runtime: &SharedRuntime) -> Result<usize, String> {
        if !snapshot(claim).claimed() {
            return Ok(0);
        }
        let Some(account_id) = ensure_account_id(claim)? else {
            return Ok(0);
        };
        let current = snapshot(claim);
        // `_server_headers`: the claim identity, then these four (Accept replaced in
        // place, the rest appended), in the dict order urllib sends them.
        let mut headers = current.headers();
        for (name, value) in headers.iter_mut() {
            if *name == "Accept" {
                *value = "*/*".to_string();
            }
        }
        headers.push(("User-Agent", format!("PlexMediaServer/{}", current.version)));
        headers.push(("Content-Type", "application/json".to_string()));
        headers.push(("X-Plex-Token", current.token.clone().unwrap_or_default()));
        let consent = Self::read_json(
            &CONSENT_URL.replace("%s", &account_id.to_string()),
            &headers,
        )?;
        // Every measured response was consent=true and deletionRequestedAt=null.
        if consent.get("consent") != Some(&Value::Bool(true))
            || !consent
                .get("deletionRequestedAt")
                .is_some_and(Value::is_null)
        {
            info!("cloud watch-state sync is not consented");
            return Ok(0);
        }
        let bearer = self.provider.bearer(claim)?;
        if bearer.is_empty() {
            return Err("no scrobbling bearer available".to_string());
        }
        let query = urlencode(&[
            (
                "after",
                snapshot(claim).view_state_cursor.unwrap_or_default(),
            ),
            ("count", "100".to_string()),
        ]);
        let page = Self::read_json(
            &format!(
                "{}?{query}",
                STATE_URL.replace("%s", &account_id.to_string())
            ),
            &[
                ("User-Agent", format!("PlexMediaServer/{}", current.version)),
                ("Accept", "*/*".to_string()),
                ("Authorization", format!("Bearer {bearer}")),
                ("Content-Type", "application/json".to_string()),
                ("X-Plex-Version", current.version.clone()),
                ("X-Plex-Product", "Plex Media Server".to_string()),
            ],
        )?;
        let mut applied = 0;
        if let Some(items) = page.get("items").and_then(Value::as_array) {
            let mut guard = runtime
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let guids = guard.guid_keys();
            for state in items {
                if guard.import_account_state(state, &guids) {
                    applied += 1;
                }
            }
            guard.save_if_dirty();
        }
        let info = page.get("pageInfo").cloned().unwrap_or(Value::Null);
        if let Some(cursor) = info
            .get("endCursor")
            .and_then(Value::as_str)
            .filter(|cursor| !cursor.is_empty())
        {
            // Last on purpose: a crash while applying a page must replay it.
            let mut state = claim
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.view_state_cursor = Some(cursor.to_string());
            state.save();
        }
        if info.get("hasNextPage") == Some(&Value::Bool(true)) {
            warning!("cloud state returned an unmeasured multi-page response");
        }
        self.failures.store(0, Ordering::SeqCst);
        Ok(applied)
    }

    /// Push the owner's watched/rating changes up to plex.tv, the symmetric POST of the
    /// state read: `POST scrobbles.plex.tv/state`, Bearer the same decrypted scrobbling
    /// credential the read uses, body `{"items":[...],"user":<owner>}` (measured 201).
    fn push(&self, claim: &SharedClaim, items: &[Value], user: i64) -> Result<(), String> {
        if items.is_empty() {
            return Ok(());
        }
        if !snapshot(claim).claimed() {
            return Ok(());
        }
        let bearer = self.provider.bearer(claim)?;
        if bearer.is_empty() {
            return Err("no scrobbling bearer available".to_string());
        }
        let version = snapshot(claim).version;
        let body = serde_json::to_vec(&json!({"items": items, "user": user})).unwrap_or_default();
        let headers = [
            ("User-Agent", format!("PlexMediaServer/{version}")),
            ("Accept", "*/*".to_string()),
            ("Authorization", format!("Bearer {bearer}")),
            ("Content-Type", "application/json".to_string()),
            ("X-Plex-Version", version),
            ("X-Plex-Product", "Plex Media Server".to_string()),
        ];
        let (status, _) = urlopen("POST", STATE_PUSH_URL, &headers, Some(&body), 30)
            .map_err(|failure| failure.to_string())?;
        info!("watch-state push -> {status} ({} item(s))", items.len());
        Ok(())
    }

    /// Fire-and-forget the owner's change to plex.tv, off the request path: a scrobble must
    /// not wait on the network. Only a configured sync (the decrypt secret) ever reaches here.
    pub(crate) fn push_async(sync: &Arc<Self>, claim: SharedClaim, items: Vec<Value>, user: i64) {
        if items.is_empty() {
            return;
        }
        let sync = Arc::clone(sync);
        let _ = thread::Builder::new()
            .name("rex-watch-push".to_string())
            .spawn(move || {
                if let Err(message) = sync.push(&claim, &items, user) {
                    error!("watch-state push failed: {message}");
                }
            });
    }

    pub(crate) fn start(self: &Arc<Self>, claim: SharedClaim, runtime: SharedRuntime) {
        if self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let sync = Arc::clone(self);
        let _ = thread::Builder::new()
            .name("rex-account-state".to_string())
            .spawn(move || loop {
                if let Err(message) = sync.refresh(&claim, &runtime) {
                    let failures = sync.failures.fetch_add(1, Ordering::SeqCst) + 1;
                    error!("cloud watch-state sync failed ({failures} in a row): {message}");
                }
                thread::sleep(Duration::from_secs(sync.interval));
            });
    }
}

/// What `main()` wires for plex.tv, held by the runtime so a claim can start it.
#[derive(Debug)]
pub(crate) struct PlexTv {
    pub claim: SharedClaim,
    pub refresh: AccountRefresh,
    pub sync: Option<Arc<WatchStateSync>>,
    /// The announce heartbeat, when `--announce-url` runs one: a claim announces at once.
    pub beat: Mutex<Option<Beat>>,
    /// rex-direct on an unclaimed start, waiting for the claim its provider knows rex by.
    pub direct: Mutex<Option<super::rexdirect::RexDirect>>,
    /// The tokens a claimed server lets in besides its own (`Claim.admits`).
    pub access: Arc<Access>,
    pub webhooks: Webhooks,
    /// A claim exchange is under way: a second claim sent meanwhile is refused, not exchanged.
    pub claiming: std::sync::atomic::AtomicBool,
    /// Wakes `republish_daily` when the public mapping changes (`set_public`).
    pub republish: Arc<Republish>,
}

impl PlexTv {
    pub(crate) fn new(claim: Claim, account_state_interval: u64) -> Self {
        let sync = std::env::var(DECRYPT_SECRET_ENV)
            .ok()
            .filter(|value| !value.is_empty())
            .map(|_| Arc::new(WatchStateSync::new(account_state_interval)));
        let claim_tokens = claim.access_tokens.clone();
        let claim_grants = claim.access_grants.clone();
        Self {
            claim: Arc::new(Mutex::new(claim)),
            refresh: AccountRefresh::default(),
            sync,
            beat: Mutex::new(None),
            direct: Mutex::new(None),
            access: Arc::new(Access::seeded(&claim_tokens, &claim_grants)),
            webhooks: Webhooks::default(),
            claiming: std::sync::atomic::AtomicBool::new(false),
            republish: Arc::new((Mutex::new(false), std::sync::Condvar::new())),
        }
    }

    /// The account threads `main()` starts for a claimed server, and a claim starts.
    pub(crate) fn start_account(&self, runtime: &SharedRuntime) {
        self.refresh.start(Arc::clone(&self.claim), Arc::clone(runtime));
        republish_daily(Arc::clone(&self.claim), Arc::clone(runtime), Arc::clone(&self.republish));
        if let Some(sync) = &self.sync {
            sync.start(Arc::clone(&self.claim), Arc::clone(runtime));
        }
    }
}

pub(crate) fn claim_path(catalog: &Path) -> PathBuf {
    // `os.path.dirname(os.path.abspath(catalog))`.
    std::path::absolute(catalog)
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("claim_state.json")
}

// -- what the server shows of it -------------------------------------------------

impl super::Runtime {
    /// Local operator configuration, persisted in the ordinary runtime preferences.
    /// The root router enforces owner authorization before entering this route.
    pub(super) fn route_local_webhooks(&mut self, request: &super::Request) -> super::Response {
        match request.method.as_str() {
            "GET" => {},
            "DELETE" => { self.prefs.remove("_rexWebhooks"); },
            "PUT" => {
                let Ok(value) = serde_json::from_slice::<Value>(&request.body) else {
                    return super::Response::error(400, "rex: invalid webhook configuration");
                };
                let Some(urls) = value.get("urls").and_then(Value::as_array) else {
                    return super::Response::error(400, "rex: urls must be an array");
                };
                if urls.len() > 64 || urls.iter().any(|url| !url.as_str().is_some_and(webhook_url)) {
                    return super::Response::error(400, "rex: invalid webhook URL");
                }
                let mut unique = Vec::new();
                for url in urls {
                    if !unique.contains(url) { unique.push(url.clone()); }
                }
                self.prefs.insert("_rexWebhooks".to_string(), Value::Array(unique));
            },
            _ => return super::Response::error(405, "rex: method not allowed"),
        }
        self.plextv.webhooks.set_local(self.local_webhooks());
        let mut response = super::Response::bytes(200, "application/json");
        response.body = json!({"urls": self.local_webhooks()}).to_string().into_bytes();
        response
    }

    fn local_webhooks(&self) -> Vec<String> {
        self.prefs.get("_rexWebhooks").and_then(Value::as_array).into_iter().flatten()
            .filter_map(Value::as_str).filter(|url| webhook_url(url)).map(str::to_string).collect()
    }

    pub(super) fn claim_mut(&mut self) -> std::sync::MutexGuard<'_, Claim> {
        self.plextv
            .claim
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn claim_snapshot(&self) -> Claim {
        snapshot(&self.plextv.claim)
    }

    /// One webhook event in Plex's documented payload (support.plex.tv, "Webhooks"; not
    /// recorded from a real PMS): Account, Server, the Player when there is one, and the
    /// item's own scalar fields as Metadata. Everyone is the owner until rex knows accounts.
    pub(super) fn webhook(&self, event: &str, row: &Value, player: Option<Value>) {
        let mut metadata = row
            .as_object()
            .map(|fields| {
                fields
                    .iter()
                    .filter(|(name, value)| !name.starts_with('_') && !value.is_array() && !value.is_object())
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect::<serde_json::Map<_, _>>()
            })
            .unwrap_or_default();
        // A season's and an episode's slug of their show is the show's own, as every read projects
        // it (`project_copy`, rex#36), not the one stored when the row was built.
        for (kind, parent, field) in [("season", "parentRatingKey", "parentSlug"), ("episode", "grandparentRatingKey", "grandparentSlug")] {
            if row.get("type").and_then(Value::as_str) != Some(kind) {
                continue;
            }
            let show = row.get(parent).map(super::string_value).and_then(|key| self.catalog.get(&key).and_then(|show| show.get("slug").cloned()));
            match show.filter(|slug| !super::string_value(slug).is_empty()) {
                Some(slug) => metadata.insert(field.to_string(), slug),
                None => metadata.shift_remove(field),
            };
        }
        let section = row.get("librarySectionID").map(super::string_value);
        if let Some(kind) = self
            .catalog
            .sections
            .iter()
            .find(|candidate| candidate.get("key").map(super::string_value) == section)
            .and_then(|found| found.get("type"))
        {
            metadata.insert("librarySectionType".to_string(), kind.clone());
        }
        // ponytail: a shared user's play as Plex's webhook docs describe it ("user" false, its
        // Account); only the owner's own payloads are measured.
        let (title, thumb) = self.account_user(self.viewer.id);
        let mut payload = json!({
            "event": event,
            "user": self.viewer.is_owner(),
            "owner": true,
            "Account": {"id": self.viewer.id, "thumb": thumb, "title": title},
            "Server": {"title": self.friendly, "uuid": self.machine},
        });
        if let Some(player) = player {
            payload["Player"] = player;
        }
        payload["Metadata"] = Value::Object(metadata);
        let thumb = row.get("_poster_url").and_then(Value::as_str).and_then(|url| {
            match self.uploads.len_of(url) {
                Some(len) if len <= 4 * 1024 * 1024 => self.upload(url).map(|(bytes, _)| WebhookThumb::Bytes(bytes)),
                Some(_) => None,
                None if webhook_url(url)
                    && !url.to_ascii_lowercase().contains("x-plex-token")
                    && !self.claim_snapshot().token.as_deref().filter(|token| !token.is_empty()).is_some_and(|token| url.contains(token))
                    => Some(WebhookThumb::Url(url.to_string())),
                None => None,
            }
        });
        self.plextv.webhooks.send(&self.plextv.claim, self.local_webhooks(), WebhookEvent {
            payload, thumb,
        });
    }

    /// Sends plex.tv the libraries again, when a real claim holds a server token.
    pub(super) fn republish_sections(&self) {
        if self.claim_snapshot().claimed() {
            republish(Arc::clone(&self.plextv.claim), self.private_address.clone(), self.published_sections());
        }
    }

    /// `GET /rex/claim`, rex's own: whether a real claim holds a token, and whether plex.tv
    /// refuses it (`verdict`), for an app that cannot tell from `/identity`, which keeps a real
    /// PMS's shape.
    pub(super) fn route_rex_claim(&self) -> super::Response {
        let claim = self.claim_snapshot();
        let claimed = claim.claimed();
        let since = claim.refused_since.filter(|_| claimed);
        // Not `Response::json`, which drops the nulls this answer names, and not plain
        // `application/json`, which a client not asking for JSON is answered as Plex XML.
        let mut response = super::Response::bytes(200, "application/json; charset=utf-8");
        response.body = json!({
            "claimed": claimed,
            "refused": since.is_some(),
            "refused_since": since,
            "owner": claim.owner.filter(|owner| claimed && !owner.is_empty()),
        })
        .to_string()
        .into_bytes();
        response
    }

    /// `DELETE /rex/claim`, rex's own: signs rex out of the account it is claimed with, from its next
    /// start on. A running rex never drops a claim, whose token its pubsub stream, heartbeat,
    /// watch sync and rex-direct hold; the start that follows never had it. plex.tv still lists the
    /// server until its owner removes it there.
    pub(super) fn route_sign_out(&self, token: &str) -> super::Response {
        let signed_out = self.plextv.claim.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).sign_out(token);
        match signed_out {
            Some(true) => {}
            Some(false) => return super::Response::error(500, "rex: could not write claim_state.json, so rex stays signed in"),
            // A new claim replaced the one this token is of since the gate let it in.
            None => return super::Response::error(401, "rex: not this claim's token"),
        }
        info!("signing out of Plex: the claim is dropped at the next start");
        let mut response = super::Response::bytes(200, "application/json; charset=utf-8");
        response.body = json!({"signed_out": true, "restart": true}).to_string().into_bytes();
        response
    }

    /// Whether `token` is the claim's own, which only rex's own machine and plex.tv's owner hold.
    pub(super) fn claim_token(&self, token: &str) -> bool {
        !token.is_empty() && self.claim_snapshot().token.as_deref() == Some(token)
    }

    /// A real claim plex.tv refuses the token of: a new claim may replace it.
    pub(super) fn claim_refused(&self) -> bool {
        refused_since(&self.plextv.claim).is_some()
    }

    /// `_claimed`: `--assert-claimed`, or a real claim.
    pub(super) fn claimed(&self) -> bool {
        self.assert_claimed || self.claim_snapshot().claimed()
    }

    /// The owner's Plex username: `--owner-username`, else the claimed account's, which
    /// the claim already holds, so a setup need not type it; `rex-owner` before a claim.
    pub(super) fn owner_name(&self) -> String {
        if !self.owner_username.is_empty() {
            return self.owner_username.clone();
        }
        let claim = self.claim_snapshot();
        if claim.claimed() {
            if let Some(owner) = claim.owner.filter(|owner| !owner.is_empty()) {
                return owner;
            }
        }
        "rex-owner".to_string()
    }

    /// `_owner`: what a real PMS reports as myPlexUsername, the owner's EMAIL.
    pub(super) fn owner(&self) -> String {
        let claim = self.claim_snapshot();
        if claim.claimed() {
            if let Some(value) = claim
                .email
                .filter(|value| !value.is_empty())
                .or(claim.owner.filter(|value| !value.is_empty()))
            {
                return value;
            }
        }
        self.owner_email.clone()
    }

    /// Local capabilities plus measured account UUIDs; cloud entitlements stay separate.
    pub(super) fn owner_features(&self) -> String {
        let mut features = super::OWNER_FEATURES.to_string();
        if let Some(transcoder) = &self.transcoder {
            features.push_str(",intro-markers,credits-markers,auto-sub-offsets,d4b4e08a-9201-4c99-9a52-8f2de8ff25cd");
            transcoder.with_hardware(|hardware| {
                if hardware.supports_tone_mapping() {
                    features.push_str(",tonemap,fd6683b9-1426-4b00-840f-cd5fb0904a6a");
                }
                if hardware.can_normalize_loudness() && hardware.can_boost_dialog() {
                    features.push_str(",pms-audio-enhance,2573654f-0985-4cef-9c53-28e78cc62f26");
                }
            });
        }
        // Measured: plexav, a DVR whose owner has no Plex Pass, names `livetv` (and not `dvr`,
        // the Pass's recording); Plex Web reads the DVRs (`/livetv/dvrs`) for its Live TV & DVR
        // settings only for a server naming either. rex records nothing.
        if self.has_livetv() {
            features.push_str(",livetv");
        }
        self.claim_snapshot().owner_features(&features)
    }

    /// `_identity_prefs`.
    pub(super) fn identity_pref(&self, id: &str) -> Option<Value> {
        match id {
            "FriendlyName" => Some(json!(self.friendly)),
            "MachineIdentifier" => Some(json!(self.machine)),
            "PlexOnlineMail" => Some(json!(if self.claimed() {
                self.owner()
            } else {
                String::new()
            })),
            _ => None,
        }
    }

    /// `myplex_account`: who this server is signed in as. No `authToken`: the token
    /// gate defaults OFF, so the claim token would reach every peer (cycle 49).
    pub(super) fn myplex_account(&self) -> super::Response {
        let claimed = self.claimed();
        let private = !self.private_address.is_empty();
        // A real PMS with a mapping answers its public address and port here
        // (`plextv_remote_access_s1436.json`); rex's is rex-direct's (`Claim::public`).
        let (public_address, public_port) = self
            .plextv
            .claim
            .lock()
            .ok()
            .and_then(|claim| claim.public.clone())
            .filter(|_| claimed)
            .unwrap_or_default();
        super::Response::json(
            200,
            json!({"MyPlex": {
                "username": if claimed { json!(self.owner()) } else { Value::Null },
                "mappingState": "mapped",
                "mappingError": "",
                "signInState": if claimed { "ok" } else { "none" },
                "publicAddress": public_address,
                "publicPort": public_port,
                "privateAddress": self.private_address,
                "privatePort": if private { self.private_port } else { 0 },
                "subscriptionFeatures": self.owner_features(),
                "subscriptionActive": true,
                "subscriptionState": "Active",
            }}),
        )
    }

    /// Each guid's first live row: one pass for a page of cloud states, where a pass per state
    /// held the runtime lock for a hundred passes over the library. `update_view` writes the
    /// row's other copies of the guid (#579).
    pub(super) fn guid_keys(&self) -> HashMap<String, String> {
        let mut keys = HashMap::new();
        for row in self.catalog.hot().lazy() {
            if let (Some(guid), Some(key)) = (row.get("guid").and_then(Field::as_str), super::key_of(&row)) {
                if !self.deleted.contains(&key) {
                    keys.entry(guid.to_string()).or_insert(key);
                }
            }
        }
        keys
    }

    /// `library.import_account_state`: one scrobbles.plex.tv row by its Plex GUID.
    /// An import, not a scrobble: no history row, no increment of a complete item and
    /// the cloud's timestamps rather than the local clock.
    pub(super) fn import_account_state(&mut self, state: &Value, guids: &HashMap<String, String>) -> bool {
        let Some(guid) = state.get("guid").and_then(Value::as_str) else {
            return false;
        };
        let Some(key) = guids.get(guid).cloned() else {
            return false;
        };
        let count = self
            .catalog
            .lazy_get(&key)
            .and_then(|row| {
                row.get("viewCount")
                    .and_then(|value| value.as_i64().or_else(|| value.as_str().and_then(|text| text.parse().ok())))
            })
            .unwrap_or(0);
        let Some(viewed_at) = state.get("viewedAt").and_then(Value::as_i64) else {
            return false;
        };
        let mut writes: Vec<(&str, Option<Value>)> = Vec::new();
        match state.get("viewState").and_then(Value::as_str) {
            Some("complete") => {
                writes.push(("viewCount", Some(json!(count.max(1)))));
                writes.push(("lastViewedAt", Some(json!(viewed_at.div_euclid(1000)))));
                writes.push(("viewOffset", None));
            }
            Some("unplayed") => {
                writes.push(("viewCount", None));
                writes.push(("lastViewedAt", None));
                writes.push(("viewOffset", None));
            }
            other => {
                warning!(
                    "unknown cloud viewState {} for {guid}",
                    other.map_or_else(|| "None".to_string(), |value| format!("'{value}'"))
                );
                return false;
            }
        }
        // Applied before the rating is validated, as there: a malformed rating
        // refuses the row with its view state already written.
        for (field, value) in writes.drain(..) {
            self.update_view(&key, field, value);
        }
        // All 39 measured rows paired rating and ratedAt; `-1` is the clear, and a row
        // with neither is view-only and leaves the stars alone.
        match (state.get("rating"), state.get("ratedAt")) {
            (Some(rating), Some(rated_at)) => {
                let (Some(rating), Some(rated_at)) = (rating.as_i64(), rated_at.as_i64()) else {
                    return false;
                };
                if rating < 0 {
                    writes.push(("userRating", None));
                    writes.push(("lastRatedAt", None));
                } else {
                    writes.push(("userRating", Some(json!(rating as f64))));
                    writes.push(("lastRatedAt", Some(json!(rated_at.div_euclid(1000)))));
                }
            }
            (None, None) => {}
            _ => return false,
        }
        for (field, value) in writes {
            self.update_view(&key, field, value);
        }
        true
    }
}

/// `REX_CLAIM`: the claim code an unclaimed start redeems by itself, for a container whose setup
/// page takes an environment variable but whose owner cannot reach rex from its own networks
/// (`local_request` refuses a claim through a reverse proxy).
///
/// Each code goes to plex.tv once, ever. The variable outlives the code by months and a container
/// restarts on its own, and repeated exchanges are what reset the account's tokens on 2026-09-11:
/// so the attempt is written down before it is made, and a code whose attempt cannot be written
/// down is not sent. However it ends rex runs on, as an exit would be restarted into this again.
pub(super) fn claim_on_start(runtime: &SharedRuntime, code: &str) {
    use sha2::{Digest, Sha256};
    if !code.starts_with("claim-") {
        warning!("REX_CLAIM is not a claim code, so rex stays unclaimed: copy one from https://www.plex.tv/claim, it starts with claim-");
        return;
    }
    let (claim, placeholder) = {
        let guard = runtime.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        (Arc::clone(&guard.plextv.claim), super::placeholder_machine(&guard.machine))
    };
    if placeholder {
        warning!("REX_CLAIM is not used: the catalog's machineIdentifier is a placeholder; seed a new catalog with rex catalog --seed");
        return;
    }
    let digest = format!("{:x}", Sha256::digest(code.as_bytes()));
    {
        let mut state = claim.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.tried_claim.as_deref() == Some(&digest) {
            warning!("REX_CLAIM holds a code rex already used, so rex stays unclaimed: copy a new one from https://www.plex.tv/claim and start rex with it within five minutes");
            return;
        }
        state.tried_claim = Some(digest);
        if !state.save() {
            error!("REX_CLAIM is not used: rex could not write claim_state.json, where a claim is kept");
            return;
        }
    }
    info!("claiming with the code in REX_CLAIM");
    finish_claim(runtime, code, "");
}

/// The half of `do_claim` that talks to plex.tv, run by `handle_connection` after the
/// router accepted the token and the runtime lock is released.
pub(super) fn finish_claim(runtime: &SharedRuntime, token: &str, _target: &str) -> super::Response {
    let plextv = {
        let guard = runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(&guard.plextv)
    };
    // The route's 409 looked before this request's exchange began: a second claim sent while the
    // first was still exchanging passed it and redeemed again, the repeat that reset the
    // account's tokens on 2026-09-11.
    if plextv.claiming.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return super::Response::error(409, "rex: a claim is already being made");
    }
    // Cleared however this ends, a panic in the exchange included: a flag left set refused
    // every later claim until a restart.
    struct Claiming<'a>(&'a std::sync::atomic::AtomicBool);
    impl Drop for Claiming<'_> {
        fn drop(&mut self) {
            self.0.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let claiming = Claiming(&plextv.claiming);
    // A claim plex.tv refuses the token of (`verdict`) is replaced by this one; a working one is
    // never exchanged again.
    let replacing = refused_since(&plextv.claim).is_some();
    let exchanged = if plextv.claim.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).claimed() && !replacing {
        Err(None)
    } else {
        refresh_version(&plextv.claim);
        exchange(&plextv.claim, token).map_err(Some)
    };
    drop(claiming);
    match exchanged {
        Ok(_) => {}
        Err(None) => return super::Response::error(409, "rex: already claimed"),
        Err(Some(message)) => {
            error!("claim exchange failed: {message} (if the code was used or is over about five minutes old, copy a new one from https://www.plex.tv/claim and claim again)");
            return super::Response::error(500, &format!("rex: claim exchange failed: {message}"));
        }
    }
    // What the probe PMS did next: POST /servers.xml, the device PUT, then the pubsub
    // stream that makes it present (`do_claim`).
    let (local_address, sections, attached) = {
        let mut guard = runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // An unclaimed start has no agent: it matches with Plex's agent from its claim on.
        let attached = guard.plex.is_none();
        if attached {
            let cache = claim_path(&guard.catalog_path).with_file_name("plex_cache.json");
            let agent = super::plexmeta::PlexMeta::new(Arc::clone(&plextv.claim), cache);
            guard.plex = Some(Arc::new(agent));
        }
        (guard.private_address.clone(), guard.published_sections(), attached)
    };
    if replacing {
        // The refused claim's list let its account's devices in; until the new one is read,
        // only the new token does.
        plextv.access.forget();
        info!("the refused claim is replaced");
    }
    if attached {
        // What its sources placed while there was no agent is named now, not 50 a pass every ten
        // minutes: a sponsor's rex given zurg before its claim held 7,035 releases on their release
        // names for what would have been a day (2026-10-24). `retry_blank` moves each row it leaves
        // blank an hour on, so the passes end.
        let shared = Arc::clone(runtime);
        let _ = thread::Builder::new().name("named-on-claim".to_string()).spawn(move || {
            while super::feed::retry_blank(&shared, 50) > 0 {}
        });
    }
    let direct = plextv.direct.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
    let registration = Arc::clone(&plextv);
    // rex-direct registers first, so the device PUT already names its URL; off the claim's
    // answer, which would otherwise wait on the provider.
    let account = Arc::clone(runtime);
    let _ = thread::Builder::new().name("rex-claimed".to_string()).spawn(move || {
        if let Some(direct) = direct {
            direct.start(Arc::clone(&registration));
        }
        let beat = registration.beat.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
        if !replacing {
            start_registration(Arc::clone(&registration.claim), local_address, sections, beat, None);
            return;
        }
        // The refused claim's threads run on and read the new token on their next turn: its
        // pubsub loop resubscribes within PUBSUB_RETRY, the heartbeat and rex-direct on their
        // interval. What the first claim did at once is done at once here.
        registration.access.reread(&registration.claim);
        register(&registration.claim, &local_address, &sections, beat.as_ref());
        if let Err(message) = AccountRefresh::refresh(&registration.claim, &account) {
            error!("claimed-account refresh failed: {message}");
        }
    });
    plextv.start_account(runtime);
    let guard = runtime
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.myplex_account()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn a_shared_users_webhook_hears_only_its_own_playback() {
        // rex-fun's live list, a webhook added to the owner and to the first shared user.
        let list = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/fixtures/plextv_server_webhooks_shared_s1022.xml"))
            .replacen("<webhooks>", "<webhooks><webhook url=\"http://shared/\"/>", 1)
            .replace("owner=\"1\" adsConsent=\"\" adsConsentSetAt=\"\" adsConsentReminderAt=\"\" experimentalFeatures=\"1\">\n  <webhooks>",
                     "owner=\"1\" adsConsent=\"\" adsConsentSetAt=\"\" adsConsentReminderAt=\"\" experimentalFeatures=\"1\">\n  <webhooks><webhook url=\"http://owner/\"/>");
        let hooks = webhooks_in(list.as_bytes()).unwrap();
        let heard = |payload: Value| hooks.iter().filter(|hook| hook.wants(&payload)).map(|hook| hook.url.as_str()).collect::<Vec<_>>();
        assert_eq!(heard(json!({"event": "media.play", "Account": {"id": 1}})), ["http://owner/"]);
        assert_eq!(heard(json!({"event": "library.new", "Account": {"id": 900000001}})), ["http://owner/"]);
        assert_eq!(heard(json!({"event": "media.play", "Account": {"id": 900000001}})), ["http://shared/", "http://owner/"]);
        assert_eq!(heard(json!({"event": "media.stop", "Account": {"id": 900000002}})), ["http://owner/"]);
    }

    #[test]
    fn a_sign_out_is_the_claims_own_and_outlives_a_failed_write() {
        let dir = std::env::temp_dir().join(format!("rex-plextv-signout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("claim_state.json");
        let load = || Claim::load("machine", path.clone(), "name", PMS_VERSION_FALLBACK);
        let mut claim = load();
        assert_eq!(claim.sign_out(""), None, "unclaimed");
        claim.token = Some("server-token".to_string());
        claim.owner = Some("owner".to_string());
        assert!(claim.save());
        assert_eq!(claim.sign_out("replaced"), None, "the token of a claim another took the place of");
        assert!(load().claimed());
        let kept = std::mem::replace(&mut claim.path, dir.join("gone").join("claim_state.json"));
        assert_eq!(claim.sign_out("server-token"), Some(false));
        assert!(!claim.signed_out, "what could not be written did not happen");
        claim.path = kept;
        assert_eq!(claim.sign_out("server-token"), Some(true));
        let kept = std::mem::replace(&mut claim.path, dir.join("gone").join("claim_state.json"));
        assert_eq!(claim.sign_out("server-token"), Some(false));
        assert!(claim.signed_out, "the one already written stands");
        claim.path = kept;
        let next = load();
        assert_eq!((next.claimed(), next.owner, next.machine.as_str()), (false, None, "machine"));
        assert!(!std::fs::read_to_string(&path).unwrap().contains("server-token"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// #579: a cloud state reaches every row with its guid, as a real PMS keeps one
    /// `metadata_item_settings` row per account and guid; another guid's row is left alone.
    #[test]
    fn a_cloud_state_reaches_every_copy_of_its_guid() {
        let dir = std::env::temp_dir().join(format!("rex-plextv-guid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let film = |key: &str, section: i64, guid: &str| {
            json!({"ratingKey": key, "key": format!("/library/metadata/{key}"), "type": "movie",
                   "title": "Sintel", "guid": guid, "librarySectionID": section})
        };
        let shared = "plex://movie/5d776d1796b655001fe3f5d3";
        let catalog = json!({"format": 1, "machineIdentifier": "guid-test", "friendlyName": "t",
            "sections": [{"key": "1", "type": 1, "title": "Movies"}, {"key": "2", "type": 1, "title": "Movies 4K"}],
            "items": [film("1", 1, shared), film("2", 2, shared), film("4", 1, "plex://movie/5d776b04594b2b001e6cc839")]});
        std::fs::write(dir.join("catalog.json"), serde_json::to_vec(&catalog).unwrap()).unwrap();
        let mut runtime = super::super::Runtime::load(super::super::RuntimeOptions {
            catalog: dir.join("catalog.json"),
            state: Some(dir.join("no-state")),
            assert_claimed: true,
            ..super::super::RuntimeOptions::default()
        })
        .unwrap();
        let guids = runtime.guid_keys();
        let state = json!({"guid": shared, "viewState": "complete", "viewedAt": 1793749981000_i64});
        assert!(runtime.import_account_state(&state, &guids));
        let count = |key: &str| runtime.catalog.get(key).and_then(|row| row.get("viewCount")).cloned();
        assert_eq!((count("1"), count("2"), count("4")), (Some(json!(1)), Some(json!(1)), None));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// rex#40: the SERVER record names the public address and port as a 1.43.6 PMS with Remote
    /// Access on a manual port names its own, attribute for attribute in its order; with none it is
    /// that PMS's record before the mapping, which plex.tv answers 422 and lists nowhere.
    #[test]
    fn the_server_record_names_the_public_address_and_port_as_a_mapped_pms_does() {
        let fixture: Value = serde_json::from_str(include_str!("../../../tests/fixtures/plextv_remote_access_s1436.json")).unwrap();
        let server = |body: &str| -> Vec<(String, String)> {
            let element = body.split("<Server ").nth(1).unwrap().split(" />").next().unwrap();
            let mut pairs = Vec::new();
            let mut rest = element;
            while let Some(eq) = rest.find("=\"") {
                let name = rest[..eq].trim().to_string();
                let close = rest[eq + 2..].find('"').unwrap();
                pairs.push((name, rest[eq + 2..eq + 2 + close].to_string()));
                rest = &rest[eq + 3 + close..];
            }
            pairs
        };
        let pms = |leg: &str| server(fixture[leg]["servers_xml"]["req_body"].as_str().unwrap());
        let (mapped, unmapped) = (pms("mapped"), pms("unmapped"));
        let value = |pairs: &[(String, String)], name: &str| pairs.iter().find(|(key, _)| key == name).map(|(_, value)| value.clone()).unwrap();
        let path = std::env::temp_dir().join(format!("rex-record-{}", uuid4())).join("claim_state.json");
        let mut claim = Claim::load(&value(&mapped, "machineIdentifier"), path, &value(&mapped, "name"), &value(&mapped, "version"));
        let local = value(&mapped, "localAddresses");
        let names = |pairs: &[(String, String)]| pairs.iter().map(|(key, _)| key.clone()).filter(|key| !key.starts_with("relay")).collect::<Vec<_>>();
        let ours = server(&server_record(&claim, &local, &[], 1));
        assert_eq!(names(&ours), names(&unmapped), "no mapping: no address or port, as plex.tv lists nowhere");
        claim.public = Some((value(&mapped, "address"), value(&mapped, "port").parse().unwrap()));
        let ours = server(&server_record(&claim, &local, &[], 1));
        assert_eq!(names(&ours), names(&mapped));
        for name in ["host", "address", "localAddresses", "port", "machineIdentifier", "name", "version"] {
            assert_eq!(value(&ours, name), value(&mapped, name), "{name}");
        }
        // plex.tv's answer to it carries the address and port, which rex#40's record lacked.
        let answer = fixture["mapped"]["servers_xml"]["res_body"].as_str().unwrap();
        assert!(answer.contains(&format!("address=\"{}\" port=\"{}\"", value(&mapped, "address"), value(&mapped, "port"))));
        assert_eq!(fixture["mapped"]["servers_xml"]["status"], 201);
        assert_eq!(fixture["unmapped"]["servers_xml"]["status"], 422);
    }

    #[test]
    fn only_a_401_to_the_current_token_refuses_the_claim_and_a_2xx_clears_it() {
        // What plex.tv answered once the server's device was removed (2026-11-16): 401 to the
        // token's calls, 403 to pubsub; neither a 403 nor a 5xx says the token is gone.
        let path = std::env::temp_dir().join(format!("rex-verdict-{}", uuid4())).join("claim_state.json");
        let mut claim = Claim::load("machine", path, "name", PMS_VERSION_FALLBACK);
        claim.token = Some("current".to_string());
        let shared: SharedClaim = Arc::new(Mutex::new(claim));
        for status in [403, 404, 422, 429, 500, 502, 503] {
            verdict(&shared, "current", status);
        }
        assert_eq!(refused_since(&shared), None);
        verdict(&shared, "replaced", 401);
        assert_eq!(refused_since(&shared), None, "a replaced token's 401 is not this claim's");
        verdict(&shared, "current", 401);
        let since = refused_since(&shared).expect("a 401 refuses the claim");
        verdict(&shared, "current", 401);
        verdict(&shared, "current", 503);
        verdict(&shared, "replaced", 200);
        assert_eq!(refused_since(&shared), Some(since), "kept from the first 401");
        verdict(&shared, "current", 200);
        assert_eq!(refused_since(&shared), None, "a 2xx clears it");
    }

    #[test]
    fn every_uuid_is_its_own() {
        // On Windows `/dev/urandom` did not open and every uuid was the zero one.
        let (first, second) = (uuid4(), uuid4());
        assert_ne!(first, second);
        assert_ne!(first, "00000000-0000-4000-8000-000000000000");
    }

    fn gzip(body: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(body).expect("gzip body");
        encoder.finish().expect("gzip finish")
    }

    #[test]
    fn a_release_version_has_four_numbers_and_a_hex_build() {
        assert!(pms_version_shape("1.43.4.10903-e5521bd8c"));
        assert!(pms_version_shape(PMS_VERSION_FALLBACK));
        for bad in ["", "1.43.4.10903", "1.43.4-e5521bd8c", "1.43.4.x-e5521bd8c", "1.43.4.10903-", "1.43.4.10903-rex"] {
            assert!(!pms_version_shape(bad), "{bad}");
        }
    }

    #[test]
    fn public_release_selection_ignores_unsupported_entries() {
        let mut list: Value = serde_json::from_str(include_str!("../../../tests/fixtures/plex_downloads_2026_10_22.json")).unwrap();
        let expected = list["computer"]["Linux"]["version"].as_str().unwrap().to_string();
        assert_eq!(release_version(&list), Some(expected.as_str()));
        assert_eq!(PMS_VERSION_FALLBACK, expected);
        // Keep the real list's NAS/client/other platform entries: none may replace Linux.
        list["computer"].as_object_mut().unwrap().remove("Linux");
        assert_eq!(release_version(&list), None);
        for bad in [Value::Null, json!(42), json!(""), json!("1.43.5"), json!("1.43.5.11029-not-a-build")] {
            list["computer"]["Linux"] = json!({"version": bad});
            assert_eq!(release_version(&list), None);
        }
    }

    #[test]
    fn a_last_known_release_survives_restart_but_invalid_cache_does_not() {
        let directory = std::env::temp_dir().join(format!("rex-pms-version-{}", uuid4()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("claim_state.json");
        let machine = "version-test";
        let list: Value = serde_json::from_str(include_str!("../../../tests/fixtures/plex_downloads_2026_10_22.json")).unwrap();
        let latest = release_version(&list).unwrap();
        let mut claim = Claim::load(machine, path.clone(), "server", "1.43.4.10903-e5521bd8c");
        claim.version = latest.to_string();
        claim.save();
        let restored = Claim::load(machine, path.clone(), "server", "1.43.4.10903-e5521bd8c");
        assert_eq!(restored.version, latest);
        assert!(!restored.claimed());
        assert_eq!(restored.headers().iter().find(|(name, _)| *name == "X-Plex-Version").unwrap().1, latest);
        // A newer binary already knows a public release: an older cache cannot undo it.
        std::fs::write(&path, json!({"machine": machine, "version": "1.43.4.10903-e5521bd8c"}).to_string()).unwrap();
        assert_eq!(Claim::load(machine, path.clone(), "server", latest).version, latest);
        std::fs::write(&path, json!({"machine": machine, "version": "invalid"}).to_string()).unwrap();
        assert_eq!(Claim::load(machine, path.clone(), "server", PMS_VERSION_FALLBACK).version, PMS_VERSION_FALLBACK);
        std::fs::write(&path, json!({"machine": "another-server", "version": latest}).to_string()).unwrap();
        assert_eq!(Claim::load(machine, path, "server", "1.43.4.10903-e5521bd8c").version, "1.43.4.10903-e5521bd8c");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn inflate_keeps_plain_and_normal_gzip_bodies() {
        let plain = b"plain response".to_vec();
        assert_eq!(inflate(&[], plain.clone()).expect("plain body"), plain);
        let encoded = gzip(b"decoded response");
        assert_eq!(
            inflate(&[("Content-Encoding".to_string(), "gzip".to_string())], encoded)
                .expect("gzip body"),
            b"decoded response"
        );
    }

    #[test]
    fn inflate_rejects_an_oversized_decoded_body() {
        let body = vec![b'x'; upstream::MAX_BODY_BYTES + 1];
        let error = inflate(
            &[("Content-Encoding".to_string(), "gzip".to_string())],
            gzip(&body),
        )
        .expect_err("decoded body over the cap");
        assert_eq!(error, "upstream body too large");
    }

    #[test]
    fn aes256_matches_the_nist_block_vector() {
        let key: Vec<u8> = (0..32)
            .map(|index| {
                u8::from_str_radix(
                    &"603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4"
                        [index * 2..index * 2 + 2],
                    16,
                )
                .unwrap()
            })
            .collect();
        let hex = |text: &str| -> Vec<u8> {
            (0..text.len() / 2)
                .map(|index| u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).unwrap())
                .collect()
        };
        let mut fixed = [0_u8; 32];
        fixed.copy_from_slice(&key);
        let block = aes_decrypt_block(
            &hex("f3eed1bdb5d2a03c064b5a7e3db181f8"),
            &aes256_round_keys(&fixed),
            &inv_sbox(),
        );
        assert_eq!(block.to_vec(), hex("6bc1bee22e409f96e93d7e117393172a"));
    }

    #[test]
    fn md5_matches_rfc_1321() {
        let digest = md5(b"abc")
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        assert_eq!(digest, "900150983cd24fb0d6963f7d28e17f72");
    }

    #[test]
    fn base64_is_strict_like_validate_true() {
        assert_eq!(b64decode("YWJj", false), Some(b"abc".to_vec()));
        assert_eq!(b64decode("YWI=", false), Some(b"ab".to_vec()));
        assert_eq!(b64decode("YWI", false), None);
        assert_eq!(b64decode("YW=j", false), None);
    }

    #[test]
    fn parses_the_documents_the_modules_read() {
        let root = parse_xml(
            b"<?xml version=\"1.0\"?>\n<users><user id=\"42\"><services><service identifier=\"s\" token=\"a&amp;b\"/></services></user></users>",
        )
        .unwrap();
        assert_eq!(root.all("service")[0].get("token"), Some("a&b"));
        assert!(parse_xml(b"<broken").is_err());
    }

    #[test]
    fn repr_matches_python() {
        assert_eq!(bytes_repr(b""), "b''");
        assert_eq!(bytes_repr(b"it's"), "b\"it's\"");
        assert_eq!(bytes_repr(b"a\nb\x00"), "b'a\\nb\\x00'");
    }
}
