//! `rex support`: send rex's log and its sources to DMM's support server, redacted, and print
//! the code a person posts in their support thread instead of the log itself.
//!
//! Support threads are public, and a `rex.log` written by an older build keeps every token that
//! build did not mask yet (card 850 masked them at the sink on 2026-11-26; logs from before carry
//! `X-Plex-Token=`, claim codes and the transcoder's own reads in plain text). So every line sent is
//! redacted again here with today's rules, plus the secret shapes a log has not been seen to carry
//! but a bundle must never hold (private keys, `*_KEY=`, `apikey=`, debrid download links).
//!
//! The upload is the support-logs Worker's contract (`debridmediamanager/support-logs`, README
//! "Contract"), as rex-android's `Support.kt` and zurg's Export Logs send it: a gzipped JSON
//! bundle `{"schema":1,"app","version","created_at","info","files"}` POSTed to `/v1/bundles` with
//! `Content-Encoding: gzip` and `X-Support-App`; a 201 answers `{"code","display","ttl_days"}`.
//! Staff read rex desktop codes with the same reader as zurg's and the Android app's.
//!
//! What it gathers, beside the logs it is given: the running rex on this machine, asked on
//! loopback the way the guides' checks ask it (`/identity`, `GET /rex/sources`, which answers no
//! credential, only its kind), and for each source whether this machine reaches its `url` at all:
//! the "upstream failed" row of the guides, measured instead of asked for.

use std::io::{Read, Write};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::runtime::logging::redact_tokens;
use crate::runtime::upstream;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_URL: &str = "https://logs.debridmediamanager.com";
/// Where the guides run rex: 32400, or 32500 beside a Plex Media Server on the same machine.
const SERVERS: [&str; 2] = ["http://127.0.0.1:32400", "http://127.0.0.1:32500"];
/// The newest part of each log. The Worker takes 25 MB gzipped; a day of rex at INFO is far less.
const MAX_LOG_BYTES: usize = 8 * 1024 * 1024;
const MASK: &str = "xxxxxxxxxxxxxxxxxxxx";
const SAVED: &str = "rex-support.json.gz";

const USAGE: &str = "usage: rex support [--log FILE]... [--server URL] [--save FILE]

Sends rex's log and what its sources look like from this machine to DMM's support
server, with every token and password hidden first, and prints a support code to post
in your support thread instead of the log. Only DMM's support staff can open a code,
and it is deleted after 7 days.

  --log FILE    a log to include; repeat for more. `-` reads it from standard input:
                  journalctl --user -u rex -n 20000 | ./rex support --log -
                  docker logs rex 2>&1 | docker exec -i rex /rex/rex support --log -
                Without --log, rex.log in this folder is used when there is one.
  --server URL  the running rex to ask (default: 127.0.0.1 on port 32400, then 32500)
  --save FILE   write the redacted bundle to FILE instead of sending it
";

#[derive(Debug, Default, PartialEq)]
struct Options {
    logs: Vec<String>,
    server: Option<String>,
    save: Option<String>,
    help: bool,
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut options = Options::default();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name, Some(value.to_string())),
            _ => (arg.as_str(), None),
        };
        match name {
            "-h" | "--help" => options.help = true,
            "--log" | "--server" | "--save" => {
                let value = match inline {
                    Some(value) => value,
                    None => {
                        index += 1;
                        args.get(index).cloned().ok_or_else(|| format!("{name} needs a value"))?
                    }
                };
                match name {
                    "--log" => options.logs.push(value),
                    "--server" if options.server.is_some() => return Err("--server was given twice".into()),
                    "--server" => options.server = Some(value.trim_end_matches('/').to_string()),
                    _ if options.save.is_some() => return Err("--save was given twice".into()),
                    _ => options.save = Some(value),
                }
            }
            _ => return Err(format!("unknown argument {arg} (rex support --help)")),
        }
        index += 1;
    }
    Ok(options)
}

/// `text` with every secret this bundle must not hold masked: rex's own log rules
/// (`logging::redact_tokens`, the same ones the sink applies today) on each line, then the shapes
/// below. A private key is cut out whole, across its lines.
pub fn redact(text: &str) -> String {
    static PEM: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static EXTRA: std::sync::OnceLock<[(regex::Regex, &'static str); 4]> = std::sync::OnceLock::new();
    let pem = PEM.get_or_init(|| {
        regex::Regex::new(r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|\z)").unwrap()
    });
    let extra = EXTRA.get_or_init(|| {
        [
            // `apikey=`, `api_key=`, `password=`, `secret=` in a url or a JSON string; plain or
            // percent-encoded once or more inside another url.
            (
                regex::Regex::new(r#"(?i)((?:\b|%(?:25)*[0-9a-f]{2})(?:api_?key|password|passwd|client_secret|secret)(?:=|%(?:25)*3d|"\s*:\s*"))[A-Za-z0-9_.~+/=%-]+"#).unwrap(),
                "${1}xxxxxxxxxxxxxxxxxxxx",
            ),
            // An environment line: `REX_DIRECT_KEY=...`, `TMDB_KEY=...`, `PLEX_TOKEN=...`.
            (
                regex::Regex::new(r"\b([A-Z][A-Z0-9_]*_(?:KEY|TOKEN|SECRET|PASSWORD)=)\S+").unwrap(),
                "${1}xxxxxxxxxxxxxxxxxxxx",
            ),
            // A Plex claim code wherever it stands (plex.tv's `claim-` and 20 characters).
            (regex::Regex::new(r"\b(claim-)[A-Za-z0-9_-]{6,}").unwrap(), "${1}xxxxxxxxxxxxxxxxxxxx"),
            // A Real-Debrid download link plays for anyone who has it, from any account.
            (
                regex::Regex::new(r"(?i)(\.download\.real-debrid\.[a-z]+/d/)[A-Za-z0-9]+").unwrap(),
                "${1}xxxxxxxxxxxxxxxxxxxx",
            ),
        ]
    });
    let text = pem.replace_all(text, "[private key hidden]");
    let mut out = String::with_capacity(text.len());
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let mut line = redact_tokens(line);
        for (pattern, replacement) in extra.iter() {
            if let std::borrow::Cow::Owned(changed) = pattern.replace_all(&line, *replacement) {
                line = changed;
            }
        }
        out.push_str(&line);
    }
    debug_assert!(MASK.len() == 20);
    out
}

/// A log's bytes as text: UTF-16 with a BOM (PowerShell 5's `>` writes that) or UTF-8, lossy,
/// with Windows line ends made plain; only the newest `MAX_LOG_BYTES`, from a whole line on.
fn log_text(bytes: &[u8]) -> String {
    let text = if bytes.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = bytes[2..].chunks_exact(2).map(|pair| u16::from_le_bytes([pair[0], pair[1]])).collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)).into_owned()
    };
    let text = text.replace("\r\n", "\n");
    if text.len() <= MAX_LOG_BYTES {
        return text;
    }
    let mut start = text.len() - MAX_LOG_BYTES;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    match text[start..].find('\n') {
        Some(newline) => text[start + newline + 1..].to_string(),
        None => text[start..].to_string(),
    }
}

/// The file name a log is sent under: its own name, never its folder (a home folder names its
/// owner), `stdin.log` for `-`, made unique.
fn log_name(path: &str, taken: &[String]) -> String {
    let base = if path == "-" {
        "stdin.log".to_string()
    } else {
        std::path::Path::new(path)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "rex.log".to_string())
    };
    let mut name = base.clone();
    let mut count = 2;
    while taken.contains(&name) {
        name = format!("{count}-{base}");
        count += 1;
    }
    name
}

fn get_json(url: &str, timeout: Duration) -> Option<Value> {
    let mut headers = vec![("Accept", "application/json".to_string())];
    // A rex started with one lists its sources to nobody else; `docker exec` hands it down.
    if let Some(token) = std::env::var("REX_FEED_TOKEN").ok().filter(|token| !token.trim().is_empty()) {
        headers.push(("Authorization", format!("Bearer {}", token.trim())));
    }
    let (status, _, body) = upstream::fetch("GET", url, &headers, b"", timeout).ok()?;
    (status == 200).then(|| serde_json::from_slice(&body).ok()).flatten()
}

/// The first of `candidates` that answers rex's own `GET /rex/sources` (a Plex Media Server on
/// 32400 does not), with that answer.
fn find_server(candidates: &[String]) -> Option<(String, Value)> {
    candidates.iter().find_map(|server| {
        let sources = get_json(&format!("{server}/rex/sources"), Duration::from_secs(3))?;
        sources.get("sources").is_some().then(|| (server.clone(), sources))
    })
}

/// Whether this machine reaches a source's `url`: any HTTP answer, 401 included, means it does,
/// as the guides' `curl -I` check reads it. Asked without the source's credential, which rex
/// never answers.
fn reach(url: &str) -> String {
    match upstream::fetch("HEAD", url, &[], b"", Duration::from_secs(5)) {
        Ok((status, _, _)) => format!("reachable from this machine (HTTP {status})"),
        Err(error) => format!("CANNOT reach it from this machine: {error}"),
    }
}

fn sources_report(sources: &Value) -> String {
    let list = sources.get("sources").and_then(Value::as_array).cloned().unwrap_or_default();
    if list.is_empty() {
        return "No source has registered with this rex.".to_string();
    }
    list.iter()
        .map(|source| {
            let field = |name: &str| source.get(name).and_then(Value::as_str).unwrap_or("").to_string();
            let url = field("url");
            let mut lines = vec![
                field("name"),
                format!("  url: {}", redact(&url)),
                format!("  {}", if url.is_empty() { "no url".to_string() } else { reach(&url) }),
                format!("  credential: {}", source.get("auth").and_then(Value::as_str).unwrap_or("none")),
            ];
            for key in ["features", "directories"] {
                if let Some(value) = source.get(key).filter(|value| !value.is_null()) {
                    lines.push(format!("  {key}: {}", redact(&value.to_string())));
                }
            }
            lines.join("\n")
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// `YYYY-MM-DDTHH:MM:SSZ` of a Unix time (Howard Hinnant's days-to-civil).
fn utc(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let secs = seconds.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", secs / 3600, secs % 3600 / 60, secs % 60)
}

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let _ = encoder.write_all(data);
    encoder.finish().unwrap_or_default()
}

/// "in 5 minutes" for a `Retry-After`, as the Android app words it.
fn retry_in(seconds: u64) -> String {
    match seconds {
        0..=89 => "in a minute".to_string(),
        90..=5399 => format!("in {} minutes", seconds.div_ceil(60)),
        _ => format!("in {} hours", seconds.div_ceil(3600)),
    }
}

/// Send `body` (the gzipped bundle) to `base`; the receipt's display code and days kept.
fn send(base: &str, body: &[u8]) -> Result<(String, i64), String> {
    let headers = [
        ("Content-Type", "application/json".to_string()),
        ("Content-Encoding", "gzip".to_string()),
        ("X-Support-App", "rex".to_string()),
        ("X-Support-Version", VERSION.to_string()),
        ("User-Agent", format!("rex/{VERSION}")),
    ];
    let (status, response_headers, payload) =
        upstream::fetch("POST", &format!("{base}/v1/bundles"), &headers, body, Duration::from_secs(60))
            .map_err(|error| format!("cannot reach the support server ({error})"))?;
    let answer: Value = serde_json::from_slice(&payload).unwrap_or(Value::Null);
    if status == 201 {
        let code = answer.get("display").or_else(|| answer.get("code")).and_then(Value::as_str);
        return match code {
            Some(code) => Ok((code.to_string(), answer.get("ttl_days").and_then(Value::as_i64).unwrap_or(7))),
            None => Err("the support server sent an answer rex cannot read".to_string()),
        };
    }
    let said = answer.get("error").and_then(Value::as_str).map(|reason| format!(": {reason}")).unwrap_or_default();
    Err(match status {
        429 => {
            let after = response_headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("retry-after"))
                .and_then(|(_, value)| value.parse::<u64>().ok());
            format!("too many sends for now, try again {}", after.map(retry_in).unwrap_or_else(|| "later".into()))
        }
        413 => format!("the logs are too big to send{said}"),
        _ => format!("the support server turned it down (HTTP {status}){said}"),
    })
}

pub fn main(args: &[String]) -> Result<(), String> {
    let options = parse(args)?;
    if options.help {
        print!("{USAGE}");
        return Ok(());
    }
    let mut logs = options.logs.clone();
    if logs.is_empty() && std::path::Path::new("rex.log").is_file() {
        logs.push("rex.log".to_string());
    }

    let mut files: Vec<Value> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    let mut described: Vec<String> = Vec::new();
    for path in &logs {
        let bytes = if path == "-" {
            let mut bytes = Vec::new();
            std::io::stdin().read_to_end(&mut bytes).map_err(|error| format!("cannot read standard input: {error}"))?;
            bytes
        } else {
            std::fs::read(path).map_err(|error| format!("cannot read {path}: {error}"))?
        };
        let text = redact(&log_text(&bytes));
        let name = log_name(path, &names);
        described.push(format!("{name} ({} lines)", text.lines().count()));
        names.push(name.clone());
        files.push(json!({"name": name, "text": text}));
    }

    let candidates: Vec<String> = match &options.server {
        Some(server) => vec![server.clone()],
        None => SERVERS.iter().map(|server| server.to_string()).collect(),
    };
    let mut info = Map::new();
    info.insert("rex".into(), json!(VERSION));
    info.insert("System".into(), json!(format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)));
    match find_server(&candidates) {
        Some((server, sources)) => {
            let identity = get_json(&format!("{server}/identity"), Duration::from_secs(3));
            let container = identity.as_ref().and_then(|identity| identity.get("MediaContainer"));
            let attribute = |name: &str| container.and_then(|c| c.get(name)).map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()));
            info.insert("Server".into(), json!(server));
            if let Some(claimed) = attribute("claimed") {
                info.insert("Claimed".into(), json!(if matches!(claimed.as_str(), "1" | "true") { "yes" } else { "no" }));
            }
            if let Some(machine) = attribute("machineIdentifier") {
                info.insert("Machine".into(), json!(machine));
            }
            let count = sources.get("sources").and_then(Value::as_array).map_or(0, Vec::len);
            info.insert("Sources".into(), json!(count.to_string()));
            names.push("sources.txt".into());
            described.push("sources.txt".into());
            files.push(json!({"name": "sources.txt", "text": sources_report(&sources)}));
        }
        None => {
            let asked = candidates.iter().map(|server| server.trim_start_matches("http://")).collect::<Vec<_>>().join(" or ");
            info.insert("Server".into(), json!(format!("no rex answered at {asked}")));
        }
    }
    if logs.is_empty() {
        info.insert("Logs".into(), json!("none given"));
        eprintln!("No log given and no rex.log in this folder: sending what rex's server says only. Add --log (rex support --help).");
    }

    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    let bundle = json!({
        "schema": 1, "app": "rex", "version": VERSION, "created_at": utc(now),
        "info": Value::Object(info), "files": files,
    });
    let body = gzip(bundle.to_string().as_bytes());

    if let Some(path) = &options.save {
        std::fs::write(path, &body).map_err(|error| format!("cannot write {path}: {error}"))?;
        println!("Saved {} to {path}, with tokens and passwords hidden.", described.join(", "));
        println!("Send it later with rex support (without --save), or attach the file to your support thread.");
        return Ok(());
    }

    println!("Sending {} to DMM's support server, with tokens and passwords hidden.", described.join(", "));
    let base = std::env::var("REX_SUPPORT_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    match send(base.trim_end_matches('/'), &body) {
        Ok((code, days)) => {
            println!("Support code: {code}");
            println!("Post this code in your support thread. Only DMM's support staff can open it, and it is deleted after {days} days.");
            Ok(())
        }
        Err(reason) => {
            std::fs::write(SAVED, &body).map_err(|error| format!("could not send it ({reason}), and cannot write {SAVED}: {error}"))?;
            Err(format!("could not send it: {reason}.\nThe same redacted bundle is saved as {SAVED} in this folder: attach that file to your support thread instead."))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(case: &Value, name: &str) -> Vec<String> {
        case[name].as_array().unwrap().iter().map(|value| value.as_str().unwrap().to_string()).collect()
    }

    /// Lines from real rex logs (secrets swapped for fakes of the same shape) and the shapes a
    /// bundle must hide besides: every secret gone, every kept string still there.
    #[test]
    fn the_support_fixture_is_redacted() {
        let table: Value = serde_json::from_str(include_str!("../../tests/fixtures/support/log_lines.json")).unwrap();
        let mut failed = Vec::new();
        for group in ["real", "synthetic", "blocks"] {
            for case in table[group].as_array().unwrap() {
                let text = case.get("line").or_else(|| case.get("text")).and_then(Value::as_str).unwrap();
                let masked = redact(text);
                let leaked: Vec<_> = strings(case, "secrets").into_iter().filter(|secret| masked.contains(secret.as_str())).collect();
                let lost: Vec<_> = strings(case, "kept").into_iter().filter(|kept| !masked.contains(kept.as_str())).collect();
                if !leaked.is_empty() || !lost.is_empty() {
                    failed.push(format!("[{group}] {text}\n  -> {masked}\n  leaked {leaked:?} lost {lost:?}"));
                }
            }
        }
        assert!(failed.is_empty(), "{}", failed.join("\n\n"));
    }

    #[test]
    fn a_line_without_secrets_is_unchanged() {
        let line = "02:09:51 INFO    SOURCES pixel registered at http://127.0.0.1:21644";
        assert_eq!(redact(line), line);
        assert_eq!(redact("a\nb\n"), "a\nb\n");
    }

    #[test]
    fn logs_are_read_as_text_from_the_newest_whole_line() {
        assert_eq!(log_text(b"\xEF\xBB\xBFone\r\ntwo\r\n"), "one\ntwo\n");
        let utf16: Vec<u8> = [0xFF, 0xFE].into_iter().chain("hi\r\n".encode_utf16().flat_map(u16::to_le_bytes)).collect();
        assert_eq!(log_text(&utf16), "hi\n");
        let big = format!("{}\nlast line\n", "x".repeat(MAX_LOG_BYTES + 10));
        assert_eq!(log_text(big.as_bytes()), "last line\n");
    }

    #[test]
    fn logs_are_named_by_their_file_only() {
        assert_eq!(log_name("/home/someone/rex/rex.log", &[]), "rex.log");
        assert_eq!(log_name(r"C:\Users\someone\rex\rex.log", &[]).rsplit('\\').next().unwrap(), "rex.log");
        assert_eq!(log_name("-", &[]), "stdin.log");
        assert_eq!(log_name("rex.log", &["rex.log".to_string()]), "2-rex.log");
    }

    #[test]
    fn options_parse_like_the_server_flags() {
        let args = |values: &[&str]| values.iter().map(|value| value.to_string()).collect::<Vec<_>>();
        assert_eq!(
            parse(&args(&["--log", "a.log", "--log=-", "--server", "http://127.0.0.1:32500/", "--save", "x.gz"])).unwrap(),
            Options { logs: vec!["a.log".into(), "-".into()], server: Some("http://127.0.0.1:32500".into()), save: Some("x.gz".into()), help: false }
        );
        assert_eq!(parse(&args(&["--log"])).unwrap_err(), "--log needs a value");
        assert!(parse(&args(&["--bogus"])).unwrap_err().starts_with("unknown argument --bogus"));
        assert!(parse(&args(&["-h"])).unwrap().help);
    }

    #[test]
    fn utc_times_are_rfc3339() {
        assert_eq!(utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc(1_794_390_402), "2026-11-11T09:46:42Z");
        assert_eq!(utc(951_782_400), "2000-02-29T00:00:00Z");
    }
}
