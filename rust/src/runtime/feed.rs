//! The feed: sources push their items here, and rex lists or queries no source.
//!
//! `docs/feed-api.md` is the reference. A request is admitted from any peer on a private
//! network (no token, never the Plex gate; `source_peer`), parsed, classified under the
//! runtime lock, identified off it (Plex's matcher is a network lookup), and
//! applied under it again, then saved before it is answered. Feed requests apply one at a
//! time (`FEED`), which is also what keeps a snapshot's chunks in order. A source pushes
//! under the name it registered with `PUT /rex/sources/{name}` (`sources`).
//!
//! A row the feed made carries `_source`, `_sid` (the source's id), `_path` (its bytes
//! under the source's url) and `_ids` (the ids it was identified by). An item without
//! `media_info` is not a row at all: it waits in `feed_held` until a push brings one.
//!
//! A real PMS makes every file of one title one item, each file a Media of it, so a
//! second release of a movie or episode already here joins its row (`fold_versions`).
//! Each Media of such a row carries its own `_source`, `_sid` and `_path`, and the row's
//! own are always its first Media's.

use super::scan::{extension, is_sample, name_release, row_files, under, Arrival, Found, Library};
use super::source::{is_video, Source};
use super::*;
use std::collections::BTreeMap;
use std::sync::LazyLock;

/// The snapshot each source is in the middle of, and the lock every feed request holds.
static FEED: LazyLock<Mutex<HashMap<String, Session>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

struct Session {
    id: String,
    next_part: u64,
    seen: HashSet<String>,
}

/// The code each `DELETE /rex/sources/{name}` answered, until it is confirmed or expires.
/// In memory only: a restart forgets every pending delete.
static DELETES: LazyLock<Mutex<HashMap<String, (String, std::time::Instant)>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// How long a source delete's code confirms it, in seconds.
const DELETE_WINDOW: u64 = 300;

/// What was logged once since the start: a `directories` entry left out (`source`, entry), and
/// a row kept where it is because its releases sit in folders of different libraries (its key).
/// A source registers again at every push session and pushes every row in each snapshot.
static SAID: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

/// Whether `what` is said for the first time since the start.
fn first_time(what: String) -> bool {
    SAID.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(what)
}

/// One pushed item, its defaults filled in.
#[derive(Debug, Clone)]
pub(super) struct Item {
    pub(super) id: String,
    pub(super) path: String,
    pub(super) file: String,
    pub(super) library: Option<String>,
    pub(super) name: String,
    pub(super) release: String,
    pub(super) size: u64,
    pub(super) hash: Option<String>,
    imdb: Option<String>,
    tmdb: Option<String>,
    pub(super) ids: Map<String, Value>,
    pub(super) media_info: Option<Value>,
    /// What the source calls this file's `media_info` (`probe`): kept on its version, so a later
    /// push may leave the probe out while it is the same (`wants`).
    pub(super) probe: Option<String>,
    /// The source's explicit movie edition; absent preserves it, empty clears it.
    edition: Option<String>,
    /// Where the provider lists the file inside its release; `""` at its top level, `None`
    /// when the source does not say.
    folder: Option<String>,
    /// The `extraType` of a file its source pushed as an extra (`kind: "extra"`,
    /// `scan::pushed_extra_type`): a clip of its release's title, never an episode or a film.
    extra: Option<i64>,
    extra_for: Option<(String, ExternalIds)>,
    /// The item as pushed, for an `extra_for` extra: held while its title is not here, it is
    /// applied again from this when the title arrives (`attach_waiting_extras`).
    raw: Option<Value>,
    /// The source says nothing places the file (`kind: "unplaced"`): a title it placed the file
    /// as before is taken back, where an absent `kind` leaves it.
    unplaced: bool,
    /// Where the source placed the file, kept on the row as `_placed`: its `kind` ("movie" or
    /// "episode") and an episode's TMDB `season`, `episode` and `episode_end`. `None` when it
    /// sends no `kind` rex knows: nothing places the file, and its name is not read.
    pub(super) placed: Option<Value>,
    /// The season and episode a show's file its source did not number is on: its row's, when it
    /// has one, else the next in its release's file order (`number_unplaced`). Set before it is
    /// identified, which reads them.
    kept: Option<(i64, i64)>,
    /// What the source says the title is called and looks like (`display`): shown only while
    /// nothing identifies the row (`scan::dress`), and never over a field a person locked.
    pub(super) display: Option<Map<String, Value>>,
    /// The sidecar subtitles the source serves beside the file (`subtitles`); `None` when it
    /// sent none, which keeps what the row has, as an absent `chapters` does.
    subtitles: Option<Vec<SourceSubtitle>>,
    /// The collections its title (a film, or an episode's show) is in, by name, in its library
    /// (`collections`); `None` when it sent none, which keeps what the title has.
    collections: Option<Vec<String>>,
    /// The playlists the file is in, by title, and its 1-based position in each (`playlists`);
    /// `None` when it sent none, which keeps what the row has.
    playlists: Option<BTreeMap<String, i64>>,
    /// A track's sidecar lyrics (`lyrics`: `.lrc` or `.txt` files beside it at the source), as
    /// (path, format, size); `None` when it sent none, which keeps what the track has.
    pub(super) lyrics: Option<Vec<(String, String, Option<u64>)>>,
    /// A track's loudness as its source analysed it (`loudness`), in PMS's own names.
    pub(super) loudness: Option<Map<String, Value>>,
    /// The Live TV channel a live item is (`channel`, `livetv::channel_field`): `None` when it
    /// sent none, which keeps what the row has; `Some(None)` for `null`, which ends it.
    channel: Option<Option<Value>>,
    /// Which part of its episode the file is (`part`, 1-based), kept as `_part`: the parts of one
    /// release's episode are one Media of several Parts (`join_parts`). `None` is the whole episode.
    part: Option<i64>,
}

/// One entry of an item's `subtitles`: a subtitle file under the source's url, which becomes
/// an external Stream of the item's own Part. Its language is the source's to say; rex reads
/// nothing off its name.
#[derive(Debug, Clone)]
struct SourceSubtitle {
    path: String,
    /// The extension, lower-cased: the Stream's `codec` and `format`, as an upload's form is.
    format: String,
    language: Option<String>,
    forced: bool,
    hearing_impaired: bool,
    size: Option<u64>,
    /// A VobSub's `.sub` (`sub`, with `sub_size`): the bitmaps its `.idx` (`path`) indexes,
    /// read only when a conversion or a client asks for them.
    sub: Option<(String, Option<u64>)>,
}

/// The fields an entry sets only sometimes: a stream rewritten without them drops them.
const SUBTITLE_FIELDS: [&str; 8] = ["forced", "hearingImpaired", "language", "languageTag", "languageCode", "_sourceSize", "_sourceSub", "_sourceSubSize"];

/// The most text a sidecar subtitle may hold: a feature's SRT is 50-150 KB, an ASS with
/// typesetting a few MB, and the text is kept on its row.
const SUBTITLE_TEXT_CAP: usize = 4 << 20;

/// An item's `subtitles`. Absent, `null` (a Go nil slice) or no list is none sent, so the row
/// keeps what it has; `[]` removes them. An entry rex cannot use is left out and said once,
/// never the item: one odd file beside a film would otherwise keep the film off rex.
fn subtitle_entries(source: &str, id: &str, value: Option<&Value>) -> Option<Vec<SourceSubtitle>> {
    let entries = match value {
        None | Some(Value::Null) => return None,
        Some(Value::Array(entries)) => entries,
        Some(_) => {
            say(source, id, "subtitles must be a list: the row keeps the subtitles it has");
            return None;
        }
    };
    let check = |entry: &Value| -> Result<SourceSubtitle, String> {
        let path = entry.get("path").and_then(Value::as_str).map(|path| path.trim_matches('/')).filter(|path| !path.is_empty());
        let path = path.ok_or_else(|| format!("subtitle entry {entry}: no path"))?;
        if path.split('/').any(|segment| segment.is_empty() || segment == "." || segment == "..") {
            return Err(format!("subtitle {path}: path has an empty, . or .. segment"));
        }
        let extension = |path: &str| {
            let name = path.rsplit('/').next().unwrap_or(path);
            name.rsplit_once('.').map(|(_, extension)| extension.to_ascii_lowercase()).unwrap_or_default()
        };
        let format = extension(path);
        // A VobSub is two files, its index and its bitmaps; nothing else an upload takes is.
        if format != "idx" && !SUBTITLE_FORMATS.contains(&format.as_str()) {
            return Err(format!("subtitle {path}: not a subtitle format an upload takes ({}) or a VobSub's .idx", SUBTITLE_FORMATS.join(", ")));
        }
        let sub = match (format.as_str(), entry.get("sub")) {
            ("idx", Some(Value::String(sub))) => {
                let sub = sub.trim_matches('/');
                if sub.is_empty() || sub.split('/').any(|segment| segment.is_empty() || segment == "." || segment == "..") || extension(sub) != "sub" {
                    return Err(format!("subtitle {path}: sub must be the path of its .sub"));
                }
                let size = match entry.get("sub_size") {
                    None | Some(Value::Null) => None,
                    Some(size) => Some(size.as_u64().ok_or_else(|| format!("subtitle {path}: sub_size must be a whole number of bytes"))?),
                };
                Some((sub.to_string(), size))
            }
            ("idx", _) => return Err(format!("subtitle {path}: a VobSub's .idx needs its .sub (sub)")),
            _ => None,
        };
        let flag = |field: &str| match entry.get(field) {
            None | Some(Value::Null) => Ok(false),
            Some(Value::Bool(flag)) => Ok(*flag),
            Some(_) => Err(format!("subtitle {path}: {field} must be true or false")),
        };
        let language = match entry.get("language") {
            None | Some(Value::Null) => None,
            Some(Value::String(code)) => Some(code.trim().to_string()).filter(|code| !code.is_empty()),
            Some(_) => return Err(format!("subtitle {path}: language must be a code")),
        };
        let size = match entry.get("size") {
            None | Some(Value::Null) => None,
            Some(size) => Some(size.as_u64().ok_or_else(|| format!("subtitle {path}: size must be a whole number of bytes"))?),
        };
        if size.is_some_and(|size| size > SUBTITLE_TEXT_CAP as u64) {
            return Err(format!("subtitle {path}: over {} bytes", SUBTITLE_TEXT_CAP));
        }
        Ok(SourceSubtitle { path: path.to_string(), format, language, forced: flag("forced")?, hearing_impaired: flag("hearing_impaired")?, size, sub })
    };
    let mut kept: Vec<SourceSubtitle> = Vec::new();
    for entry in entries {
        match check(entry) {
            Ok(subtitle) if kept.iter().any(|other| other.path == subtitle.path) => {
                say(source, id, &format!("subtitle {}: listed twice; left out", subtitle.path))
            }
            Ok(subtitle) => kept.push(subtitle),
            Err(reason) => say(source, id, &format!("{reason}; left out")),
        }
    }
    Some(kept)
}

/// What became of a subtitle rex could not use, said once since the start: a source pushes
/// every item again in each snapshot.
fn say(source: &str, id: &str, what: &str) {
    if first_time(format!("{source} {id} {what}")) {
        warning!("FEED {source} {id}: {what}");
    }
}

/// A pushed `display`, checked: the title's own `title`, `summary`, `date` (YYYY-MM-DD, or YYYY
/// for a film known only by its year), `thumb`
/// and `art`, its show's `title`, `summary`, `poster` and `art`, its season's `summary` and
/// `poster`. Artwork is an http(s) URL rex fetches as it fetches Plex's agent artwork, from
/// public hosts only; one under the source's own url is kept as `source://<name>/<path>` and
/// fetched from the source with its login, as its bytes are (a folder's thumbnails live on the
/// machine that serves them). Fields it does not know are left out; an empty one says nothing.
fn display_fields(display: &Map<String, Value>, source: &Source) -> Result<Map<String, Value>, String> {
    fn pick(from: &Map<String, Value>, fields: &[&str], within: &str, source: &Source) -> Result<Map<String, Value>, String> {
        let mut kept = Map::new();
        for field in fields {
            let Some(value) = from.get(*field).filter(|value| !value.is_null()) else { continue };
            let named = format!("display.{within}{field}");
            let raw = value.as_str().ok_or_else(|| format!("{named} must be a string"))?;
            let text = raw.trim();
            if text.is_empty() {
                continue;
            }
            let artwork = matches!(*field, "thumb" | "art" | "poster");
            if artwork && !(text.starts_with("https://") || text.starts_with("http://")) {
                return Err(format!("{named} must be an http(s) URL"));
            }
            if let Some(path) = source.own_path(text).filter(|_| artwork) {
                kept.insert(field.to_string(), json!(format!("source://{}/{path}", source.name)));
                continue;
            }
            let date = |text: &str| {
                let bytes = text.as_bytes();
                (bytes.len() == 4 || bytes.len() == 10 && bytes[4] == b'-' && bytes[7] == b'-')
                    && bytes.iter().enumerate().all(|(at, byte)| at == 4 || at == 7 || byte.is_ascii_digit())
            };
            if *field == "date" && !date(text) {
                return Err(format!("{named} must be YYYY-MM-DD or YYYY"));
            }
            // A title or summary is shown as its source wrote it; a URL or date is read trimmed.
            let artwork_or_date = artwork || *field == "date";
            kept.insert(field.to_string(), json!(if artwork_or_date { text } else { raw }));
        }
        Ok(kept)
    }
    let mut kept = pick(display, &["title", "summary", "date", "thumb", "art"], "", source)?;
    for (part, fields) in [
        ("show", &["title", "summary", "poster", "art"][..]),
        ("season", &["summary", "poster"][..]),
        // A track's artist and album, as an episode's show and season (`music.rs`).
        ("artist", &["title", "summary", "poster", "art"][..]),
        ("album", &["title", "summary", "poster", "date"][..]),
    ] {
        match display.get(part) {
            None | Some(Value::Null) => {}
            Some(Value::Object(inner)) => {
                let inner = pick(inner, fields, &format!("{part}."), source)?;
                if !inner.is_empty() {
                    kept.insert(part.to_string(), Value::Object(inner));
                }
            }
            Some(_) => return Err(format!("display.{part} must be an object")),
        }
    }
    Ok(kept)
}

/// The size ffprobe read off a file (`format.size`, a string in its JSON), for an item sent
/// without `size`: the probe is required anyway. None for a playlist, whose size is its text's.
fn probed_size(value: &Value) -> Option<u64> {
    let format = value.pointer("/media_info/format")?;
    if format.get("format_name").and_then(Value::as_str) == Some("hls") {
        return None;
    }
    match format.get("size")? {
        Value::String(text) => text.trim().parse().ok(),
        other => other.as_u64(),
    }
    .filter(|size| *size > 0)
}

impl Item {
    fn parse(source: &Source, value: &Value) -> Result<Self, (String, String)> {
        // A channel played from the library has no bytes of its own to probe: what clients are
        // told it is, is what rex converts every programme to (`livetv::scheduled_probe`). A
        // source's own `media_info` is replaced, since it cannot describe that.
        let owned;
        let value = if super::livetv::pushes_schedule(value) && value.get("path").and_then(Value::as_str).is_some_and(|path| path.to_ascii_lowercase().ends_with(".m3u8")) {
            let mut copy = value.clone();
            copy["media_info"] = super::livetv::scheduled_probe();
            if let Some(object) = copy.as_object_mut() {
                object.shift_remove("probe");
            }
            owned = copy;
            &owned
        } else {
            value
        };
        let text =|key: &str| value.get(key).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty()).map(str::to_string);
        let id = text("id").ok_or_else(|| (String::new(), "no id".to_string()))?;
        let refuse = |reason: &str| (id.clone(), reason.to_string());
        let path = text("path").map(|path| path.trim_matches('/').to_string()).filter(|path| !path.is_empty()).ok_or_else(|| refuse("no path"))?;
        if path.split('/').any(|segment| segment.is_empty() || segment == "." || segment == "..") {
            return Err(refuse("path has an empty, . or .. segment"));
        }
        let file = text("file").unwrap_or_else(|| source.default_file(&path));
        // A source that serves an HLS playlist (a YouTube relay) names it `.m3u8`, a video only
        // by its probe: rex plays one through a conversion, never as a file.
        let digest = text("probe").filter(|probe| probe.len() <= 128);
        // One sent by its probe's digest alone is taken as the file rex knows, or asked for whole.
        let playlist = is_playlist(&file)
            && match value.get("media_info").filter(|probe| !probe.is_null()) {
                Some(probe) => probe.pointer("/format/format_name").and_then(Value::as_str) == Some("hls"),
                // Whether it is live, as a channel must be, only its probe tells.
                None => digest.is_some() && value.get("channel").is_none_or(Value::is_null),
            };
        // A file its source pushes as a track is music (`music.rs`), by its kind: rex reads no
        // tag of it. Anything else is a video, as Plex's scanners take a video library's files.
        let track = text("kind").as_deref() == Some("track");
        if track && !super::music::is_audio(&file) {
            return Err(refuse("not an audio file"));
        }
        // A picture its source pushes as a photo (`photos.rs`), by its kind as well.
        let photo = text("kind").as_deref() == Some("photo");
        if photo && !super::photos::is_image(&file) {
            return Err(refuse("not an image file"));
        }
        if !track && !photo && !is_video(&file) && !playlist {
            return Err(refuse("not a video file"));
        }
        // A video scanner's rule: a song may well be called "Sample".
        if !track && !photo && is_sample(&file) {
            return Err(refuse("a sample"));
        }
        let segments: Vec<&str> = path.split('/').collect();
        let folder = (segments.len() > 1).then(|| segments[..segments.len() - 1].join("/"));
        let stem = |name: &str| name.rsplit_once('.').map_or(name, |(stem, _)| stem).to_string();
        let name = text("name").unwrap_or_else(|| match &folder {
            Some(folder) => folder.rsplit('/').next().unwrap_or(folder).to_string(),
            None => stem(segments[segments.len() - 1]),
        });
        let release = text("release").unwrap_or_else(|| folder.clone().unwrap_or_else(|| path.clone()));
        let ids = value.get("ids").and_then(Value::as_object).cloned().unwrap_or_default();
        let id_text = |key: &str| ids.get(key).map(string_value).filter(|v| !v.is_empty() && v != "null" && v != "0");
        let imdb = id_text("imdb").filter(|imdb| imdb.starts_with("tt"));
        let number = |key: &str, least: i64| {
            value.get(key).and_then(|n| n.as_i64().or_else(|| n.as_str()?.trim().parse().ok())).filter(|n| *n >= least)
        };
        let placed = text("kind").filter(|kind| matches!(kind.as_str(), "movie" | "episode" | "track" | "photo")).map(|kind| {
            let mut placed = Map::from_iter([("kind".to_string(), json!(kind))]);
            // A track sits on its album's `disc` (1 unless said) and `track`, Plex's own numbers.
            if kind == "track" {
                placed.insert("disc".to_string(), json!(number("disc", 1).unwrap_or(1)));
                if let Some(track) = number("track", 1) {
                    placed.insert("track".to_string(), json!(track));
                }
            }
            if let (true, Some(season), Some(episode)) = (kind == "episode", number("season", 0), number("episode", 1)) {
                placed.insert("season".to_string(), json!(season));
                placed.insert("episode".to_string(), json!(episode));
                if let Some(end) = number("episode_end", episode + 1) {
                    placed.insert("episode_end".to_string(), json!(end));
                }
            }
            // TMDB's id for the episode its source placed the file on: the content id rex
            // exchanges for Plex's episode (`identify::plex_episode`).
            if let (true, Some(id)) = (kind == "episode", number("tmdb_episode", 1)) {
                placed.insert("tmdb_episode".to_string(), json!(id));
            }
            // The same episode's TVDB and IMDb ids, where its source knows them: Plex's agent lists
            // only those for some shows' episodes (Animaniacs S1E2 on, rex-fun 2026-10-23), and
            // where Plex's order is not TMDB's the TMDB numbers name another episode of Plex's
            // (`identify::plex_episode_by`).
            if let (true, Some(id)) = (kind == "episode", number("tvdb_episode", 1)) {
                placed.insert("tvdb_episode".to_string(), json!(id));
            }
            if let (true, Some(id)) = (kind == "episode", text("imdb_episode").filter(|id| id.starts_with("tt"))) {
                placed.insert("imdb_episode".to_string(), json!(id));
            }
            Value::Object(placed)
        });
        let edition = match value.get("edition_title") {
            None => None,
            Some(Value::String(title)) if text("kind").as_deref() == Some("movie") => Some(title.trim().to_string()),
            Some(Value::String(_)) => return Err(refuse("edition_title requires kind movie")),
            Some(_) => return Err(refuse("edition_title must be a string")),
        };
        let display = match value.get("display") {
            None | Some(Value::Null) => None,
            Some(Value::Object(display)) => Some(display_fields(display, source).map_err(|reason| refuse(&reason))?),
            Some(_) => return Err(refuse("display must be an object")),
        };
        let collections = match value.get("collections") {
            None | Some(Value::Null) => None,
            Some(Value::Array(names)) => {
                let mut kept: Vec<String> = Vec::new();
                for name in names {
                    let Some(name) = name.as_str().map(str::trim).filter(|name| !name.is_empty()) else {
                        return Err(refuse("collections must be a list of names"));
                    };
                    if !kept.iter().any(|seen| seen.to_lowercase() == name.to_lowercase()) {
                        kept.push(name.to_string());
                    }
                }
                Some(kept)
            }
            Some(_) => return Err(refuse("collections must be a list of names")),
        };
        let playlists = match value.get("playlists") {
            None | Some(Value::Null) => None,
            Some(Value::Object(entries)) => {
                let mut kept = BTreeMap::new();
                for (title, position) in entries {
                    let title = title.trim();
                    let Some(position) = position.as_i64().filter(|position| *position >= 1).filter(|_| !title.is_empty()) else {
                        return Err(refuse("playlists must map each title to its position, from 1"));
                    };
                    kept.insert(title.to_string(), position);
                }
                Some(kept)
            }
            Some(_) => return Err(refuse("playlists must map each title to its position, from 1")),
        };
        let channel = match value.get("channel") {
            None => None,
            Some(Value::Null) => Some(None),
            Some(channel) => {
                let duration = value.pointer("/media_info/format/duration").map(string_value).and_then(|text| text.trim().parse::<f64>().ok());
                if !playlist || duration.is_some_and(|seconds| seconds > 0.0) {
                    return Err(refuse("channel is only for a live channel: an .m3u8 whose probe has no duration"));
                }
                Some(Some(super::livetv::channel_field(channel).map_err(|reason| refuse(&reason))?))
            }
        };
        let lyrics = match value.get("lyrics") {
            None | Some(Value::Null) => None,
            Some(Value::Array(entries)) if track => Some(
                entries
                    .iter()
                    .filter_map(|entry| {
                        let path = entry.get("path").and_then(Value::as_str).map(|path| path.trim_matches('/'))?;
                        let format = path.rsplit_once('.').map(|(_, extension)| extension.to_ascii_lowercase())?;
                        let usable = matches!(format.as_str(), "lrc" | "txt")
                            && !path.split('/').any(|segment| segment.is_empty() || segment == "." || segment == "..");
                        if !usable {
                            say(&source.name, &id, &format!("lyrics {path}: not an .lrc or .txt path; left out"));
                            return None;
                        }
                        Some((path.to_string(), format, entry.get("size").and_then(Value::as_u64)))
                    })
                    .collect(),
            ),
            Some(_) => return Err(refuse("lyrics must be a list, on a track")),
        };
        let loudness = match value.get("loudness") {
            None | Some(Value::Null) => None,
            Some(Value::Object(loudness)) if track => Some(super::music::loudness_fields(loudness).map_err(|reason| refuse(&reason))?),
            Some(_) => return Err(refuse("loudness must be an object, on a track")),
        };
        let extra_for = value.get("extra_for").map(|parent| {
            let kind = parent.get("kind").and_then(Value::as_str).filter(|kind| matches!(*kind, "movie" | "show"));
            let ids = external_ids(&parent["ids"]);
            match kind {
                Some(kind) if !ids.is_empty() && text("kind").as_deref() == Some("extra") => Ok((kind.to_string(), ids)),
                _ => Err(refuse("extra_for needs a movie or show kind and external ids on an extra")),
            }
        }).transpose()?;
        Ok(Self {
            loudness,
            lyrics,
            channel,
            part: (text("kind").as_deref() == Some("episode")).then(|| number("part", 1)).flatten(),
            collections,
            playlists,
            subtitles: subtitle_entries(&source.name, &id, value.get("subtitles")),
            placed,
            edition,
            display,
            extra: (text("kind").as_deref() == Some("extra")).then(|| super::scan::pushed_extra_type(text("extra_type").as_deref())),
            raw: extra_for.is_some().then(|| value.clone()),
            extra_for,
            unplaced: text("kind").as_deref() == Some("unplaced"),
            kept: None,
            library: value.get("library").map(string_value).filter(|v| !v.is_empty() && v != "null"),
            size: value.get("size").and_then(Value::as_u64).filter(|size| *size > 0).or_else(|| probed_size(value)).unwrap_or(0),
            hash: text("hash").map(|hash| hash.to_ascii_lowercase()),
            probe: digest,
            tmdb: id_text("tmdb"),
            folder: value.get("folder").and_then(Value::as_str).map(|folder| folder.trim_matches('/').to_string()),
            // A probe with no streams is no probe: Plex Web will not play such an item
            // (findings, "An item without a probe cannot play"), so it is held like a missing one.
            media_info: value
                .get("media_info")
                .filter(|probe| probe.get("streams").and_then(Field::as_array).is_some_and(|streams| !streams.is_empty()))
                .cloned(),
            ids: Map::from_iter(
                [("imdb", imdb.clone()), ("tmdb", id_text("tmdb")), ("tvdb", id_text("tvdb")),
                 // A track's album: MusicBrainz's release id, or Plex's album guid (`music.rs`).
                 ("mbid", id_text("mbid").filter(|_| track)), ("plex", id_text("plex").filter(|guid| track && guid.starts_with("plex://album/"))),
                 // Its artist's MusicBrainz id, for an album nothing names (`music.rs`).
                 ("artist_mbid", id_text("artist_mbid").filter(|_| track))]
                    .into_iter()
                    .filter_map(|(key, value)| value.map(|value| (key.to_string(), json!(value)))),
            ),
            imdb,
            id,
            path,
            file,
            name,
            release,
        })
    }

    /// What `name_release` and `leaf_for` read, in `/api/library/entry`'s words.
    fn arrival(&self, source: &str) -> Arrival {
        let folder = self.file.rsplit_once('/').map_or(String::new(), |(folder, _)| folder.to_string());
        Arrival {
            found: Found { file: self.file.clone(), size: self.size },
            release: self.name.clone(),
            release_path: folder,
            entry: json!({"hash": self.hash, "imdb_id": self.imdb, "tmdb_id": self.tmdb,
                          "size": self.size, "media_info": self.media_info, "probe": self.probe}),
            extra: Map::from_iter([
                ("_source".to_string(), json!(source)),
                ("_sid".to_string(), json!(self.id)),
                ("_path".to_string(), json!(self.path)),
                ("_ids".to_string(), Value::Object(self.ids.clone())),
                // The item's `release` as its source sent it: what the source knows the release
                // by, answered back in its matches listing (`feed_matches`).
                ("_group".to_string(), json!(self.release)),
            ]
            .into_iter()
            .chain(self.folder.as_ref().map(|folder| ("_folder".to_string(), json!(folder))))
            .chain(self.part.map(|part| ("_part".to_string(), json!(part))))
            .chain(self.placed.as_ref().map(|placed| ("_placed".to_string(), placed.clone())))
            .chain(self.display.as_ref().map(|display| ("_display".to_string(), Value::Object(display.clone()))))
            .chain(self.channel.clone().flatten().map(|channel| ("_channel".to_string(), channel)))
            .chain(self.edition.as_ref().into_iter().flat_map(|edition| [
                ("_editionTitle".to_string(), json!(edition)),
                ("editionTitle".to_string(), json!(edition)),
            ]))),
            meta: None,
            numbers: super::scan::placed_numbers(self.placed.as_ref()).or(self.kept),
        }
    }

    /// The `kind` its source placed it as, if any.
    pub(super) fn kind(&self) -> Option<&str> {
        self.placed.as_ref()?.get("kind")?.as_str()
    }

    /// An episode its source names a show for but places on no episode of it: no numbers, no TMDB
    /// episode id and no part. On fun (2026-12-17) DMM placed three releases as shows and left some of
    /// their files unnumbered -- The Animals of Farthing Wood's DVD streams (`VTS_01_0.VOB.mpg`),
    /// the 1939 Buck Rogers serial inside the 1979 show's pack, Futurama's Polish season 6 -- and
    /// zurg pushed each as an episode of that show: numbered in file order under it, every one
    /// became a version of a real episode, or an "Episode N" beside them. Nothing says which
    /// episode such a file is, so it is taken as `kind: "unplaced"` is: shown unmatched, apart.
    fn unnumbered_episode(&self) -> bool {
        self.kind() == Some("episode")
            && self.part.is_none()
            && super::scan::placed_numbers(self.placed.as_ref()).is_none()
            && super::scan::placed_episode_guids(self.placed.as_ref()).is_empty()
            && ["imdb", "tmdb", "tvdb"].iter().any(|field| self.ids.get(*field).is_some_and(|id| !string_value(id).is_empty()))
    }

    /// Taken as `kind: "unplaced"`: nothing names it any more.
    fn take_back(&mut self) {
        self.unplaced = true;
        self.placed = None;
        self.ids.clear();
        self.imdb = None;
        self.tmdb = None;
    }

    /// Whether anything names it in `library` (`scan::identified_by`): a placement with ids, or a
    /// TMDB id set by hand.
    fn identifiable(&self, library: &str) -> bool {
        super::scan::identified_by(Some(&self.ids), self.placed.as_ref(), library).is_some()
    }

    /// The held record: what the push said, minus nothing (it has no probe).
    pub(super) fn held(&self, since: i64) -> Value {
        json!({"id": self.id, "path": self.path, "file": self.file, "library": self.library,
               "name": self.name, "release": self.release, "size": self.size, "hash": self.hash,
               "ids": self.ids, "since": since})
    }
}

/// What a push did, as the response reports it.
#[derive(Debug, Default)]
pub(super) struct Counts {
    pub(super) created: usize,
    pub(super) updated: usize,
    pub(super) held: usize,
    pub(super) unchanged: usize,
    pub(super) rejected: Vec<Value>,
    /// Items sent with a `probe` and no `media_info` whose probe rex needs: applied by none of
    /// their fields until the source sends them again with it.
    pub(super) wants: Vec<String>,
    /// The tracks counted `unchanged`, which a change only `playlists` makes moves to `updated`.
    pub(super) unchanged_tracks: Vec<String>,
}

impl Counts {
    fn to_json(&self) -> Map<String, Value> {
        Map::from_iter([
            ("created".to_string(), json!(self.created)),
            ("updated".to_string(), json!(self.updated)),
            ("held".to_string(), json!(self.held)),
            ("unchanged".to_string(), json!(self.unchanged)),
            ("rejected".to_string(), json!(self.rejected)),
        ])
        .into_iter()
        .chain((!self.wants.is_empty()).then(|| ("wants".to_string(), json!(self.wants))))
        .collect()
    }
}

/// How each item is applied, decided under the lock before identification runs.
enum Plan {
    /// A row the source already has (or the old scanner made for this file: `adopt`); moved
    /// as it is to the library its folder now belongs to (`relocate`), or identified again.
    Row { key: String, adopt: bool, reidentify: bool, relocate: bool, refresh_title: bool },
    Hold,
    Show,
    /// A file its source pushed as an extra: a clip of the title its release's other files are.
    Extra(i64),
}

pub(super) fn held_key(source: &str, id: &str) -> String {
    format!("{source}:{id}")
}

/// A peer the source API answers, by its socket address alone (never `X-Forwarded-For` or
/// `Host`): this host, the unclaimed gate's private networks, Tailscale's 100.64/10 and
/// link-local, IPv4-mapped ones included.
pub(super) fn source_peer(peer: std::net::IpAddr) -> bool {
    let peer = peer.to_canonical();
    peer.is_loopback()
        || local_network(peer)
        || ["100.64.0.0/10", "169.254.0.0/16", "fe80::/10"]
            .into_iter()
            .filter_map(network)
            .any(|(net, bits)| in_network(peer, net, bits))
}

pub(super) fn lock(shared: &SharedRuntime) -> std::sync::MutexGuard<'_, Runtime> {
    shared.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `REX_FEED_TOKEN`: what a source must send as `Authorization: Bearer` besides being on a private
/// network. None needed by default. For a host where the peer's address says nothing: behind a
/// reverse proxy or Docker Swarm's ingress every visitor from the internet has a private one.
pub(super) fn feed_token() -> Option<&'static str> {
    static TOKEN: LazyLock<Option<String>> = LazyLock::new(|| {
        std::env::var("REX_FEED_TOKEN").ok().map(|token| token.trim().to_string()).filter(|token| !token.is_empty())
    });
    TOKEN.as_deref()
}

/// Whether `request` carries the feed token, when one is set. Compared whole, so how long the
/// refusal takes says nothing of how much of a guess was right.
pub(super) fn feed_token_given(request: &Request) -> bool {
    let Some(token) = feed_token() else { return true };
    let given = request
        .headers
        .get("authorization")
        .and_then(|value| value.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map_or("", |(_, given)| given.trim());
    given.len() == token.len() && given.bytes().zip(token.bytes()).fold(0, |differ, (a, b)| differ | (a ^ b)) == 0
}

fn listing(listed: Vec<(String, Option<String>, Option<String>, bool)>) -> Value {
    let items: Vec<Value> = listed
        .into_iter()
        .map(|(id, key, file, deleted)| json!({"id": id, "ratingKey": key, "file": file, "deleted": deleted}))
        .collect();
    json!({"size": items.len(), "items": items})
}

fn answer(status: u16, body: Value) -> Response {
    Response::json(status, body)
}

/// `/rex/feed/{source}/{items|snapshot|held|matches}` and `/rex/sources[/{name}]`, outside the Plex
/// gate and open to any peer on a private network: a feed token per source, set by hand on
/// both sides, guarded it before, and the unclaimed gate's check refused sources that name rex
/// by host name (a Docker service) or reach it over Tailscale. This one reads the peer alone.
pub(super) fn handle(shared: &SharedRuntime, request: &Request, path: &str) -> Response {
    // Keep direct callers behind the same boundary as the socket dispatcher.
    if CONNECTION.with(std::cell::Cell::get).is_some_and(|(peer, _)| !source_peer(peer)) {
        return lock(shared).route(request);
    }
    if !feed_token_given(request) {
        warning!("{} {} -- without this rex's REX_FEED_TOKEN", request.method, logged_path(path));
        return answer(401, json!({"error": "this rex wants its REX_FEED_TOKEN as Authorization: Bearer <it>"}));
    }
    if let Some(rest) = path.strip_prefix("/rex/sources") {
        return sources(shared, request, rest.trim_matches('/'));
    }
    let rest = path.trim_start_matches("/rex/feed/").trim_end_matches('/');
    let (name, leaf) = rest.split_once('/').unwrap_or((rest, ""));
    // The source is looked up once this request holds the feed lock: a confirmed delete
    // removes it holding that lock, and a push waiting behind it must get the 404 that makes
    // zurg register again, not apply to a source that is gone.
    let mut sessions = FEED.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(source) = lock(shared).sources.iter().find(|source| source.name == name).cloned() else {
        return answer(404, json!({"error": format!("no such source: PUT /rex/sources/{name} first")}));
    };
    let body = || -> Result<Value, Response> {
        serde_json::from_slice::<Value>(&request.body)
            .ok()
            .filter(Value::is_object)
            .ok_or_else(|| answer(400, json!({"error": "the body must be a JSON object"})))
    };
    let response = match (request.method.as_str(), leaf) {
        ("GET" | "HEAD", "items") => {
            // Its own statement, so the runtime lock is let go before 40,000 entries are built
            // and written: built under it, rex-fun's RD listing held a Plex request 0.6-2 s.
            let listed = lock(shared).feed_listed(&source);
            answer(200, listing(listed))
        }
        ("GET" | "HEAD", "held") => answer(200, lock(shared).feed_held_listing(&source)),
        ("GET" | "HEAD", "matches") => answer(200, lock(shared).feed_matches(&source)),
        // What the library holds, for a source that schedules from it (`extension_library.rs`).
        ("GET" | "HEAD", "library") => lock(shared).library_read(&|_| true, &split_target(&request.target).1),
        ("PUT", "collections") if source.record["curation"] != json!(true) =>
            answer(403, json!({"error": "this source must register with curation: true"})),
        ("PUT", "collections") => match body().and_then(|body| curated_lists(&body).map_err(|error| answer(400, json!({"error": error})))) {
            Ok(lists) => {
                let mut guard = lock(shared);
                let changed = guard.curate(&source.name, &lists);
                let snapshot = guard.flush_state();
                drop(guard);
                write_or_log(snapshot);
                answer(200, json!({"titles": changed}))
            }
            Err(response) => response,
        },
        ("POST", "items") => match body() {
            Ok(body) => match body.get("items").and_then(Value::as_array) {
                Some(items) => answer(200, Value::Object(upsert(shared, &source, items, None, false).to_json())),
                None => answer(400, json!({"error": "expected {\"items\": [...]}"})),
            },
            Err(response) => response,
        },
        ("DELETE", "items") => match body() {
            Ok(body) => match body.get("ids").and_then(Value::as_array) {
                Some(ids) => {
                    let ids: Vec<String> = ids.iter().map(string_value).filter(|id| !id.is_empty()).collect();
                    let removed = remove(shared, &source, &ids, &[]);
                    answer(200, Value::Object(removed))
                }
                None => answer(400, json!({"error": "expected {\"ids\": [...]}"})),
            },
            Err(response) => response,
        },
        ("PUT", "snapshot") => match body() {
            Ok(body) => snapshot(shared, &source, &body, &mut sessions),
            Err(response) => response,
        },
        (_, "items" | "snapshot" | "held" | "matches" | "collections" | "library") => answer(405, json!({"error": "method not allowed"})),
        _ => answer(404, json!({"error": "no such feed endpoint"})),
    };
    drop(sessions);
    response
}

type ExternalIds = Vec<String>;
type CuratedList = (String, Vec<(String, ExternalIds)>);

fn external_ids(values: &Value) -> ExternalIds {
    ["imdb", "tmdb", "tvdb"].into_iter().filter_map(|kind| {
        let id = string_value(values.get(kind)?);
        let number = if kind == "imdb" { id.strip_prefix("tt")? } else { id.as_str() };
        (!number.is_empty() && number.len() <= 16 && number.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| format!("{kind}://{id}"))
    }).collect()
}

fn curated_lists(body: &Value) -> Result<Vec<CuratedList>, String> {
    let lists = body.get("collections").and_then(Value::as_array).ok_or("expected {\"collections\": [...]}")?;
    if lists.len() > 100 { return Err("at most 100 collections per source".into()); }
    let mut names = HashSet::new();
    let mut count = 0;
    lists.iter().map(|list| {
        let name = list.get("title").and_then(Value::as_str).map(str::trim).filter(|title| !title.is_empty() && title.len() <= 180)
            .ok_or("give each collection a title of 1–180 bytes")?;
        if !names.insert(name.to_lowercase()) { return Err(format!("collection {name:?} is listed twice")); }
        let items = list.get("items").and_then(Value::as_array).ok_or("give each collection an items array")?;
        count += items.len();
        if count > 10_000 { return Err("at most 10000 entries per source".into()); }
        let items = items.iter().map(|item| {
            let kind = item.get("kind").and_then(Value::as_str).filter(|kind| matches!(*kind, "movie" | "show"))
                .ok_or("collection items must have kind movie or show")?;
            let ids = external_ids(&item["ids"]);
            if ids.is_empty() { return Err("collection items must have an IMDb, TMDB or TVDB id".into()); }
            Ok((kind.to_string(), ids))
        }).collect::<Result<Vec<_>, String>>()?;
        Ok((name.into(), items))
    }).collect()
}

/// What a person can change on a collection a curation made: its title, its prefs and the fields
/// it is answered with. Kept when it is made (`_curationMade`); an emptied one that still matches
/// is the source's to delete (`drop_emptied_curations`), one that does not was edited.
fn curation_fingerprint(collection: &Collection) -> Value {
    let prefs: BTreeMap<&String, &String> = collection.prefs.iter().collect();
    let fields: BTreeMap<&String, &Value> = collection.extra.iter()
        .filter(|(name, _)| !name.starts_with('_') && !matches!(name.as_str(), "updatedAt" | "addedAt" | "guid"))
        .collect();
    json!({"title": collection.title, "prefs": prefs, "fields": fields})
}

fn row_external_ids(row: &Value) -> ExternalIds {
    let mut ids = external_ids(&row["_ids"]);
    ids.extend(row.get("Guid").and_then(Value::as_array).into_iter().flatten()
        .filter_map(|guid| guid.get("id").and_then(Value::as_str).map(str::to_string)));
    if let Some(identity) = row.get("_identity").and_then(Value::as_str).filter(|id| id.starts_with("tmdb:") || id.starts_with("imdb:")) {
        ids.push(identity.replacen(':', "://", 1));
    }
    ids
}

/// A feed or sources path as the log shows it: a delete's confirmation code is a credential
/// for 300 s, and the log is read by more people than may delete a source.
pub(super) fn logged_path(path: &str) -> String {
    match path.split_once("/confirm/") {
        Some((head, _)) => format!("{head}/confirm/***"),
        None => path.to_string(),
    }
}

/// `GET /rex/sources`, `GET /rex/sources/{name}`, `PUT /rex/sources/{name}`: what a part
/// read streams from. A PUT creates or replaces the source -- zurg sends it again at the
/// start of every push session -- and the next part read uses it; credentials are kept in
/// the state file and never answered. `DELETE /rex/sources/{name}` and its confirmation
/// remove a source and everything it pushed (`ask_delete`, `confirm_delete`).
fn sources(shared: &SharedRuntime, request: &Request, name: &str) -> Response {
    match (request.method.as_str(), name) {
        ("DELETE", _) => match name.split_once("/confirm/") {
            Some((name, code)) => confirm_delete(shared, name, code),
            None => ask_delete(shared, name),
        },
        ("GET" | "HEAD", "") => {
            let listed: Vec<Value> = lock(shared).sources.iter().map(|source| source.public()).collect();
            answer(200, json!({"size": listed.len(), "sources": listed}))
        }
        ("GET" | "HEAD", _) => match lock(shared).sources.iter().find(|source| source.name == name) {
            Some(source) => answer(200, source.public()),
            None => answer(404, json!({"error": "no such source"})),
        },
        ("PUT", _) if !name.is_empty() => {
            let body = serde_json::from_slice::<Value>(&request.body).unwrap_or(Value::Null);
            let source = match Source::register(name, &body) {
                Ok(source) => source,
                Err(error) => return answer(400, json!({"error": error})),
            };
            let mut public = source.public();
            for ignored in &source.ignored {
                let reason = string_value(&ignored["reason"]);
                if first_time(format!("{name} {reason}")) {
                    warning!("SOURCES {name}: {reason}; that entry is ignored");
                }
            }
            if !source.ignored.is_empty() {
                public["ignored"] = json!(source.ignored);
            }
            // Checked on every registration, before the lock: a Docker zurg registered its
            // container address, and every play failed with nothing naming it (2026-11-07). The
            // registration stands, since a source may come up later.
            let url = public["url"].as_str().unwrap_or_default().to_string();
            if let Err(error) = super::upstream::dial(&url, std::time::Duration::from_secs(3)) {
                warning!("SOURCES {name}: cannot reach {url} from this machine ({error}); nothing from it will play");
                public["unreachable"] = json!(error);
            }
            let mut guard = lock(shared);
            for other in guard.sources.iter().filter(|other| other.name != name && source.shares_byte_endpoint(other)) {
                let mut names = [name, other.name.as_str()];
                names.sort_unstable();
                let [a, b] = names;
                if first_time(format!("shared source URL: {a} {b}")) {
                    warning!("SOURCES {a} and {b} share a byte URL. See GET /rex/sources for their registrations. If one was renamed, check which name still pushes before removing the old source. Both names keep their items.");
                }
            }
            let changed = guard.sources.iter().find(|known| known.name == name).map(|known| &known.record) != Some(&source.record);
            let declared = source.clone();
            let uncurated = guard.sources.iter().any(|known| known.name == name && known.record["curation"] == json!(true))
                && source.record["curation"] != json!(true);
            if uncurated {
                // It sends no collections any more (an addon's update without `collections()`), and
                // could not clear them itself: the collections endpoint is a curating source's.
                info!("SOURCES {name} no longer curates: its collection membership is removed");
                guard.curate(name, &[]);
                guard.curated.remove(name);
            }
            if changed {
                info!("SOURCES {name} registered at {}", public["url"].as_str().unwrap_or_default());
                guard.invalidate_source_analysis(name);
                guard.put_source(source);
                guard.dirty = true;
            }
            guard.declare_libraries(&declared);
            let snapshot = guard.flush_state();
            drop(guard);
            write_or_log(snapshot);
            answer(200, public)
        }
        _ => answer(405, json!({"error": "method not allowed"})),
    }
}

/// `DELETE /rex/sources/{name}` deletes nothing: it answers how many items the source has
/// here and the one path that removes them, valid for `DELETE_WINDOW` seconds. A source's
/// whole library goes with one request, and a stray or replayed DELETE must not be that
/// request. A new ask replaces the source's earlier code.
fn ask_delete(shared: &SharedRuntime, name: &str) -> Response {
    let items = {
        let guard = lock(shared);
        if !guard.sources.iter().any(|source| source.name == name) {
            return answer(404, json!({"error": "no such source"}));
        }
        guard.source_items(name).iter().map(|(_, sids, _)| sids.len()).sum::<usize>()
            + guard.feed_held.keys().filter(|key| key.starts_with(&held_key(name, ""))).count()
    };
    let mut bytes = [0_u8; 16];
    if let Err(error) = crate::platform::random_bytes(&mut bytes) {
        return answer(500, json!({"error": format!("no random source: {error}")}));
    }
    let code: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let until = std::time::Instant::now() + std::time::Duration::from_secs(DELETE_WINDOW);
    DELETES.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(name.to_string(), (code.clone(), until));
    info!("SOURCES {name}: delete asked for, {items} item(s); confirm within {DELETE_WINDOW} s");
    answer(200, json!({"confirm": format!("/rex/sources/{name}/confirm/{code}"), "items": items, "expires_in": DELETE_WINDOW}))
}

/// `DELETE /rex/sources/{name}/confirm/{code}`: the code `ask_delete` answered for this
/// source, unexpired and not used before, removes the source and every item it pushed from
/// rex -- never the files at the source. Any other code is a 404 that removes nothing.
fn confirm_delete(shared: &SharedRuntime, name: &str, code: &str) -> Response {
    let confirmed = {
        let mut deletes = DELETES.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (confirmed, spent) = confirms(deletes.get(name), code, std::time::Instant::now());
        if spent {
            deletes.remove(name);
        }
        confirmed
    };
    if !confirmed {
        warning!("SOURCES {name}: a delete confirmation with no matching code removed nothing");
        return answer(404, json!({"error": format!("no delete to confirm with this code: ask again with DELETE /rex/sources/{name}")}));
    }
    // Feed requests apply one at a time; the source's open snapshot ends with it.
    let mut sessions = FEED.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    sessions.remove(name);
    let mut guard = lock(shared);
    guard.invalidate_source_analysis(name);
    let removed = guard.delete_source(name);
    let snapshot = guard.flush_state();
    drop(guard);
    drop(sessions);
    write_or_log(snapshot);
    answer(200, json!({"deleted": true, "removed": removed}))
}

/// Whether `code` confirms a source's pending delete at `now`, and whether that pending
/// delete is spent: by its use (single use) or its expiry. A wrong code spends nothing.
fn confirms(pending: Option<&(String, std::time::Instant)>, code: &str, now: std::time::Instant) -> (bool, bool) {
    match pending {
        None => (false, false),
        Some((_, until)) if now >= *until => (false, true),
        // Compared without an early exit.
        Some((known, _)) => {
            let same = known.len() == code.len() && known.bytes().zip(code.bytes()).fold(0, |diff, (a, b)| diff | (a ^ b)) == 0;
            (same, same)
        }
    }
}

/// `PUT .../snapshot`: upsert the chunk, and on the last one remove what no chunk named.
fn snapshot(shared: &SharedRuntime, source: &Source, body: &Value, sessions: &mut HashMap<String, Session>) -> Response {
    let Some(items) = body.get("items").and_then(Value::as_array) else {
        return answer(400, json!({"error": "expected {\"items\": [...]}"}));
    };
    let session = body.get("session").map(string_value).filter(|id| !id.is_empty() && id != "null");
    let part = body.get("part").and_then(Value::as_u64).unwrap_or(0);
    let complete = session.is_none() || body.get("complete").is_some_and(truthy);
    let force = body.get("force").is_some_and(truthy);
    if let Some(id) = &session {
        let continues = sessions.get(&source.name).is_some_and(|open| open.id == *id && open.next_part == part);
        if part == 0 {
            sessions.insert(source.name.clone(), Session { id: id.clone(), next_part: 0, seen: HashSet::new() });
        } else if !continues {
            return answer(409, json!({"error": "no such snapshot session at this part: start again from part 0",
                                      "session": id, "part": part}));
        }
    }
    let mut seen = HashSet::new();
    let counts = upsert(shared, source, items, Some(&mut seen), false);
    let mut out = counts.to_json();
    let mut session_seen = seen;
    if let Some(id) = &session {
        let open = sessions.get_mut(&source.name).expect("the session was opened above");
        open.seen.extend(session_seen.drain());
        open.next_part = part + 1;
        session_seen = open.seen.clone();
        out.insert("session".to_string(), json!(id));
    }
    out.insert("seen".to_string(), json!(session_seen.len()));
    if !complete {
        return answer(200, Value::Object(out));
    }
    sessions.remove(&source.name);
    let (known, orphans) = {
        let guard = lock(shared);
        (guard.feed_ids(&source.name), guard.unadopted_rows(source))
    };
    let missing: Vec<String> = known.iter().filter(|id| !session_seen.contains(*id)).cloned().collect();
    let (total, gone) = (known.len() + orphans.len(), missing.len() + orphans.len());
    if session_seen.is_empty() {
        // Measured (6b3): an empty library folder trashes nothing; neither does this.
        info!("FEED {} snapshot named nothing: {} item(s) kept", source.name, total);
        out.insert("removed".to_string(), json!({"trashed": 0, "deleted": 0, "released": 0}));
        return answer(200, Value::Object(out));
    }
    if gone * 2 > total && !force {
        warning!(
            "FEED {} snapshot refused: it would remove {gone} of {total} item(s); resend with \"force\": true to accept",
            source.name
        );
        out.insert("error".to_string(), json!("the snapshot would remove more than half of this source's items"));
        out.insert("would_remove".to_string(), json!(gone));
        out.insert("of".to_string(), json!(total));
        return answer(409, Value::Object(out));
    }
    // A row the old scanner made from this source that no item claimed is a file the
    // source no longer has, as a whole-library scan found it.
    let mut removed = remove(shared, source, &missing, &orphans);
    removed.shift_remove("unknown");
    out.insert("removed".to_string(), Value::Object(removed));
    answer(200, Value::Object(out))
}

/// Remove ids: held ones are forgotten, rows go to the trash (or are deleted under
/// `autoEmptyTrash`, or for a source registered `"trash": false`), as a real PMS treats a
/// file that is gone.
fn remove(shared: &SharedRuntime, source: &Source, ids: &[String], keys: &[String]) -> Map<String, Value> {
    let mut guard = lock(shared);
    let rows = guard.feed_rows(&source.name, ids.iter().map(String::as_str));
    let (mut trashed, mut deleted, mut released, mut unknown) = (0, 0, 0, 0);
    let mut sections = BTreeMap::new();
    let mut doomed = Vec::new();
    let mut left = Vec::new();
    let mut seen = HashSet::new();
    for id in ids {
        if !seen.insert(id) {
            continue;
        }
        if guard.release(&held_key(&source.name, id)).is_some() {
            released += 1;
            guard.dirty = true;
            continue;
        }
        match rows.get(id) {
            // One release of a row holding several: that Media goes, the row stays.
            Some(key) if guard.drop_version(key, &source.name, id) => {
                left.push((key.clone(), id.to_string()));
                deleted += 1;
                guard.dirty = true;
            }
            Some(key) => {
                // Deleted for good, its playlists' places go as a release's do; in the trash it keeps them.
                if !source.trash {
                    left.push((key.clone(), id.to_string()));
                }
                doomed.push(key.clone());
            }
            None => unknown += 1,
        }
    }
    guard.withdraw_playlists(&source.name, left);
    doomed.extend(keys.iter().cloned());
    for key in &doomed {
        if guard.catalog.get(key).is_none() {
            continue;
        }
        let section = guard.catalog.get(key).and_then(|row| row.get("librarySectionID")).map(string_value).unwrap_or_default();
        let activity = sections.entry(section.clone()).or_insert_with(|| None);
        if activity.is_none() {
            let title = guard.section_title(&section);
            *activity = Some(guard.scan_started(&section, &title));
        }
        match guard.remove_missing(key, !source.trash) {
            Some(true) => deleted += 1,
            Some(false) => trashed += 1,
            None => {}
        }
    }
    for (section, activity) in sections {
        if let Some(mut activity) = activity {
            guard.scan_finished(&mut activity, &section);
        }
    }
    if trashed + deleted > 0 {
        guard.dirty = true;
    }
    info!("FEED {} removed {} trashed, {} deleted, {} released, {} unknown", source.name, trashed, deleted, released, unknown);
    let snapshot = guard.flush_state();
    drop(guard);
    write_or_log(snapshot);
    Map::from_iter([
        ("trashed".to_string(), json!(trashed)),
        ("deleted".to_string(), json!(deleted)),
        ("released".to_string(), json!(released)),
        ("unknown".to_string(), json!(unknown)),
    ])
}

/// Upsert a batch: classify under the lock, identify off it, apply under it. `retry`
/// identifies every existing row again (`retry_blank`), not only one whose ids changed.
fn upsert(shared: &SharedRuntime, source: &Source, values: &[Value], mut seen: Option<&mut HashSet<String>>, retry: bool) -> Counts {
    let mut counts = Counts::default();
    let mut items = Vec::new();
    for value in values {
        match Item::parse(source, value) {
            Ok(item) => items.push(item),
            Err((id, reason)) => counts.rejected.push(json!({"id": id, "reason": reason})),
        }
    }
    // The last push of an id wins within a batch.
    let mut unique: BTreeMap<String, usize> = BTreeMap::new();
    for (index, item) in items.iter().enumerate() {
        unique.insert(item.id.clone(), index);
    }
    let items: Vec<Item> = unique.into_values().map(|index| items[index].clone()).collect();
    // Applied last, tracks' and films' alike, on the rows the push left.
    let listed: Vec<(String, BTreeMap<String, i64>)> =
        items.iter().filter_map(|item| Some((item.id.clone(), item.playlists.clone()?))).collect();
    // Tracks are placed on their album by `music.rs`; everything else below is film and TV.
    let (tracks, items): (Vec<Item>, Vec<Item>) = items.into_iter().partition(|item| item.kind() == Some("track"));
    if !tracks.is_empty() {
        super::music::upsert_tracks(shared, source, tracks, &mut counts, seen.as_deref_mut(), retry);
    }
    let (photos, items): (Vec<Item>, Vec<Item>) = items.into_iter().partition(|item| item.kind() == Some("photo"));
    if !photos.is_empty() {
        super::photos::upsert_photos(shared, source, photos, &mut counts, seen.as_deref_mut(), retry);
    }

    // -- under the lock: which library, which row, what has to be identified ---------------
    let mut plans: Vec<(Item, Library, Plan)> = Vec::new();
    // Items that left a row of several releases, for the row they are placed on now.
    let mut left: Vec<(String, String)> = Vec::new();
    {
        let mut guard = lock(shared);
        let rows = guard.feed_rows(&source.name, items.iter().map(|item| item.id.as_str()));
        let legacy = guard.legacy_rows_by_file(items.iter().map(|item| item.file.as_str()));
        let named = guard.plex.is_some();
        for directory in items.iter().filter_map(|item| item.path.split_once('/').map(|(directory, _)| directory)) {
            if guard.feed_directories.entry(source.name.clone()).or_default().insert(directory.to_string()) {
                guard.dirty = true;
            }
        }
        let mut batch_files: HashMap<String, String> = HashMap::new();
        for mut item in items {
            // A `kind` the source sent says which it is (`feed_library`); no name guesses.
            // An extra for another source's title goes where that title is (`add_clip_to`): the
            // library its own path picks only stands in, and a rex of show libraries alone has
            // no film library for it to pick.
            let library = guard.feed_library(&item).or_else(|| item.extra_for.as_ref().and_then(|_| guard.first_playable_library()));
            let Some(library) = library else {
                counts.rejected.push(json!({"id": item.id, "reason": format!("no movie or show library holds {}", item.file)}));
                continue;
            };
            if let Some(seen) = seen.as_deref_mut() {
                seen.insert(item.id.clone());
            }
            let mut existing = rows.get(&item.id).map(|key| (key.clone(), false)).or_else(|| {
                legacy.get(&item.file).map(|key| (key.clone(), true))
            });
            // An episode of a show its source numbers nothing for is no episode of it
            // (`unnumbered_episode`): a version it is of an episode row leaves, and it is shown
            // unmatched in its release's file order, as the unplaced are. A film row it reaches
            // stays the film (`test_feed_kind_change.py`), and a person's match keeps its row.
            if library.kind == "show" && item.unnumbered_episode() {
                let episode_or_none = existing.as_ref().is_none_or(|(key, _)| {
                    guard.catalog.get(key).is_some_and(|row| row.get("type").and_then(Value::as_str) == Some("episode") && !guard.matched_by_hand(row))
                });
                if episode_or_none {
                    item.take_back();
                }
            }
            // Sent by its digest alone: applied only where rex needs no probe, else asked for
            // whole. A snapshot sent every file's probe every six hours for rows that already had
            // it: 41,549 items, about 400 MB, all but 2% unchanged (the production server, 2026-10-24).
            if let (None, Some(probe)) = (&item.media_info, &item.probe) {
                // A person's match keeps its row whole: no extra or version leaves it.
                let kept = existing.as_ref().is_some_and(|(key, legacy)| {
                    !legacy && guard.catalog.get(key).is_some_and(|row| {
                        let (same, splits) = probe_kept(row, &source.name, &item, probe, &library.kind);
                        same && (!(splits || guard.version_strays(row, &item, &library) || guard.version_retitled(row, &item, &library.kind))
                            || guard.matched_by_hand(row))
                    })
                });
                if !kept && !retry {
                    counts.wants.push(item.id.clone());
                    continue;
                }
            }
            // A new id whose file another id of this source already reads made no row and was
            // counted nowhere: re-pushing files under new ids looked like a push that did nothing
            // (rex-fun, 2026-10-23). A file is one row's, so the new id is refused, naming the holder.
            if existing.is_none() && !retry {
                let holder = guard.file_holder(&source.name, &item.file).or_else(|| batch_files.get(&item.file).cloned());
                if let Some(holder) = holder.filter(|holder| *holder != item.id) {
                    let holder = if holder.is_empty() { "a row no source pushed".to_string() } else { holder };
                    counts.rejected.push(json!({"id": item.id, "reason": format!("{} is already {holder}'s file", item.file)}));
                    continue;
                }
                batch_files.insert(item.file.clone(), item.id.clone());
            }
            // The source now says a file it pushed as an episode or a film is an extra (zurg
            // 27e589f3 on the production server: TBBT's interviews, InuYasha's clean endings): its row is no
            // title any more and the file becomes a clip, as a first push of it would. A version
            // of a row holding several leaves that row alone; a person's match stays theirs.
            if let (Some(_), Some((key, _)), false) = (item.extra, &existing, retry) {
                let titled = guard.catalog.get(key).is_some_and(|row| {
                    matches!(row.get("type").and_then(Value::as_str), Some("episode" | "movie")) && !guard.matched_by_hand(row)
                });
                if titled {
                    if !guard.drop_version(key, &source.name, &item.id) {
                        guard.purge_row(key);
                    } else {
                        left.push((item.id.clone(), key.clone()));
                    }
                    guard.dirty = true;
                    existing = None;
                }
            }
            // The source now says nothing places a file it placed before (`kind: "unplaced"`):
            // zurg-usenet had sent Second Chance's eleven episodes as the 1996 film, eleven rows of
            // it on the production server (2026-11-01), until DMM turned down the film id it sent.
            // The row is no title any more and the file is shown unmatched, as a first push of it
            // would; a version of a row holding several leaves that row alone, and a person's match
            // stays theirs. One sent by its digest alone is asked for whole, which an unmatched
            // row is made from.
            if let (true, Some((key, _)), false) = (item.unplaced, &existing, retry) {
                let placed = guard.catalog.get(key).is_some_and(|row| {
                    matches!(row.get("type").and_then(Value::as_str), Some("episode" | "movie"))
                        && !guard.matched_by_hand(row)
                        && versions(row)
                            .iter()
                            .any(|(of, sid, index)| *of == source.name && *sid == item.id && version_placed(row, *index).is_some())
                });
                if placed && item.media_info.is_none() {
                    counts.wants.push(item.id.clone());
                    continue;
                }
                if placed {
                    if !guard.drop_version(key, &source.name, &item.id) {
                        guard.purge_row(key);
                    } else {
                        left.push((item.id.clone(), key.clone()));
                    }
                    guard.dirty = true;
                    existing = None;
                }
            }
            // A version of a row of several that its source now places on other numbers than the
            // row's, or as the other kind of title, leaves the row and is placed on its own, as an
            // extra's does above: the row was never re-identified by one of its releases, so
            // SpongeBob's Frys S10 pack, which zurg placed S10E24 as TMDB's S9E15 (production server,
            // 2026-10-23), sat on S10E24 beside three other releases' files for good while its own
            // version stored the new placement (`version_leaves`). So does one whose folder a
            // library of its own now holds while the row's other releases stay (`version_strays`).
            if let (Some((key, _)), false, true) = (&existing, retry, item.media_info.is_some()) {
                let leaves = guard.catalog.get(key).is_some_and(|row| {
                    (version_leaves(row, &source.name, &item, &library.kind)
                        || guard.version_strays(row, &item, &library)
                        || guard.version_retitled(row, &item, &library.kind))
                        && !guard.matched_by_hand(row)
                });
                if leaves && guard.drop_version(key, &source.name, &item.id) {
                    left.push((item.id.clone(), key.clone()));
                    guard.dirty = true;
                    existing = None;
                }
            }
            // A Part its source now numbers otherwise leaves its Media the same way, and the fold
            // places it again: with its new part, as a version, or on a row of its own.
            if let (Some((key, _)), false, true) = (&existing, retry, item.media_info.is_some()) {
                let leaves = guard.catalog.get(key).is_some_and(|row| part_leaves(row, &source.name, &item) && !guard.matched_by_hand(row));
                if leaves && guard.drop_version(key, &source.name, &item.id) {
                    left.push((item.id.clone(), key.clone()));
                    guard.dirty = true;
                    existing = None;
                }
            }
            let plan = match existing {
                Some((key, adopt)) => {
                    let row = guard.catalog.get(&key);
                    let had = row.map(row_ids).unwrap_or_default();
                    // ponytail: a row holding several releases is not re-identified by one of
                    // them; splitting the release back out is Split's job.
                    // An id that named nothing when it came (Plex unreachable, no token) is tried
                    // again on each push. The report keeps the TMDB id its source placed it by
                    // whatever Plex answered, so only a Plex guid says it was named: asking for
                    // both left a sponsor's 7,035 releases pushed before the claim unnamed
                    // through every push (2026-10-24).
                    let unnamed = row
                        .and_then(|row| row.get("_identify"))
                        .is_some_and(|report| report.get("plex").is_none_or(Value::is_null));
                    // A film named by its source's placement under other ids than the push brings: a
                    // push once wrote the new ids on the row while the title stayed the old answer's,
                    // and every push after compared the new ids with themselves. fun's GJ.Y "Sibling's
                    // Bond Arc", placed as Sibling's Bond (tt14888860), stayed titled Mt. Natagumo Arc
                    // (tt14888874), as Heroes Rising stayed Two Heroes (2026-12-19).
                    let named_otherwise = row.is_some_and(|row| {
                        row.get("type").and_then(Value::as_str) == Some("movie")
                            && row.get("_identify").is_some_and(|report| {
                                report.get("source").and_then(Value::as_str) == Some("placed")
                                    && [("imdb", &item.imdb), ("tmdb", &item.tmdb)].into_iter().any(|(field, id)| {
                                        id.as_ref().is_some_and(|id| {
                                            report.get(field).filter(|named| !named.is_null()).is_some_and(|named| string_value(named) != *id)
                                        })
                                    })
                            })
                    });
                    // A file whose library changed is placed again in the one it belongs to now.
                    let moved = row.is_some_and(|row| {
                        row.get("librarySectionID").map(string_value).as_deref() != Some(library.key.as_str())
                    });
                    // Placed somewhere else than before, it is placed again, providers or none. A
                    // push with no placement leaves it where the last one put it (absent is
                    // unknown), unless a TMDB id set by hand names it again. On a show its source
                    // names itself that the row is not under is somewhere else too, whatever its
                    // numbers: it moves there, and the show it leaves keeps its title.
                    let elsewhere = row.is_some_and(|row| on_another_show(row, &source.name, &item, &library.kind));
                    // Placed by a TMDB episode id that is not the row's own: the row sits on another episode
                    // of Plex's than the one its source placed it on, and a push of the same placement
                    // changed nothing (`elsewhere_than_placed`).
                    let misplaced = row.is_some_and(|row| elsewhere_than_placed(row, &item));
                    let replaced = elsewhere
                        || misplaced
                        || item.placed.is_some() && row.is_some_and(|row| version_placed(row, 0) != item.placed.as_ref());
                    let by_hand = row.is_some_and(|row| guard.matched_by_hand(row));
                    let several = row.is_some_and(|row| versions(row).len() > 1);
                    let refresh_title = !by_hand && !elsewhere && row.is_some_and(|row| {
                        let title = row.get("grandparentRatingKey").map(string_value)
                            .and_then(|key| guard.catalog.get(&key)).unwrap_or(row);
                        !several && (version_release(row, 0) != Some(item.name.as_str())
                            || row.get("_release").and_then(Value::as_str) != Some(item.name.as_str()))
                            || item.identifiable(&library.kind)
                                && title.get("guid").and_then(Value::as_str).is_some_and(|guid| guid.starts_with("plex://"))
                                && title.get("_titleGuid") != title.get("guid")
                    });
                    // A row of the type its new library takes moves there as it is, on its key,
                    // with what a person did to it and to its show (`relocate`): one a person
                    // matched by hand, one holding several releases, or one whose source placed
                    // it where it was. Re-identifying it lost a hand match, kept a row of two
                    // releases where it was, and dropped its show's edits with the show.
                    let fits = row.is_some_and(|row| {
                        matches!((row.get("type").and_then(Value::as_str), library.kind.as_str()), (Some("movie"), "movie") | (Some("episode"), "show"))
                    });
                    let relocate = moved && fits && (by_hand || several || !replaced) && row.is_some_and(|row| guard.releases_agree(row, &item, &library));
                    // What a person matched is theirs: no push and no retry identifies it again.
                    // A clip is its parent's: no library, so never "moved", and no title of its own.
                    let reidentify = !relocate
                        && !row.is_some_and(|row| by_hand || row.get("type").and_then(Value::as_str) == Some("clip"))
                        && (!several
                            || row.is_some_and(|row| unmatched_alike(row) && version_placed(row, 0) == item.placed.as_ref())
                            || misplaced)
                        && (moved
                            || replaced
                            // Placed, but Plex's agent had no row for its numbers when it came
                            // (its season was read to 50 rows, Animaniacs' S1E109): asked again on
                            // each push, which changes nothing while the answer is the same.
                            || super::scan::placed_numbers(item.placed.as_ref()).is_some()
                                && item.identifiable(&library.kind)
                                && row.and_then(|row| row.get("guid")).and_then(Value::as_str).is_some_and(|guid| guid.starts_with("local://"))
                            || named
                                && item.identifiable(&library.kind)
                                && (retry
                                    // Every id the push brings, not its IMDb id alone: zurg pushes an id
                                    // set by hand at once as the IMDb id alone, and DMM's placement of it
                                    // (IMDb and TMDB) minutes later. Compared by the IMDb id, the second
                                    // matched the first and was never asked about, so a film whose first
                                    // push named nothing kept its old title for good (fun's Baws End of
                                    // Evangelion, still The Dark Horse, 2026-12-17).
                                    || (item.imdb.is_some() || item.tmdb.is_some())
                                        && (unnamed
                                            || named_otherwise
                                            || [("imdb", &item.imdb), ("tmdb", &item.tmdb)].into_iter().any(|(field, id)| {
                                                id.as_ref().is_some_and(|id| had.get(field).map(string_value).as_deref() != Some(id.as_str()))
                                            }))));
                    // Nothing numbered it: it keeps the numbers it has, and is identified on them
                    // (a row is renumbered by its source alone).
                    if super::scan::placed_numbers(item.placed.as_ref()).is_none() {
                        item.kept = row.filter(|row| row.get("type").and_then(Field::as_str) == Some("episode")).and_then(|row| {
                            Some((row.get("parentIndex")?.as_i64()?, row.get("index")?.as_i64()?))
                        });
                    }
                    Plan::Row { key, adopt, reidentify, relocate, refresh_title }
                }
                // A retry names rows that are here; it never makes or holds one.
                None if retry => continue,
                None if item.media_info.is_some() => match item.extra {
                    Some(extra_type) => Plan::Extra(extra_type),
                    None => Plan::Show,
                },
                None => Plan::Hold,
            };
            plans.push((item, library, plan));
        }
        number_unplaced(&guard, &mut plans);
    }

    // -- off the lock: identification, once per release ---------------------------------
    // Files nothing places (`unplaced`, or `unnumbered_episode`) are named apart from their release's
    // placed ones: named together, the release took its first file's answer, and One Pace's Specials,
    // three unnumbered files beside Whole Cake Island 01 placed on Netflix Stand Up Specials' S1E1,
    // left that episode unmatched with them.
    let mut groups: BTreeMap<(String, String, bool), Vec<usize>> = BTreeMap::new();
    for (index, (item, library, plan)) in plans.iter().enumerate() {
        if matches!(plan, Plan::Show | Plan::Row { reidentify: true, .. } | Plan::Row { refresh_title: true, .. }) {
            groups.entry((library.key.clone(), item.release.clone(), item.unplaced)).or_default().push(index);
        }
    }
    let mut arrivals: HashMap<usize, Arrival> = HashMap::new();
    for indices in groups.values() {
        let library = &plans[indices[0]].1;
        let mut release: Vec<Arrival> = indices.iter().map(|index| plans[*index].0.arrival(&source.name)).collect();
        name_release(library, &mut release);
        for (index, arrival) in indices.iter().zip(release) {
            arrivals.insert(*index, arrival);
        }
    }

    // -- under the lock: apply -----------------------------------------------------------
    let mut guard = lock(shared);
    let stamp = now();
    let mut new_rows: BTreeMap<String, Vec<Arrival>> = BTreeMap::new();
    let mut libraries: HashMap<String, Library> = HashMap::new();
    let mut probed = Vec::new();
    let mut filled = 0;
    let mut touched = HashSet::new();
    // Each re-identified row's new identity: a show all of whose episodes move to the
    // same one is re-identified in place, keeping its key and its seasons'.
    let moving: HashMap<String, String> = plans
        .iter()
        .enumerate()
        .filter_map(|(index, (_, _, plan))| match plan {
            Plan::Row { key, reidentify: true, .. } => {
                let meta = arrivals.get(&index)?.meta.as_ref()?;
                Some((key.clone(), meta.get("_identity").map(string_value)?))
            }
            _ => None,
        })
        .collect();
    let mut placed = 0;
    let mut extras = Vec::new();
    let sidecars: Vec<(String, Vec<SourceSubtitle>)> =
        plans.iter().filter_map(|(item, _, _)| Some((item.id.clone(), item.subtitles.clone()?))).collect();
    let collected: Vec<(String, Vec<String>)> =
        plans.iter().filter_map(|(item, _, _)| Some((item.id.clone(), item.collections.clone()?))).collect();
    let mut unchanged: HashSet<String> = counts.unchanged_tracks.drain(..).collect();
    for (index, (item, library, plan)) in plans.into_iter().enumerate() {
        let held = held_key(&source.name, &item.id);
        match plan {
            Plan::Extra(extra_type) => {
                guard.release(&held);
                extras.push((item, library, extra_type));
            }
            Plan::Hold => {
                let since = guard.feed_held.get(&held).and_then(|old| old.get("since")).and_then(Value::as_i64).unwrap_or(stamp);
                let record = item.held(since);
                if guard.feed_held.get(&held) != Some(&record) {
                    if !guard.feed_held.contains_key(&held) {
                        info!("FEED {} held {}: no media_info yet", source.name, item.id);
                    }
                    guard.hold(held, record);
                    guard.dirty = true;
                }
                counts.held += 1;
            }
            Plan::Show => {
                guard.release(&held);
                let Some(arrival) = arrivals.remove(&index) else {
                    continue;
                };
                new_rows.entry(library.key.clone()).or_default().push(arrival);
                libraries.entry(library.key.clone()).or_insert(library);
            }
            Plan::Row { key, adopt, reidentify, relocate, refresh_title } => {
                guard.release(&held);
                if guard.catalog.get(&key).is_none() {
                    counts.unchanged += 1;
                    continue;
                }
                let (key, edition_changed) = guard.feed_edition_key(&key, &source.name, &item);
                let mut changed = edition_changed;
                if refresh_title {
                    if let Some(arrival) = arrivals.get(&index) {
                        changed |= guard.refresh_source_title(&key, &item, arrival);
                    }
                }
                changed |= guard.feed_update_row(&key, &source.name, &item, adopt, &mut probed);
                // Before the row can take in another release, or go into another row, by what
                // follows.
                filled += guard.fill_probes(std::mem::take(&mut probed));
                if relocate {
                    changed |= guard.relocate(&library, &key);
                }
                if reidentify {
                    if let Some(arrival) = arrivals.remove(&index) {
                        changed |= guard.reidentify(&library, &key, arrival, &moving);
                        // Placing a row again costs tens of milliseconds, and every request
                        // waits on this lock: the retry's first pass over the production rex's rows held
                        // it 2.5 minutes for 2,154 rows (the test host, 2026-10-13). Requests get
                        // through every few rows.
                        placed += 1;
                        if placed % 8 == 0 {
                            drop(guard);
                            thread::sleep(std::time::Duration::from_millis(5));
                            guard = lock(shared);
                        }
                    }
                    if guard.plex.is_some() {
                        if let Some(row) = guard.catalog.get_mut(&key).and_then(Value::as_object_mut) {
                            row.insert("_ids".to_string(), Value::Object(item.ids.clone()));
                        }
                    }
                }
                // The placement it now sits on, also where it already sat there and nothing moved:
                // without it every push placed it again and no pass knew it placed. A row kept
                // where a person matched it records it too: a Fix Match of its show reads the TMDB
                // episode id its source sent (`identify_show_children`), which Ben 10: Omniverse's
                // rows under a matched show never kept.
                if let (Some(placed), Some(row)) = (&item.placed, guard.catalog.get_mut(&key).and_then(Value::as_object_mut)) {
                    if row.get("_placed") != Some(placed) {
                        row.insert("_placed".to_string(), placed.clone());
                        changed = true;
                    }
                }
                if changed {
                    counts.updated += 1;
                    guard.dirty = true;
                    touched.insert(key.clone());
                } else {
                    counts.unchanged += 1;
                    unchanged.insert(item.id.clone());
                }
            }
        }
    }
    let mut created = Vec::new();
    let mut folded_new = HashSet::new();
    for (section, arrivals) in new_rows {
        let Some(library) = libraries.remove(&section) else {
            continue;
        };
        let mut activity = guard.scan_started(&section, &library.title);
        let last = arrivals.last().map(|arrival| arrival.release.clone()).unwrap_or_default();
        guard.scan_progress(&mut activity, &section, &last, 99);
        // Measured (4a): a folder scan announces its new rows after the step at 99.
        let keys = guard.place_arrivals(&library, arrivals);
        // A new release of a title already here becomes another version of it before any
        // client hears of it. Announced and then folded, it reached Plex for Mac as a row
        // created and deleted, which it kept drawing in Recently Added with the trash icon
        // (the production server, 2026-10-13: three releases of The Darjeeling Limited). A real PMS
        // adds the file to the item it already has.
        let new: HashSet<String> = keys.iter().cloned().collect();
        let absorbed = guard.fold_versions(Some(&new), &new);
        let keys: Vec<String> = keys.into_iter().filter(|key| !absorbed.contains_key(key)).collect();
        for key in &keys {
            guard.push_created_frames(key);
        }
        folded_new.extend(absorbed.into_keys());
        activity.insert("subtitle".to_string(), json!(last));
        guard.scan_finished(&mut activity, &section);
        created.extend(keys);
    }
    // After the new rows: a release's extras arrive with its feature, in one push or a snapshot.
    for (item, library, extra_type) in extras {
        let arrival = item.arrival(&source.name);
        let added = if let Some((kind, ids)) = &item.extra_for {
            let Some(parent) = guard.extra_parent(kind, ids) else {
                // Its title is not here yet: held, and attached when it arrives
                // (`attach_waiting_extras`), not dropped as if nothing had changed.
                let held = held_key(&source.name, &item.id);
                let since = guard.feed_held.get(&held).and_then(|old| old.get("since")).and_then(Value::as_i64).unwrap_or_else(now);
                let mut record = item.held(since);
                record["waiting"] = json!("extra_for");
                record["_item"] = item.raw.clone().unwrap_or(Value::Null);
                if guard.feed_held.get(&held) != Some(&record) {
                    info!("FEED {} held {}: its title ({kind} {}) is not in the library", source.name, item.id, ids.join(", "));
                    guard.hold(held, record);
                    guard.dirty = true;
                }
                counts.held += 1;
                continue;
            };
            guard.add_clip_to(&library, &arrival, extra_type, &parent,
                item.display.as_ref().and_then(|display| display.get("title")).and_then(Value::as_str))
        } else {
            guard.add_clip(&library, &arrival, extra_type)
        };
        match added {
            Some(key) => {
                counts.created += 1;
                touched.insert(key);
            }
            None => counts.unchanged += 1,
        }
    }
    touched.extend(created.iter().cloned());
    let mut folded: HashSet<String> = guard.fold_versions(Some(&touched), &HashSet::new()).into_keys().collect();
    folded.extend(folded_new);
    created.retain(|key| !folded.contains(key));
    counts.created += created
        .iter()
        .filter(|key| {
            guard.catalog.get(key).and_then(|row| row.get("type")).and_then(Value::as_str).is_some_and(|kind| kind == "movie" || kind == "episode")
        })
        .count();
    counts.updated += folded.len();
    for key in &created {
        guard.created_metadata_frames(key);
    }
    if !created.is_empty() || filled > 0 || !folded.is_empty() {
        guard.touch_gdm();
        guard.dirty = true;
    }
    // Last, on the rows as this push left them: a new release folded into a title is a Part of
    // that row by now, and a probe filled in has its streams.
    let (mut guard, resubtitled) = put_subtitles(shared, guard, source, &sidecars);
    let rows = guard.feed_rows(&source.name, collected.iter().map(|(id, _)| id.as_str()));
    let mut regrouped = HashSet::new();
    for (id, names) in &collected {
        if rows.get(id).is_some_and(|key| guard.put_collections(key, names)) {
            regrouped.insert(id.clone());
        }
    }
    let rows = guard.feed_rows(&source.name, listed.iter().map(|(id, _)| id.as_str()).chain(left.iter().map(|(id, _)| id.as_str())));
    let mut gone = Vec::new();
    for (id, from) in left {
        match rows.get(&id) {
            Some(to) => guard.move_playlists(&source.name, &id, &from, to),
            None => gone.push((from, id)),
        }
    }
    guard.withdraw_playlists(&source.name, gone);
    let listed: Vec<(String, String, BTreeMap<String, i64>)> =
        listed.into_iter().filter_map(|(id, wanted)| Some((rows.get(&id)?.clone(), id, wanted))).collect();
    regrouped.extend(guard.put_playlists(&source.name, &listed));
    if !regrouped.is_empty() {
        guard.dirty = true;
    }
    let moved = resubtitled.union(&regrouped).filter(|id| unchanged.contains(*id)).count();
    counts.unchanged -= moved;
    counts.updated += moved;
    // The production server's Usenet snapshot rejected 579 items on 2026-10-17 and said why for none.
    for rejected in &counts.rejected {
        info!("FEED {} rejected {}: {}", source.name, string_value(&rejected["id"]), string_value(&rejected["reason"]));
    }
    info!(
        "FEED {} upsert: {} created, {} updated, {} held, {} unchanged, {} rejected",
        source.name,
        counts.created,
        counts.updated,
        counts.held,
        counts.unchanged,
        counts.rejected.len()
    );
    // Titles new here, or changed, join the collections curated lists name them in, and take the
    // extras held for them, now rather than at those sources' next sync.
    guard.curate_arrivals(&touched);
    let waiting = guard.waiting_extras(&touched);
    let snapshot = guard.flush_state();
    drop(guard);
    write_or_log(snapshot);
    attach_waiting_extras(shared, waiting);
    if !touched.is_empty() {
        super::analysis::schedule_for_sources(shared, &touched.into_iter().collect::<Vec<_>>());
    }
    counts
}

/// The held extras `waiting_extras` found a title for, pushed again by the source that sent them.
fn attach_waiting_extras(shared: &SharedRuntime, waiting: Vec<(Source, Value)>) {
    let mut by_source: BTreeMap<String, (Source, Vec<Value>)> = BTreeMap::new();
    for (source, item) in waiting {
        by_source.entry(source.name.clone()).or_insert_with(|| (source, Vec::new())).1.push(item);
    }
    for (_, (source, items)) in by_source {
        upsert(shared, &source, &items, None, false);
    }
}

/// Each item's sidecar subtitles on its own Part. Which texts a push needs is read under the
/// lock, they are fetched off it, from the source as a Part's bytes are, and the streams are
/// written under it again: a feed listing built under the lock held every Plex client 26 s
/// (2026-10-19). A text is fetched for a path new to the Part or a `size` that changed; a
/// failed fetch keeps the stream the Part had, and a new one is absent until a later push.
/// Answers the ids whose subtitles changed.
fn put_subtitles<'a>(
    shared: &'a SharedRuntime,
    mut guard: std::sync::MutexGuard<'a, Runtime>,
    source: &Source,
    wanted: &[(String, Vec<SourceSubtitle>)],
) -> (std::sync::MutexGuard<'a, Runtime>, HashSet<String>) {
    // A snapshot pushes every item again: one whose Part already shows its list is passed over
    // here, so an unchanged push costs one read of each Part.
    let (mut fetch, mut pending) = (Vec::new(), Vec::new());
    let rows = guard.feed_rows(&source.name, wanted.iter().map(|(id, _)| id.as_str()));
    for (id, subtitles) in wanted {
        let Some(streams) = rows.get(id).and_then(|key| guard.item_streams(key, &source.name, id)) else { continue };
        let ours: Vec<&Value> = streams.iter().filter(|stream| stream.get("_sourceSubtitle").is_some()).collect();
        if ours.len() == subtitles.len() && subtitles.iter().all(|subtitle| ours.iter().any(|stream| subtitle.shown_by(stream))) {
            continue;
        }
        fetch.extend(subtitles.iter().filter(|subtitle| !ours.iter().any(|stream| subtitle.kept_by(stream))).map(|subtitle| (id, subtitle)));
        pending.push((id, subtitles));
    }
    let mut texts: HashMap<(&str, &str), String> = HashMap::new();
    if !fetch.is_empty() {
        drop(guard);
        for (id, subtitle) in fetch {
            match subtitle_text(source, &subtitle.path) {
                Ok(text) => {
                    texts.insert((id.as_str(), subtitle.path.as_str()), text);
                }
                Err(reason) => say(&source.name, id, &format!("subtitle {} not read: {reason}", subtitle.path)),
            }
        }
        guard = lock(shared);
    }
    let rows = guard.feed_rows(&source.name, pending.iter().map(|(id, _)| id.as_str()));
    let mut changed = HashSet::new();
    for (id, subtitles) in pending {
        if rows.get(id).is_some_and(|key| guard.write_subtitles(key, &source.name, id, subtitles, &texts)) {
            changed.insert(id.clone());
        }
    }
    if !changed.is_empty() {
        guard.dirty = true;
    }
    (guard, changed)
}

/// A sidecar's text, read as a Part's bytes are (`Source::open`: its login, its redirects).
pub(super) fn subtitle_text(source: &Source, path: &str) -> Result<String, String> {
    let mut response = source.open(path, &[])?;
    if !(200..300).contains(&response.status) {
        return Err(format!("the source answered {}", response.status));
    }
    let raw = response.read_body(SUBTITLE_TEXT_CAP)?;
    Ok(super::subtitles::decode_text(&raw).0)
}

impl SourceSubtitle {
    /// Whether `stream` already holds this file's text: the same path, and the same size when
    /// the source sends one.
    fn kept_by(&self, stream: &Value) -> bool {
        stream.get("_sourceSubtitle").and_then(Value::as_str) == Some(self.path.as_str())
            && (self.size.is_none() || stream.get("_sourceSize").and_then(Value::as_u64) == self.size)
    }

    /// Whether `stream` is this entry as it stands: its text kept and every field it sets the
    /// same, none it no longer sets left over.
    fn shown_by(&self, stream: &Value) -> bool {
        // With the text it keeps: a VobSub's language is its `.idx`'s.
        let fresh = self.stream(0, stream.get("_content").and_then(Value::as_str).map(str::to_string));
        self.kept_by(stream)
            && fresh.iter().all(|(field, value)| matches!(field.as_str(), "id" | "key") || stream.get(field) == Some(value))
            && SUBTITLE_FIELDS.iter().all(|field| fresh.contains_key(*field) || stream.get(*field).is_none())
    }

    /// Its Stream, in the order a real PMS answers an on-disk sidecar (the 1.42.2 reference's
    /// `Subclip (2024).fr.srt`, `fixtures/transcode/subtitles_s1422.json`, and a real 1.43
    /// library's `.en.srt` in `fixtures/decisions/rows.json`): a `/library/streams/{id}` key and
    /// the codec as its `format`, which titles it `English (SRT External)`, and no title. The
    /// forced and hearing-impaired flags sit where a real PMS puts them on an embedded track; no
    /// sidecar carrying one was measured. `_content` serves it as an upload's is served; `None`
    /// leaves the text a kept stream has.
    fn stream(&self, id: i64, text: Option<String>) -> Map<String, Value> {
        let mut fields = Map::from_iter([
            ("id".to_string(), json!(id)),
            ("key".to_string(), json!(format!("/library/streams/{id}"))),
            ("streamType".to_string(), json!(3)),
            ("canAutoSync".to_string(), json!(false)),
        ]);
        if self.forced {
            fields.insert("forced".to_string(), json!(true));
        }
        fields.insert("codec".to_string(), json!(self.format));
        // A VobSub is the language its `.idx` names, whatever the source read off its name: a real
        // PMS lists `Movie.en.forced.idx` holding `id: de` as Deutsch Forced, and an `.idx` of four
        // languages as one stream of its LAST (McBain's da, fi, no, sv: Svenska; plexscratch42's
        // 1.42.2, 2026-11-04, `fixtures/subtitles/vobsub_s1422.json`).
        let language = text.as_deref().filter(|_| self.sub.is_some()).and_then(idx_language);
        fields.extend(language.as_deref().or(self.language.as_deref()).map(mediainfo::code_language).unwrap_or_default());
        if self.hearing_impaired {
            fields.insert("hearingImpaired".to_string(), json!(true));
        }
        fields.insert("format".to_string(), json!(self.format));
        mediainfo::stream_titles(&mut fields, None, None);
        if let Some(text) = text {
            fields.insert("_content".to_string(), json!(text));
        }
        fields.insert("_sourceSubtitle".to_string(), json!(self.path));
        if let Some(size) = self.size {
            fields.insert("_sourceSize".to_string(), json!(size));
        }
        if let Some((sub, size)) = &self.sub {
            fields.insert("_sourceSub".to_string(), json!(sub));
            if let Some(size) = size {
                fields.insert("_sourceSubSize".to_string(), json!(size));
            }
        }
        fields
    }
}

/// The language a VobSub `.idx` names last (`id: de, index: 0`): the one a real PMS lists it as.
fn idx_language(idx: &str) -> Option<String> {
    idx.lines()
        .filter_map(|line| line.trim().strip_prefix("id:")?.split(',').next().map(str::trim).filter(|code| !code.is_empty() && *code != "--").map(str::to_string))
        .last()
}

/// Seasons left as they were made from an unidentified first episode -- the local agent's
/// guid, or no poster -- under a show Plex names (the production server, 2026-10-12: Black
/// Mirror's Season 6 on `local://` with the blank tile, its show re-identified in place the
/// day before). Run once at start: each is built again as a leaf of its show's identity
/// builds it, from Plex's row for the season (cached when its episodes were identified), and
/// refreshed with that (`refresh_season`). Answers how many changed.
pub(super) fn repair_seasons(shared: &SharedRuntime) -> usize {
    let present = |value: &&Value| !value.is_null() && value.as_str() != Some("");
    // -- under the lock: which seasons, and what names them ---------------------------------
    let (wanted, plex) = {
        let guard = lock(shared);
        let Some(plex) = guard.plex.clone() else {
            return 0;
        };
        let wanted: Vec<(String, Value, i64, String, Map<String, Value>, String)> = guard
            .catalog
            .hot()
            .lazy()
            .filter(|row| {
                row.get("type").and_then(Field::as_str) == Some("season")
                    && row.get("_scanned").is_some_and(truthy)
                    && (row.get("guid").and_then(Field::as_str).is_none_or(|guid| guid.is_empty() || guid.starts_with("local://"))
                        || row.get("_poster_url").filter(|value| !value.is_null() && value.as_str() != Some("")).is_none())
            })
            .filter_map(|season| {
                let key = key_of(&season)?;
                let index = season.get("index").and_then(Field::as_i64)?;
                // Shows and episodes read and let go of (`Lazy::with_body`): this runs at a claimed
                // start, outside any request, and a season none of whose episodes Plex named reads them all.
                let show = guard.catalog.lazy_get(&season.get("parentRatingKey").map(string_value)?)?;
                let (identity, artwork) = show.with_body(|show| {
                    // A show an id names: `title:` ones are the retired name search's, left as they are.
                    let identity = show.get("_identity").filter(present).filter(|id| !string_value(id).starts_with("title:"))?.clone();
                    let artwork: Map<String, Value> = [("_show_poster", "_poster_url"), ("_show_art", "_art_url")]
                        .into_iter()
                        .filter_map(|(hint, field)| Some((hint.to_string(), show.get(field).filter(present)?.clone())))
                        .collect();
                    Some((identity, artwork))
                })?;
                // Plex's guid for the show, as the episodes' identification named it.
                let named = guard.catalog.lazy_by(crate::catalog::By::Parent, &key).into_iter().find_map(|episode| {
                    episode.with_body(|episode| {
                        episode.pointer("/_identify/plex").and_then(Value::as_str).filter(|guid| guid.starts_with("plex://show/")).map(str::to_string)
                    })
                })?;
                let language = guard.section_language(&season.get("librarySectionID").map(string_value).unwrap_or_default());
                Some((key, identity, index, named, artwork, language))
            })
            .collect();
        (wanted, plex)
    };
    if wanted.is_empty() {
        return 0;
    }
    // -- off the lock: the season each one's identity builds --------------------------------
    let mut children: HashMap<(String, String), HashMap<String, Value>> = HashMap::new();
    let built: Vec<(String, Value)> = wanted
        .into_iter()
        .filter_map(|(key, identity, index, show, artwork, language)| {
            let mut leaf = artwork;
            for (field, value) in [("_kind", json!("tv")), ("_tmdb_id", identity), ("_season", json!(index)), ("_episode", json!(0))] {
                leaf.insert(field.to_string(), value);
            }
            let seasons = children
                .entry((show.clone(), language.clone()))
                .or_insert_with(|| crate::identify::plex_children_rows(&plex.in_language(&language), &show));
            if let Some(season) = seasons.get(&index.to_string()) {
                crate::metadata::season_hints(&mut leaf, season);
            }
            let season = crate::hierarchy::build(vec![Value::Object(leaf)])
                .into_iter()
                .find(|row| row.get("type").and_then(Value::as_str) == Some("season"))?;
            Some((key, season))
        })
        .collect();
    // -- under the lock: apply -------------------------------------------------------------
    let mut guard = lock(shared);
    let refreshed = built.iter().filter(|(key, season)| guard.refresh_season(key, season)).count();
    if refreshed > 0 {
        info!("FEED refreshed {refreshed} season(s) their show's identity names");
        let snapshot = guard.flush_state();
        drop(guard);
        write_or_log(snapshot);
    }
    refreshed
}

/// The rows `describe_again` takes the lock for at once at a start. On that copy, on a two-core
/// test host under a load of 5 to 15, 50 held it 30 ms choosing and 53 ms applying at the median
/// (65 and 150 ms at the 90th percentile), the pass as long as before (244 s against 258 s).
pub(super) const DESCRIBE_BATCH: usize = 50;

/// Rows described before rex kept all of what Plex's agent says of a title (`metadata::agent_fields`:
/// no `_described`), given it from the answers that described them, as `plex_cache.db` keeps them
/// (`plexmeta::Kept`, asked nothing): the production rex held 232 shows with theme music and 2,531
/// films with a clear logo, and served none, and six of each one's people (2026-11-04). A film or
/// show by the ids its source placed it with, checked against the guid it has; an episode by its
/// own guid among its season's episodes. What a person picked, uploaded or locked stays, and a
/// row matched by hand takes only its ratings, a film or show asking Plex's agent by its own ids
/// (no answer was kept for a title picked from a search), and is marked only once given them.
/// Every other row is marked once, given anything or not, in
/// batches of `batch` with the lock let go between them, each batch going on from the row the last
/// one stopped at: on a copy of the production rex (40,019 rows to describe) batches of 500 each
/// started again from the first row and held the lock 0.5 s choosing and 0.65 s applying at the
/// median (0.9 s and 1.7 s at the 90th percentile), so for four minutes after a start one Plex
/// request in ten waited half a second and some up to six (2026-11-04). Finding nothing from where it stood, it goes round once more from the first row,
/// for rows that moved. Answers how many rows were given some.
pub(super) fn describe_again(shared: &SharedRuntime, batch: usize) -> usize {
    let named = |row: &crate::catalog::RowRef<'_>| {
        let kind = row.get("type").and_then(Field::as_str).unwrap_or_default();
        matches!(kind, "movie" | "show" | "episode")
            && row.get("_scanned").is_some_and(truthy)
            && row.get("_described").and_then(Field::as_i64) != Some(crate::metadata::DESCRIBED)
            && row.get("guid").and_then(Field::as_str).is_some_and(|guid| guid.starts_with(&format!("plex://{kind}/")))
    };
    // Counted off the hot fields alone: a start with nothing to describe says nothing.
    let total = { let guard = lock(shared); if guard.plex.is_some() { guard.catalog.hot().lazy().filter(named).count() } else { 0 } };
    if total == 0 {
        return 0;
    }
    let adds = crate::metadata::DESCRIBED_ADDS;
    let what = adds.split(' ').next().unwrap_or(adds);
    info!("FEED updating {adds} of {total} item(s) from cached Plex metadata, in the background");
    let started = std::time::Instant::now();
    let (mut given, mut seen, mut waiting) = (0, 0, 0);
    let (mut from, mut wrapped) = (0, false);
    // The round again from the first row is for rows that moved, not for a hand match left unmarked.
    let mut done: HashSet<String> = HashSet::new();
    loop {
        // -- under the lock: which rows, by their hot fields; what names each, off its body --
        let (wanted, plex, reached) = {
            let guard = lock(shared);
            let Some(plex) = guard.plex.clone() else {
                return given;
            };
            let mut reached = from;
            let wanted: Vec<(String, Value, Value)> = guard
                .catalog
                .hot()
                .lazy()
                .skip(from)
                .filter(named)
                .filter(|row| key_of(row).is_none_or(|key| !done.contains(&key)))
                .take(batch)
                .inspect(|row| reached = row.hot.position + 1)
                .filter_map(|row| {
                    let key = key_of(&row)?;
                    let kind = row.get("type").and_then(Field::as_str)?.to_string();
                    // A show is named by its episodes' ids: those of its first episode.
                    let leaf = match kind.as_str() {
                        "show" => guard.leaves_refs(&key).into_iter().next(),
                        _ => guard.catalog.lazy_get(&key),
                    };
                    let names = leaf.map(|leaf| leaf.with_body(|body| json!({"ids": row_ids(body), "placed": version_placed(body, 0)})));
                    let row = row.with_body(|body| json!({"kind": kind, "guid": body.get("guid"), "parentGuid": body.get("parentGuid"),
                                                           "matched": body.get("_matched").is_some_and(truthy), "Guid": body.get("Guid")}));
                    Some((key, row, names.unwrap_or(Value::Null)))
                })
                .collect();
            (wanted, plex, reached)
        };
        if wanted.is_empty() {
            if from == 0 || wrapped {
                let waiting = if waiting > 0 { format!("; {waiting} matched by hand are asked from Plex again at the next start") } else { String::new() };
                info!("FEED updated {what} of {seen} item(s) in {}s{waiting}", started.elapsed().as_secs());
                return given;
            }
            (from, wrapped) = (0, true);
            continue;
        }
        from = reached;
        // -- off the lock: each one's agent fields, from the kept answers alone ---------------
        let kept = super::plexmeta::Kept(&plex);
        let mut episodes: HashMap<String, HashMap<String, Value>> = HashMap::new();
        let found: Vec<(String, String, bool, Vec<(&'static str, Option<Value>)>)> = wanted
            .into_iter()
            .map(|(key, row, names)| {
                let kind = row["kind"].as_str().unwrap_or_default();
                let guid = row["guid"].as_str().unwrap_or_default();
                let matched = row["matched"] == true;
                let fields = if matched && kind != "episode" {
                    let ids: Vec<String> = row["Guid"].as_array().into_iter().flatten().filter_map(|id| id["id"].as_str().map(str::to_string)).collect();
                    crate::identify::plex_match(&plex.in_language("en-US"), kind, &ids)
                        .filter(|answer| answer.guid == guid)
                        .map(|answer| crate::metadata::agent_fields(&answer.row, kind))
                } else if kind == "episode" {
                    let season = row["parentGuid"].as_str().unwrap_or_default();
                    let rows = episodes.entry(season.to_string()).or_insert_with(|| crate::identify::plex_children_rows(&kept, season));
                    rows.values().find(|episode| episode["guid"].as_str() == Some(guid))
                        .map(|episode| crate::metadata::agent_fields(episode, "episode"))
                } else {
                    super::scan::identified_by(names["ids"].as_object(), names.get("placed").filter(|placed| !placed.is_null()), kind)
                        .map(|(named, tmdb, imdb)| crate::identify::placed(Some(&kept), named, tmdb, imdb.as_deref()))
                        .filter(|identity| identity.plex.as_deref() == Some(guid))
                        .and_then(|identity| identity.row)
                        .map(|title| crate::metadata::agent_fields(&title, kind))
                };
                let fields = fields.map(|fields| match matched {
                    true => fields.into_iter().filter(|(field, _)| crate::metadata::RATINGS.contains(field)).collect(),
                    false => fields,
                });
                (key, guid.to_string(), !matched || fields.is_some(), fields.unwrap_or_default())
            })
            .collect();
        // -- under the lock: apply, and mark -------------------------------------------------
        let mut guard = lock(shared);
        let before = seen;
        seen += found.len();
        done.extend(found.iter().map(|(key, ..)| key.clone()));
        for (key, guid, mark, fields) in found {
            let Some(object) = guard.catalog.get_mut(&key).and_then(Value::as_object_mut) else {
                continue;
            };
            // Identified again off the lock: its fields are the old title's, and the next start describes it.
            if object.get("guid").and_then(Value::as_str) != Some(guid.as_str()) {
                continue;
            }
            let mut gave = false;
            for (field, value) in fields {
                let Some(value) = value else {
                    // A rating the agent does not give is none: an episode held its show's.
                    if crate::metadata::RATINGS.contains(&field)
                        && !crate::metadata::rating_lock(field).is_some_and(|lock| super::edit::field_locked(object, lock))
                    {
                        gave |= object.shift_remove(field).is_some();
                    }
                    continue;
                };
                // A person's upload is its own (`_theme_url` names it), and so is what they locked.
                let lock = match field {
                    "Role" => "actor",
                    "originalTitle" => "originalTitle",
                    "Network" => "network",
                    // `audienceRating.locked=1` locks `audienceRating`, not its lower case.
                    field if crate::metadata::RATINGS.contains(&field) => crate::metadata::rating_lock(field).unwrap_or_default(),
                    field if field.starts_with('_') => field,
                    field => &field.to_ascii_lowercase(),
                };
                let mine = field.starts_with('_') && object.get(field).is_some_and(|stored| !stored.is_null());
                if mine || super::edit::field_locked(object, lock) || object.get(field) == Some(&value) {
                    continue;
                }
                object.insert(field.to_string(), value);
                gave = true;
            }
            if mark {
                object.insert("_described".to_string(), json!(crate::metadata::DESCRIBED));
            } else {
                waiting += 1;
            }
            if gave {
                given += 1;
                if let Some(row) = guard.catalog.get_mut(&key) {
                    number_catalog_tags(std::slice::from_mut(row));
                }
            }
        }
        guard.dirty = true;
        let snapshot = guard.flush_state();
        drop(guard);
        write_or_log(snapshot);
        if seen * 10 / total > before * 10 / total {
            info!("FEED updating {what}: {} of {total} ({}%)", seen.min(total), seen.min(total) * 100 / total);
        }
        // Let the requests that queued behind this batch in before the next one takes the lock.
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// How long a row the retry left on the blank tile waits for its next try: an hour after
/// the first, doubling to about five days.
fn retry_after(attempts: i64) -> i64 {
    3600 << (attempts.clamp(1, 8) - 1)
}

/// Numbers for the new files of a show's release its source did not place: season 1, episodes in
/// the release's file order (its paths sorted), after any of the release's own rows already here.
/// rex reads no number off a name: DMM places all but 0.9% of the production server's episodes
/// (2026-10-17), and these are for a person to see and Fix Match.
/// ponytail: numbers stay file order until the source places the files, and a file that arrives
/// after its release's others is numbered after them, not between; a placement moves it.
fn number_unplaced(runtime: &Runtime, plans: &mut [(Item, Library, Plan)]) {
    let mut releases: BTreeMap<(String, String), Vec<usize>> = BTreeMap::new();
    for (index, (item, library, plan)) in plans.iter().enumerate() {
        if matches!(plan, Plan::Show) && library.kind == "show" && super::scan::placed_numbers(item.placed.as_ref()).is_none() {
            releases.entry((library.key.clone(), item.name.clone())).or_default().push(index);
        }
    }
    if releases.is_empty() {
        return;
    }
    let mut numbered: HashMap<(String, String), i64> = HashMap::new();
    for row in runtime.catalog.hot().lazy() {
        let (Some(release), Some(index)) = (row.get("_release").and_then(Field::as_str), row.get("index").and_then(Field::as_i64)) else {
            continue;
        };
        if row.get("type").and_then(Field::as_str) == Some("episode") && row.get("parentIndex").and_then(Field::as_i64) == Some(1) {
            let section = row.get("librarySectionID").map(string_value).unwrap_or_default();
            let last = numbered.entry((section, release.to_string())).or_insert(0);
            *last = (*last).max(index);
        }
    }
    for (release, mut indices) in releases {
        let last = numbered.get(&release).copied().unwrap_or(0);
        indices.sort_by(|a, b| plans[*a].0.path.cmp(&plans[*b].0.path));
        for (position, index) in indices.into_iter().enumerate() {
            plans[index].0.kept = Some((1, last + 1 + position as i64));
        }
    }
}

/// Whether `row` may be one `retry_blank` tries now, read off hot fields alone: due (`_retry`),
/// a source's film or episode out of the trash and probed, and no poster (an episode's show's).
/// `Runtime::blank` decides on the whole row; this keeps the pass every ten minutes from reading
/// every row of the library from the state file under the lock, as the listing once did (26 s
/// on the production server, every Plex request waiting behind it).
fn may_be_blank(catalog: &crate::catalog::Catalog, row: &(impl Row + ?Sized), stamp: i64) -> bool {
    let has = |row: Option<Field<'_>>| row.is_some_and(|value| !value.is_null() && value.as_str() != Some(""));
    // A hot row's `_retry` is its JSON text: 46 rows of the production server's 45,328 have one.
    let due = row.get("_retry").and_then(|retry| retry.value().get("at").and_then(Field::as_i64)).is_none_or(|at| at <= stamp);
    let kind = row.get("type").and_then(Field::as_str);
    if !due
        || !matches!(kind, Some("movie" | "episode"))
        || row.get("_sid").is_none()
        || row.get("deletedAt").is_some()
        || row.get("_probePending").is_some_and(truthy)
        || row.get("guid").and_then(Field::as_str).is_some_and(|guid| guid.starts_with("tv.plex.agents.none://"))
    {
        return false;
    }
    if kind == Some("episode") {
        let show = row.get("grandparentRatingKey").map(string_value).and_then(|show| catalog.lazy_get(&show));
        return !has(show.as_ref().and_then(|show| show.get("_poster_url")))
            || row.get("guid").and_then(Field::as_str).is_some_and(|guid| guid.starts_with("plex://movie/"))
            || placed_unmatched(row.get("guid"), row.get("_placed"), show.as_ref().and_then(|show| show.get("guid")));
    }
    !has(row.get("_poster_url"))
}

/// An episode its source placed (numbers or a TMDB episode id) still on `local://` under a show
/// Plex's agent named: Plex had no row for it when it came, and only a push named it again.
/// Animaniacs' rows on the production server stayed unmatched after the agent's answers were read
/// whole (43c6fd5c, 2026-10-23) until zurg's next snapshot, six hours on.
fn placed_unmatched(guid: Option<Field<'_>>, placed: Option<Field<'_>>, show_guid: Option<Field<'_>>) -> bool {
    // The placement last: a hot row's is its JSON text, and parsing every episode's made the
    // ten-minute pass 13 ms slower on a library of the production server's 45,328 rows.
    guid.and_then(Field::as_str).is_some_and(|guid| guid.starts_with("local://"))
        && show_guid.and_then(Field::as_str).is_some_and(|guid| guid.starts_with("plex://show/"))
        && placed.map(Field::value).is_some_and(|placed| super::scan::placed_numbers(Some(&*placed)).is_some() || super::scan::placed_tmdb_episode(Some(&*placed)).is_some())
}

/// A row of several releases still on `local://`, each placed as its first: named by one, all are named
/// alike. A row of several was never retried nor re-identified by a push, so Re:ZERO's S1E79, three
/// releases of `S04E13` zurg placed on TMDB's episode 7130159, stayed unmatched on the production
/// server while Plex's agent listed that episode (2026-10-24).
fn unmatched_alike(row: &Value) -> bool {
    let first = version_placed(row, 0);
    row.get("guid").and_then(Value::as_str).is_some_and(|guid| guid.starts_with("local://"))
        && first.is_some()
        && (1..versions(row).len()).all(|index| version_placed(row, index) == first)
}

/// The item a row's source pushed, rebuilt from the row: what `upsert` needs to identify it
/// again, in the library it is in. Its probe is the row's already, so none is sent.
fn pushed_item(row: &Value) -> Option<(String, Value)> {
    let text = |field: &str| row.get(field).and_then(Value::as_str).filter(|value| !value.is_empty());
    // The release's name, not an archive's: the rows the production server split off as
    // `aaf-wilty.301.rar` were retried by that name and stayed on the blank tile (2026-10-16).
    let name = version_release(row, 0)?;
    // Where its source placed it, which put it in this library: the placement goes with it.
    let placed = version_placed(row, 0).and_then(Value::as_object);
    let mut item = json!({"id": text("_sid")?, "path": text("_path")?, "file": row.pointer("/Media/0/Part/0/file")?,
                          "name": name, "release": name, "size": row.pointer("/Media/0/Part/0/size").cloned().unwrap_or(json!(0)),
                          "hash": row.get("_hash"), "ids": row.get("_ids").cloned().unwrap_or_else(|| json!({})),
                          "library": row.get("librarySectionID").map(string_value), "folder": row.get("_folder")});
    if let (Some(placed), Some(object)) = (placed, item.as_object_mut()) {
        object.extend(placed.clone());
    }
    if let Some(edition) = row.get("_editionTitle").filter(|edition| edition.is_string()) {
        item["edition_title"] = edition.clone();
    }
    // The first Part of an episode sent in parts: without its number a retry made it the whole episode.
    if let Some(part) = row.get("_part").filter(|part| part.is_i64()) {
        item["part"] = part.clone();
    }
    Some((text("_source")?.to_string(), item))
}

/// Where its source placed a row's release at `index` (`_placed`): the version's own, else the
/// row's for its first.
fn version_placed(row: &Value, index: usize) -> Option<&Value> {
    row.pointer(&format!("/Media/{index}/_placed")).or_else(|| row.get("_placed").filter(|_| index == 0))
}

/// Rows identification left on the blank tile -- a film with no poster, or an episode whose
/// show has none -- identified again as their source pushed them, `limit` films or shows a
/// pass. The feed names a row again only when its source's ids change, so a lookup that failed
/// once (Plex down, no token) and a title Plex has learned since stayed blank for
/// good: the production rex held 56 films and 45 shows so on 2026-10-12. Only a row that came
/// with something to name it by (`scan::identified_by`) is tried; one with no ids has nothing
/// to retry with and stays as it is, for Fix Match. Each row still blank afterwards waits
/// longer before its next try (`retry_after`, kept on the row as `_retry`); what a person
/// matched is never touched. Answers how many rows it tried.
pub(super) fn retry_blank(shared: &SharedRuntime, limit: usize) -> usize {
    let stamp = now();
    // -- under the lock: which rows, a show's episodes together so it is named whole --------
    let (by_source, keys, sources) = {
        let guard = lock(shared);
        if guard.plex.is_none() {
            return 0;
        }
        let mut groups: BTreeMap<String, Vec<(String, (String, Value))>> = BTreeMap::new();
        for row in guard.catalog.hot().lazy() {
            // Hot fields first: the rows that may be blank, without reading any row from disk.
            if !may_be_blank(&guard.catalog, &row, stamp) {
                continue;
            }
            let library = if row.get("type").and_then(Field::as_str) == Some("movie") { "movie" } else { "show" };
            // Only what its source placed: rows pushed before DMM placed anything still carry ids
            // zurg's own Plex gave, an episode's among them (Pawn Stars' 1559521), and trusted
            // as they are those would name junk titles; they stay as they are, for Fix Match.
            // Each read and let go of (`Lazy::with_body`): no request trims what this thread reads,
            // and the passes at a claim take every row placed while there was no agent (a sponsor's 7,035).
            let item = row.with_body(|body| {
                let retried = guard.blank(body)
                    && version_placed(body, 0).is_some()
                    && super::scan::identified_by(body.get("_ids").and_then(Value::as_object), version_placed(body, 0), library).is_some();
                retried.then(|| pushed_item(body)).flatten()
            });
            let (Some(key), Some(item)) = (key_of(&row), item) else {
                continue;
            };
            let group = row.get("grandparentRatingKey").map(string_value).unwrap_or_else(|| key.clone());
            groups.entry(group).or_default().push((key, item));
        }
        let mut by_source: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        let mut keys = Vec::new();
        for (key, (source, item)) in groups.into_values().take(limit).flatten() {
            by_source.entry(source).or_default().push(item);
            keys.push(key);
        }
        (by_source, keys, guard.sources.clone())
    };
    if keys.is_empty() {
        return 0;
    }
    info!("FEED retrying {} row(s) left on the blank tile", keys.len());
    for (name, items) in &by_source {
        let source = named(&sources, name);
        // Feed requests apply one at a time; so does this.
        let _feed = FEED.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        upsert(shared, &source, items, None, true);
    }
    // -- under the lock: the next try for what is still blank -------------------------------
    let mut guard = lock(shared);
    for key in &keys {
        let Some(row) = guard.catalog.get(key).cloned() else {
            continue;
        };
        let attempts = row.pointer("/_retry/n").and_then(Value::as_i64).unwrap_or(0) + 1;
        let blank = guard.blank(&row);
        if let Some(object) = guard.catalog.get_mut(key).and_then(Value::as_object_mut) {
            if blank {
                object.insert("_retry".to_string(), json!({"n": attempts, "at": stamp + retry_after(attempts)}));
            } else {
                object.shift_remove("_retry");
            }
        }
    }
    guard.dirty = true;
    let snapshot = guard.flush_state();
    drop(guard);
    write_or_log(snapshot);
    keys.len()
}

/// The source a row names, to identify its items again as it pushed them: that needs its
/// name alone, never its bytes. The retry at start runs before a source registers on a
/// catalog from before registration was kept, and skipping an unregistered source's rows
/// left them on the blank tile until the next pass ten minutes on.
fn named(sources: &[Arc<Source>], name: &str) -> Arc<Source> {
    sources
        .iter()
        .find(|source| source.name == name)
        .cloned()
        .unwrap_or_else(|| Arc::new(Source::new(name, "", None, None)))
}

/// The ids a row was identified by: its `_ids`, or for a row the old scanner made, the
/// IMDb id its identification settled on.
fn row_ids(row: &Value) -> Map<String, Value> {
    if let Some(ids) = row.get("_ids").and_then(Value::as_object) {
        return ids.clone();
    }
    row.get("_identify")
        .and_then(|report| report.get("imdb"))
        .filter(|imdb| imdb.is_string())
        .map(|imdb| Map::from_iter([("imdb".to_string(), imdb.clone())]))
        .unwrap_or_default()
}

pub(super) use crate::catalog::versions;

/// The (source, source id) a tagged Media came from.
fn media_release(media: &Value) -> Option<(String, String)> {
    Some((media.get("_source")?.as_str()?.to_string(), media.get("_sid")?.as_str()?.to_string()))
}

/// The file a row's Media at `index` reads.
fn media_file(row: &Value, index: usize) -> Option<String> {
    row.pointer(&format!("/Media/{index}/Part/0/file")).and_then(Value::as_str).map(str::to_string)
}

/// A row's Media, the first tagged with the row's own source fields when none is.
pub(super) fn tagged_media(row: &Value) -> Vec<Value> {
    let mut media = row.get("Media").and_then(Value::as_array).cloned().unwrap_or_default();
    if media.iter().all(|media| media.get("_sid").is_none()) {
        if let Some(first) = media.first_mut().and_then(Value::as_object_mut) {
            for field in ["_source", "_sid", "_path", "_part", "_folder", "_release", "_group", "_ids", "_placed", "_editionTitle", "_hash"] {
                if let Some(value) = row.get(field) {
                    first.insert(field.to_string(), value.clone());
                }
            }
        }
    }
    media
}

/// `value` as `field` of `object`, or `field` removed for `None`.
fn write(object: &mut Map<String, Value>, field: &str, value: &Option<Value>) {
    match value {
        Some(value) => object.insert(field.to_string(), value.clone()),
        None => object.shift_remove(field),
    };
}

/// Where a source's item `sid` is on a row: its Media and Part (`catalog::releases`).
fn item_at(row: &Value, source: &str, sid: &str) -> Option<(usize, usize)> {
    crate::catalog::releases(row).into_iter().find(|(of, id, _, _)| of == source && id == sid).map(|(_, _, media, part)| (media, part))
}

/// What each Part of a Media its source pushed in parts carries of its own item, the Media
/// holding its first Part's.
const PART_FIELDS: [&str; 5] = ["_source", "_sid", "_path", "_part", "_probe"];

/// Each Part's `_part`: a Part's own on a Media of several, else the Media's.
fn part_numbers(media: &Value) -> Vec<Option<i64>> {
    let parts = media.get("Part").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    parts.iter().map(|part| part.get("_part").or_else(|| (parts.len() == 1).then(|| media.get("_part")).flatten()).and_then(Value::as_i64)).collect()
}

/// A Media of several Parts as its first Part makes it: the first Part's item fields its own,
/// and its `duration` the sum of its Parts', as a real PMS sums a stacked pair's (findings,
/// "partIndex on a MULTI-PART Media").
fn sync_parts(media: &mut Map<String, Value>) {
    let Some(parts) = media.get("Part").and_then(Value::as_array).cloned() else { return };
    let Some(first) = parts.first().filter(|part| part.get("_sid").is_some()) else { return };
    for field in PART_FIELDS {
        match first.get(field) {
            Some(value) => media.insert(field.to_string(), value.clone()),
            None => media.shift_remove(field),
        };
    }
    let durations: Option<Vec<i64>> = parts.iter().map(|part| part.get("duration").and_then(Value::as_i64)).collect();
    if let Some(durations) = durations {
        media.insert("duration".to_string(), json!(durations.iter().sum::<i64>()));
    }
    // Its `bitrate` is its LAST Part's, as a real PMS gives a stacked pair (parts of 2137 and 415
    // kbps make a Media of 415, `tests/fixtures/parts_stack_s1434.json`). Plex Web plays the
    // version of the highest bitrate where all else ties, so a Media of both halves holding
    // part 1's lost to the lone part 2 beside it (rex-fun's Monk S01E01, 2026-11-01).
    let last = parts.last().unwrap_or(first);
    let rate = last.get("_bitrate").and_then(Value::as_i64).or_else(|| {
        let (size, duration) = (last.get("size")?.as_i64()?, last.get("duration")?.as_i64()?);
        (duration > 0).then(|| size * 8 / duration)
    });
    if let Some(rate) = rate {
        media.insert("bitrate".to_string(), json!(rate));
    }
}

/// Where a Media sorts among its row's versions: one of several Parts, then a whole file, then a
/// lone first part, then a lone later part. Plex Web plays the first of versions that tie on
/// everything it ranks them by, and Monk S01E01's lone part 2 played as the episode and overran
/// into S01E02 (rex-fun, 2026-11-01).
fn completeness(media: &Value) -> u8 {
    match part_numbers(media).as_slice() {
        [_, _, ..] => 0,
        [None] | [] => 1,
        [Some(1)] => 2,
        _ => 3,
    }
}

/// `theirs`, one Media of a row folding into `media`, joined to the Media of the same source and
/// release it is other parts of (`_part`) as Parts of one Media in part order, whatever ids they
/// came under: Lost's S04E13 and E14 files are TMDB's and Plex's one S4E13. Each Part keeps its own
/// item's fields, so it streams, updates, leaves and is deleted as its own file. Answers whether
/// it joined; files of one release with no `part` stay rows of their own (`release_files`).
fn join_parts(media: &mut [Value], theirs: &[Value]) -> bool {
    let [theirs] = theirs else { return false };
    let numbers = part_numbers(theirs);
    let numbered = |numbers: &[Option<i64>]| !numbers.is_empty() && numbers.iter().all(Option::is_some);
    if !numbered(&numbers) || theirs.get("_group").is_none() {
        return false;
    }
    let sids = |media: &Value| -> Vec<Value> {
        let parts = media.get("Part").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
        parts.iter().filter_map(|part| part.get("_sid").or_else(|| (parts.len() == 1).then(|| media.get("_sid")).flatten()).cloned()).collect()
    };
    let Some(ours) = media.iter_mut().find(|ours| {
        let held = part_numbers(ours);
        ours.get("_source") == theirs.get("_source")
            && ours.get("_group") == theirs.get("_group")
            && numbered(&held)
            && !held.iter().any(|number| numbers.contains(number))
    }) else {
        // A save stopped between the survivor's write and the others' deletes brings a joined
        // row back: its parts are already here.
        let mine = sids(theirs);
        return !mine.is_empty()
            && media.iter().any(|ours| ours.get("_source") == theirs.get("_source") && mine.iter().all(|sid| sids(ours).contains(sid)));
    };
    // A single-file Media's item fields are the Media's: each Part takes its own before they mix.
    let tagged = |media: &Value| -> Vec<Value> {
        let mut parts = media.get("Part").and_then(Value::as_array).cloned().unwrap_or_default();
        if let [part] = parts.as_mut_slice() {
            if let Some(part) = part.as_object_mut().filter(|part| part.get("_sid").is_none()) {
                for field in PART_FIELDS {
                    if let Some(value) = media.get(field) {
                        part.insert(field.to_string(), value.clone());
                    }
                }
                if let Some(rate) = media.get("bitrate") {
                    part.insert("_bitrate".to_string(), rate.clone());
                }
            }
        }
        parts
    };
    let first = |media: &Value| part_numbers(media).into_iter().flatten().min();
    // The Media holding the first part is the one the others join, its id and release fields kept.
    let (mut base, other) = if first(theirs) < first(ours) { (theirs.clone(), ours.clone()) } else { (ours.clone(), theirs.clone()) };
    let mut parts = tagged(&base);
    parts.extend(tagged(&other));
    parts.sort_by_key(|part| part.get("_part").and_then(Value::as_i64));
    let Some(object) = base.as_object_mut() else { return false };
    object.insert("Part".to_string(), Value::Array(parts));
    // Analysis is kept per Part id, on the Media holding the Part.
    if let Some(records) = other.get("_analysis").and_then(Value::as_object) {
        let mut held = object.get("_analysis").and_then(Value::as_object).cloned().unwrap_or_default();
        held.extend(records.clone());
        object.insert("_analysis".to_string(), Value::Object(held));
    }
    sync_parts(object);
    *ours = base;
    true
}

/// Where each Part of `row`'s first Media started in it, and starts in the Media of `media` it is in
/// now; None where a Part ahead has no length. A trashed row's Part is in none and stays as it was.
fn part_starts(media: &[Value], row: &Value) -> Vec<(i64, Option<i64>)> {
    fn starts(media: &Value) -> Vec<(&Value, Option<i64>)> {
        let mut at = Some(0);
        media["Part"].as_array().into_iter().flatten().map(|part| {
            let start = at;
            at = at.zip(part["duration"].as_i64()).map(|(at, length)| at + length);
            (&part["id"], start)
        }).collect()
    }
    let now: Vec<_> = media.iter().flat_map(starts).collect();
    starts(&row["Media"][0]).into_iter()
        .filter_map(|(id, was)| Some((was?, now.iter().find(|(held, _)| *held == id).map_or(was, |(_, start)| *start))))
        .collect()
}

/// Which title a row a source pushed is, for folding: a film's section, agent guid and edition;
/// an episode's season and index, whatever guid identification gave it. None for an unmatched
/// film (a `local://` guid is its own key's), one waiting for a probe, and a row no source pushed.
fn version_slot(row: &(impl Row + ?Sized)) -> Option<String> {
    let kind = row.get("type").and_then(Field::as_str).filter(|kind| matches!(*kind, "movie" | "episode"))?;
    if row.get("_sid").is_none() || row.get("_probePending").is_some_and(truthy) {
        return None;
    }
    let field = |name: &str| row.get(name).map(string_value).unwrap_or_default();
    // The episode's index too: a pack identified as one title gives every episode its guid,
    // and the production server folded The Boys S03E01-E08 into one episode (2026-10-14).
    // And the index alone: SpongeBob's S10E64, which TMDB and Plex do not list, was five
    // `local://` rows of four releases on one season (the production server, 2026-10-17); a real
    // PMS makes every file of one episode one item.
    let guid = match kind {
        "episode" => row.get("index").and_then(Field::as_i64).map(|_| "")?,
        _ => row.get("guid").and_then(Field::as_str).filter(|guid| !guid.is_empty() && !guid.starts_with("local://"))?,
    };
    Some([kind, &field("librarySectionID"), &field("parentRatingKey"), &field("index"), guid, &field("editionTitle")].join("\u{1}"))
}

/// Each version's (release, file name): a release's other file on the same episode is no other
/// version of it. One collection of Mike Judge's shows put Daria's, Tales From the Tour Bus's
/// and Beavis and Butt-Head's S01E04 on Beavis and Butt-Head's, and one Erai-raws batch seven
/// specials on One Piece's 892 (the production server, 2026-10-17). The same file listed twice
/// (`…part1.rar/x.mkv`, `…part6.rar/x.mkv`) is one.
fn release_files(row: &Value) -> Vec<(String, String)> {
    (0..row.get("Media").and_then(Value::as_array).map_or(0, Vec::len))
        .filter_map(|index| {
            let file = media_file(row, index)?;
            Some((version_release(row, index)?.to_string(), file.rsplit('/').next()?.to_string()))
        })
        .collect()
}

/// What identification wrote on a row, and the hierarchy fields placing it rewrites. A
/// re-identified row keeps everything else (its watch state, ratings, labels and
/// collections) and loses these, so nothing of the old identity lingers.
const IDENTITY_FIELDS: &[&str] = &[
    "title", "titleSort", "originalTitle", "summary", "year", "originallyAvailableAt", "tagline",
    "rating", "audienceRating", "ratingImage", "audienceRatingImage", "Rating", "contentRating", "studio",
    "Genre", "Country", "Role", "Director", "Writer", "Producer", "Similar", "guid", "Guid", "slug",
    "index", "thumb", "art", "duration", "Media", "_show_external_guids", "_poster_url", "_art_url",
    "_identity", "_identify", "_tmdb_id", "_kind", "_season", "_episode", "_show_title",
    "_show_summary", "_show_year", "_show_guid", "_season_guid", "_generatedTitle", "_release",
    "_release_path", "_probePending", "_hash", "_placed", "_titleGuid", "_show_titleGuid",
    "Network", "_theme_url", "_clearLogo_url", "_squareArt_url", "_described",
];

/// Whether a library folder names a directory the item's path sits in: `/mnt/zurg/movies`
/// and `/movies` both hold `movies/<release>/<file>`, whatever prefix the source's files
/// carry. zurg's default `mount_path` is empty, so its items come with no prefix at all and a
/// full-path match alone rejected every one against a seeded `/mnt/zurg/movies`.
fn names_directory(location: &str, path: &str) -> bool {
    let location = location.trim_end_matches('/');
    let segments: Vec<&str> = path.split('/').collect();
    (1..segments.len()).any(|count| {
        let directory = segments[..count].join("/");
        location == directory || location.ends_with(&format!("/{directory}"))
    })
}

// An archive a source lists as a folder of its members.
static ARCHIVE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)\.(?:rar|zip|7z)$").unwrap());

/// The release a source path's file is in: its folder, or the folder above the archive it
/// is a member of. `shows/Would.I.Lie.To.You.S03E01.PROPER…/aaf-wilty.301.rar/aaf-wilty.301.avi`
/// is the PROPER release's; read as a release called `aaf-wilty.301.rar`, the production server
/// split it off its episode into a show of that name (2026-10-16).
fn release_dir(path: &str) -> Option<&str> {
    let mut parents = path.rsplit('/').skip(1);
    let mut parent = parents.next()?;
    while ARCHIVE.is_match(parent) {
        match parents.next() {
            Some(up) => parent = up,
            None => break,
        }
    }
    Some(parent)
}

/// The release name a row's Media at `index` came from: what its source pushed as the
/// name, kept on the version since the fold carries it, else the row's for its first
/// version, else its path's (`release_dir`).
fn version_release(row: &Value, index: usize) -> Option<&str> {
    fn text(value: Option<&Value>) -> Option<&str> {
        value.and_then(Value::as_str).filter(|name| !name.is_empty())
    }
    text(row.pointer(&format!("/Media/{index}/_release")))
        .or_else(|| text(row.get("_release")).filter(|name| index == 0 && !ARCHIVE.is_match(name)))
        .or_else(|| row.pointer(&format!("/Media/{index}/_path")).and_then(Value::as_str).and_then(release_dir))
        .or_else(|| text(row.get("_release")))
}

/// The `release` a row's Media at `index` was pushed with (`_group`), else what an item's
/// `release` defaults to, the folder above its path: a row from before rex kept it takes it
/// from its next push.
fn version_group(row: &Value, index: usize) -> Option<String> {
    let at = |field: &str| row.pointer(&format!("/Media/{index}/{field}")).or_else(|| row.get(field).filter(|_| index == 0));
    if let Some(group) = at("_group").and_then(Value::as_str).filter(|group| !group.is_empty()) {
        return Some(group.to_string());
    }
    let path = at("_path")?.as_str()?;
    Some(path.rsplit_once('/').map_or(path, |(folder, _)| folder).to_string())
}

/// The external ids of a title row: the TMDB id Fix Match or its source named it by
/// (`_identity`), then Plex's for its guid (`Guid`). None for a row nothing identifies, whose
/// `Guid` an Unmatch left behind.
fn title_ids(title: &Value) -> Map<String, Value> {
    let mut ids = Map::new();
    let guid = title.get("guid").and_then(Value::as_str).unwrap_or_default();
    if guid.is_empty() || guid.starts_with("local://") || guid.starts_with("tv.plex.agents.none://") {
        return ids;
    }
    let identity = title.get("_identity").and_then(Value::as_str).and_then(|identity| identity.strip_prefix("tmdb:"));
    let listed = title.get("Guid").and_then(Value::as_array).into_iter().flatten().filter_map(|id| id.get("id")?.as_str()?.split_once("://"));
    for (scheme, id) in identity.map(|id| ("tmdb", id)).into_iter().chain(listed) {
        let value = match scheme {
            "imdb" if id.starts_with("tt") => json!(id),
            "tmdb" | "tvdb" => match id.parse::<u64>() {
                Ok(number) => json!(number),
                Err(_) => continue,
            },
            _ => continue,
        };
        ids.entry(scheme).or_insert(value);
    }
    ids
}

/// A row made of one release: that release its only Media, its source fields and name the row's.
fn take_release(row: &mut Map<String, Value>, media: &Value) {
    name_by_release(row, media);
    row.insert("Media".to_string(), json!([media]));
}

/// The row's own source fields, name and ids, as its first release has them. A row dropping a
/// release kept the dropped one's name and ids, and was named again by them.
fn name_by_release(row: &mut Map<String, Value>, media: &Value) {
    for field in ["_source", "_sid", "_path"] {
        if let Some(value) = media.get(field) {
            row.insert(field.to_string(), value.clone());
        }
    }
    // The row's folder and placement are its release's, or none: another release's would number it.
    for field in ["_folder", "_group", "_part", "_placed", "_editionTitle", "_hash"] {
        match media.get(field) {
            Some(value) => row.insert(field.to_string(), value.clone()),
            None => row.shift_remove(field),
        };
    }
    let release = media
        .get("_release")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .or_else(|| media.get("_path").and_then(Value::as_str).and_then(release_dir))
        .map(str::to_string);
    if let Some(release) = release {
        row.insert("_release".to_string(), json!(release));
    }
    // The ids its source pushed with it, not the row's: those name the other release.
    if let Some(ids) = media.get("_ids") {
        row.insert("_ids".to_string(), ids.clone());
    }
}

impl Runtime {
    /// A source registered (or restored): it replaces the one of its name.
    pub(super) fn put_source(&mut self, source: Source) {
        let source = Arc::new(source);
        match self.sources.iter_mut().find(|known| known.name == source.name) {
            Some(known) => *known = source,
            None => self.sources.push(source),
        }
    }

    /// The rows holding a release of this source: (key, its ids there, whether every
    /// release of the row is this source's).
    fn source_items(&self, source: &str) -> Vec<(String, Vec<String>, bool)> {
        self.catalog
            .hot()
            .lazy()
            .filter_map(|row| {
                // The hot row's releases: read whole, every row of the library was held for the
                // delete's ask, +78 MB on 45 MB of rows (test_perf_memory's, 2026-11-02).
                let all: Vec<_> = row.hot.releases().collect();
                let mine: Vec<String> = all.iter().filter(|release| release.source == source).map(|release| release.sid.to_string()).collect();
                let whole = mine.len() == all.len();
                Some((key_of(&row)?, mine, whole)).filter(|(_, mine, _)| !mine.is_empty())
            })
            .collect()
    }

    /// A confirmed source delete: its registration, its held items, and its releases --
    /// a row of its releases alone deleted for good as `emptyTrash` deletes one, a row
    /// holding another source's too keeping those. Nothing is asked of the source. Answers
    /// how many items went.
    fn delete_source(&mut self, source: &str) -> usize {
        // Whatever its registration says now: one that dropped `curation` before this was cleaned
        // up on re-registering left its membership behind.
        self.curate(source, &[]);
        self.curated.remove(source);
        self.sources.retain(|known| known.name != source);
        self.feed_directories.remove(source);
        let prefix = held_key(source, "");
        let held: Vec<String> = self.feed_held.keys().filter(|key| key.starts_with(&prefix)).cloned().collect();
        for key in &held {
            self.release(key);
        }
        let mut removed = held.len();
        let items = self.source_items(source);
        // Before the rows go, so that a playlist of nothing else goes too.
        let mut left: Vec<(String, String)> = items.iter().flat_map(|(key, sids, _)| sids.iter().map(|sid| (key.clone(), sid.clone()))).collect();
        left.extend(self.playlist_items_of(source));
        self.withdraw_playlists(source, left);
        for (key, sids, whole) in items {
            removed += sids.len();
            if whole {
                self.purge_row(&key);
            } else {
                for sid in &sids {
                    self.drop_version(&key, source, sid);
                }
            }
        }
        self.dirty = true;
        info!("SOURCES {source} deleted: {removed} item(s) removed from rex with its registration");
        removed
    }

    /// A row a person matched (Fix Match writes `_matched`), or an episode or season under a
    /// show they matched: what they chose wins over anything a source pushes later.
    pub(super) fn matched_by_hand(&self, row: &Value) -> bool {
        let by_hand = |row: &Value| row.get("_matched").is_some_and(truthy);
        by_hand(row)
            || ["parentRatingKey", "grandparentRatingKey"].iter().any(|field| {
                row.get(*field).map(string_value).and_then(|key| self.catalog.get(&key)).is_some_and(by_hand)
            })
    }

    /// A row its source pushed that draws the blank tile -- a film with no poster, or an
    /// episode whose show has none -- or an episode named as a film, or one placed that Plex's
    /// agent has not named under a show it named (`placed_unmatched`), unless a person matched or
    /// unmatched it.
    fn blank(&self, row: &Value) -> bool {
        let has = |row: Option<&Value>, field: &str| {
            row.and_then(|row| row.get(field)).is_some_and(|value| !value.is_null() && value.as_str() != Some(""))
        };
        let kind = row.get("type").and_then(Value::as_str);
        if !matches!(kind, Some("movie" | "episode"))
            || row.get("_sid").is_none()
            || row.get("deletedAt").is_some()
            || row.get("_probePending").is_some_and(truthy)
            || versions(row).len() > 1 && !unmatched_alike(row)
            || self.matched_by_hand(row)
            || row.get("guid").and_then(Value::as_str).is_some_and(|guid| guid.starts_with("tv.plex.agents.none://"))
        {
            return false;
        }
        if kind == Some("episode") {
            let show = row.get("grandparentRatingKey").map(string_value).and_then(|show| self.catalog.get(&show));
            if placed_unmatched(row.get("guid").map(Field::from), version_placed(row, 0).map(Field::from), show.and_then(|show| show.get("guid")).map(Field::from)) {
                return true;
            }
            // An episode with a film's guid is one `metadata::enrich` named after its show: every
            // season-0 episode before it read Specials (zen's Firefly S0E1-E3, `Episode N` under
            // one `plex://movie/` guid, 2026-10-16). Same ids, same placement: no push names it again.
            return !has(show, "_poster_url") || row.get("guid").and_then(Value::as_str).is_some_and(|guid| guid.starts_with("plex://movie/"));
        }
        !has(Some(row), "_poster_url")
    }

    fn section_title(&self, key: &str) -> String {
        self.section(key).map(|section| string_value(section.get("title").unwrap_or(&Value::Null))).unwrap_or_default()
    }

    /// The folder a source's directories are libraries under: its `mount`, else where the seed
    /// put its own (`/mnt/zurg` of `/mnt/zurg/movies`), without a trailing `/`.
    pub(super) fn library_prefix(&self, source: &Source) -> String {
        let playable = |section: &&Value| matches!(section.get("type").and_then(Field::as_str), Some("movie" | "show"));
        let prefix = source.mount.clone().unwrap_or_else(|| {
            let seeded = self.catalog.sections.iter().filter(playable).flat_map(|section| self.locations(section)).next();
            seeded.and_then(|folder| folder.trim_end_matches('/').rsplit_once('/').map(|(parent, _)| parent.to_string())).unwrap_or_else(|| crate::catalog_tool::DEFAULT_MOUNT.to_string())
        });
        prefix.trim_end_matches('/').to_string()
    }

    /// The folders Add Library's picker offers for the sources' directories: each directory a
    /// source pushed from or declared, under its prefix (`/mnt/zurg/anime`).
    pub(super) fn feed_folders(&self) -> BTreeSet<String> {
        let mut folders = BTreeSet::new();
        for source in &self.sources {
            let prefix = self.library_prefix(source);
            let pushed = self.feed_directories.get(&source.name).into_iter().flatten().cloned();
            for directory in pushed.chain(source.directories.iter().map(|entry| entry.name.clone())) {
                folders.insert(format!("{prefix}/{directory}"));
            }
        }
        folders
    }

    /// A registration's `directories`: each library it titles, made unless one of that type
    /// already has a folder naming the directory (seeded, added by hand, made before and
    /// perhaps renamed since) or a person deleted one there (`deleted_locations`). A movie
    /// library comes first, so an unplaced file, which goes to the first library holding its
    /// folder, goes to a movie library there as it does anywhere else. rex never deletes or
    /// retitles a library this made; a directory dropped from the list keeps its library.
    pub(super) fn declare_libraries(&mut self, source: &Source) {
        let prefix = self.library_prefix(source);
        let mut made = false;
        for entry in &source.directories {
            let names = |folder: &str| {
                let folder = folder.trim_end_matches('/');
                folder == entry.name || folder.ends_with(&format!("/{}", entry.name))
            };
            for (kind, title) in [("movie", &entry.movies), ("show", &entry.shows), ("artist", &entry.music), ("photo", &entry.photos)] {
                let Some(title) = title else {
                    continue;
                };
                let of_kind = |section: &&Value| section.get("type").and_then(Field::as_str) == Some(kind);
                if self.catalog.sections.iter().filter(of_kind).any(|section| self.locations(section).iter().any(|folder| names(folder))) {
                    continue;
                }
                let deleted = |gone: &&mut Value| of_kind(&&**gone) && gone.get("path").and_then(Value::as_str).is_some_and(names);
                if let Some(gone) = self.deleted_locations.iter_mut().find(deleted) {
                    // Said once per deletion: zurg registers again at every push session.
                    if gone.get("told").is_none() {
                        info!("SECTION {title} ({kind}) for {}'s {} stays deleted: a library there was deleted", source.name, entry.name);
                        gone["told"] = json!(true);
                        self.dirty = true;
                    }
                    continue;
                }
                let folder = format!("{}/{}", prefix.trim_end_matches('/'), entry.name);
                let key = self.next_section_key();
                let mut section = json!({
                    "key": key.to_string(),
                    "type": kind,
                    "title": title,
                    // Its folder too: two sources may title two directories alike.
                    "uuid": format!("{:032x}", crc32(format!("{title}-{kind}-{folder}").as_bytes())),
                    "createdAt": now(),
                    "contentChangedAt": -1,
                    "Location": [{"id": key, "path": folder}],
                });
                // What Add Library would have sent for it, so Plex's dialogs read it as theirs.
                if let Some(model) = self.catalog.sections.iter().find(of_kind) {
                    for field in ["agent", "scanner", "language", "metadataAgentProviderGroupId"] {
                        if let Some(value) = model.get(field) {
                            section[field] = value.clone();
                        }
                    }
                }
                info!("SECTION create {title} ({kind}) for {}'s {}", source.name, entry.name);
                self.push_section(section.clone());
                // As Add Library's create: a scan of the empty library and the queue frame.
                self.notify_section_scan(&key.to_string(), &section);
                self.notify_queue_regenerated();
                self.dirty = true;
                made = true;
            }
        }
        if made {
            self.republish_sections();
        }
    }

    /// The library an item belongs in: the section it names, else the movie or show
    /// library (of its type, when it names one) whose `Location` holds its file, else the
    /// first library of that type.
    fn feed_library(&self, item: &Item) -> Option<Library> {
        let library = |section: &Value| Library {
            key: string_value(section.get("key").unwrap_or(&Value::Null)),
            kind: section.get("type").and_then(Value::as_str).unwrap_or_default().to_string(),
            title: string_value(section.get("title").unwrap_or(&Value::Null)),
            language: self.section_language(&string_value(section.get("key").unwrap_or(&Value::Null))),
            plex: self.plex.clone(),
        };
        let playable = |section: &&Value| matches!(section.get("type").and_then(Field::as_str), Some("movie" | "show"));
        let sections = self.catalog.sections.iter().filter(playable);
        let wanted = item.library.as_deref();
        if let Some(key) = wanted.filter(|wanted| !matches!(*wanted, "movie" | "show")) {
            return self.catalog.sections.iter().filter(playable).find(|section| section.get("key").map(string_value).as_deref() == Some(key)).map(library);
        }
        let of_kind: Vec<&Value> =
            sections.filter(|section| wanted.is_none() || section.get("type").and_then(Field::as_str) == wanted).collect();
        let holds = |section: &Value| {
            self.locations(section).into_iter().find(|location| under(&item.file, location)).or_else(|| {
                self.locations(section).into_iter().find(|location| names_directory(location, &item.path))
            })
        };
        // zurg files a release by its own name rules, and the production server's Usenet zurg filed 40 anime
        // episodes under movies on 2026-10-12 (`Detektiv.Conan.E0221…`, `[Moozzi2]
        // Eighty-Six-15 […]`). One its source placed as an episode goes to a show library, the
        // one beside that movie library's folder when there is one, and a film filed with the
        // shows to Movies; the name is never read (it was until 2026-10-17).
        let episode = || item.kind() == Some("episode");
        // A folder no library holds (zurg's `anime`) goes to the first library of its kind:
        // refusing it made every setup with such a folder seed its libraries by hand first.
        let of_its_kind = || {
            let kind = if episode() { "show" } else { "movie" };
            of_kind.iter().find(|section| section.get("type").and_then(Field::as_str) == Some(kind))
        };
        let found = of_kind
            .iter()
            .find(|section| self.locations(section).iter().any(|location| under(&item.file, location)))
            .or_else(|| of_kind.iter().find(|section| self.locations(section).iter().any(|location| names_directory(location, &item.path))))
            .or_else(|| wanted.and(of_kind.first()))
            .or_else(of_its_kind)?;
        if wanted.is_none() && found.get("type").and_then(Field::as_str) == Some("show") && item.kind() == Some("movie") {
            if let Some(movies) = self.feed_library(&Item { library: Some("movie".to_string()), ..item.clone() }) {
                return Some(movies);
            }
        }
        if wanted.is_none() && found.get("type").and_then(Field::as_str) == Some("movie") && episode() {
            let parent = |location: &str| location.trim_end_matches('/').rsplit_once('/').map(|(parent, _)| parent.to_string());
            let beside = holds(found).and_then(|location| parent(&location));
            let shows: Vec<&Value> =
                self.catalog.sections.iter().filter(|section| section.get("type").and_then(Field::as_str) == Some("show")).collect();
            // A show library holding the folder too (a source's `directories` gives a folder a
            // movie and a show library on it) comes before one merely beside it.
            if let Some(show) = shows
                .iter()
                .find(|section| holds(section).is_some())
                .or_else(|| shows.iter().find(|section| beside.is_some() && self.locations(section).iter().any(|location| parent(location) == beside)))
                .or(shows.first())
            {
                return Some(library(show));
            }
        }
        Some(library(found))
    }

    /// The rows of this source's `ids`, by id; of two rows of one id, the later. Found by
    /// release (`catalog::By::Release`): a map of the source's every row read the library on
    /// each push.
    pub(super) fn feed_rows<'a>(&self, source: &str, ids: impl Iterator<Item = &'a str>) -> HashMap<String, String> {
        ids.filter_map(|sid| {
            let key = crate::catalog::release_key(source, sid);
            let row = self
                .catalog
                .rows_by(crate::catalog::By::Release, &key)
                .into_iter()
                .filter(|row| item_at(row, source, sid).is_some())
                .next_back()?;
            Some((sid.to_string(), key_of(row)?))
        })
        .collect()
    }

    /// Rows no feed has claimed (what the WebDAV scanner made) by their first Part's file, for
    /// `files`; of two rows of one file, the later (`catalog::By::File`).
    fn legacy_rows_by_file<'a>(&self, files: impl Iterator<Item = &'a str>) -> HashMap<String, String> {
        files
            .filter_map(|file| {
                let row = self
                    .catalog
                    .rows_by(crate::catalog::By::File, file)
                    .into_iter()
                    .filter(|row| {
                        row.get("_sid").is_none()
                            && matches!(row.get("type").and_then(Field::as_str), Some("movie" | "episode"))
                            && row_files(row).first().map(String::as_str) == Some(file)
                    })
                    .next_back()?;
                Some((file.to_string(), key_of(row)?))
            })
            .collect()
    }

    /// Rows the old WebDAV scanner made from this source's files that no item has adopted
    /// yet, not in the trash: what a first snapshot must also account for.
    fn unadopted_rows(&self, source: &Source) -> Vec<String> {
        self.catalog
            .hot()
            .lazy()
            .filter(|row| {
                row.get("_sid").is_none()
                    && row.get("_scanned").is_some_and(truthy)
                    && row.get("deletedAt").is_none()
                    && matches!(row.get("type").and_then(Field::as_str), Some("movie" | "episode"))
                    && row_files(row.body()).first().is_some_and(|file| source.path_under_mount(file).is_some())
            })
            .filter_map(|row| key_of(&row))
            .collect()
    }

    /// Every id the source has here that a snapshot must name: shown rows not in the
    /// trash, and held items.
    fn feed_ids(&self, source: &str) -> Vec<String> {
        let prefix = held_key(source, "");
        self.catalog
            .hot()
            .lazy()
            .filter(|row| row.get("deletedAt").is_none())
            .flat_map(|row| row.hot.releases().filter(|release| release.source == source).map(|release| release.sid.to_string()))
            .chain(self.feed_held.keys().filter_map(|key| key.strip_prefix(&prefix).map(str::to_string)))
            .collect()
    }

    /// The source's releases as its listing names them: id, key, file and whether trashed.
    fn feed_listed(&self, source: &Source) -> Vec<(String, Option<String>, Option<String>, bool)> {
        self.catalog
            .hot()
            .lazy()
            .flat_map(|row| {
                row.hot.releases().filter(|release| *release.source == *source.name).map(move |release| {
                    (release.sid.to_string(), key_of(&row), release.file(), row.get("deletedAt").is_some())
                })
            })
            .collect()
    }

    /// Hold an item, recording its key for the next snapshot's keyed write.
    pub(super) fn hold(&mut self, key: String, record: Value) {
        self.feed_held_changed.insert(key.clone());
        self.feed_held.insert(key, record);
    }

    pub(super) fn release(&mut self, key: &str) -> Option<Value> {
        let released = self.feed_held.remove(key);
        if released.is_some() {
            self.feed_held_changed.insert(key.to_string());
        }
        released
    }

    fn feed_held_listing(&self, source: &Source) -> Value {
        let prefix = held_key(&source.name, "");
        let held: Vec<Value> = self
            .feed_held
            .iter()
            .filter(|(key, _)| key.starts_with(&prefix))
            .map(|(_, record)| {
                json!({"id": record.get("id"), "path": record.get("path"), "name": record.get("name"),
                       "size": record.get("size"), "since": record.get("since")})
            })
            .collect();
        json!({"size": held.len(), "held": held})
    }

    /// `GET /rex/feed/{source}/matches`: the source's releases a person placed -- under a film or
    /// show they Fix Matched, an episode they merged into a show, or a version a merge put on
    /// another row's episode -- with the matched title's ids, once per release and title. rex
    /// identifies nothing here: it hands back what the person picked, for the source to carry
    /// to whatever identifies its files. Found through the hot rows (`_matched`, a version's
    /// `matched`), so only the rows a person matched are read whole.
    pub(super) fn feed_matches(&self, source: &Source) -> Value {
        let mut found: BTreeMap<(String, String), (Map<String, Value>, &str, i64)> = BTreeMap::new();
        for row in self.catalog.hot().lazy() {
            if !row.hot.releases().any(|release| *release.source == *source.name) {
                continue;
            }
            // The row, its season or its show: the first a person matched.
            let holder = ["ratingKey", "parentRatingKey", "grandparentRatingKey"].into_iter().find_map(|field| {
                let key = string_value(row.get(field)?);
                self.catalog.lazy_get(&key).filter(|row| row.get("_matched").is_some_and(truthy))
            });
            let held_at = holder.and_then(|holder| holder.get("_matched_at").or_else(|| holder.get("updatedAt"))?.as_i64());
            for release in row.hot.releases().filter(|release| *release.source == *source.name && (holder.is_some() || release.matched)) {
                let body = row.body();
                let Some(group) = version_group(body, release.index) else { continue };
                // The title it was matched to: an episode's show, a clip's film or show, a film itself.
                let Some(title) = ["grandparentRatingKey", "parentRatingKey"]
                    .into_iter()
                    .filter_map(|field| self.catalog.get(&string_value(body.get(field)?)))
                    .chain(std::iter::once(body))
                    .find(|title| matches!(title.get("type").and_then(Field::as_str), Some("movie" | "show")))
                else {
                    continue;
                };
                let ids = title_ids(title);
                if ids.is_empty() {
                    continue;
                }
                let kind = if title.get("type").and_then(Value::as_str) == Some("movie") { "movie" } else { "tv" };
                let moved_at = body.pointer(&format!("/Media/{}/_matched_at", release.index)).and_then(Value::as_i64);
                let when = moved_at.into_iter().chain(held_at).max().unwrap_or(0);
                let entry = found.entry((group, key_of(title).unwrap_or_default())).or_insert((ids, kind, when));
                entry.2 = entry.2.max(when);
            }
        }
        let matches: Vec<Value> = found
            .into_iter()
            .map(|((release, _), (ids, kind, when))| json!({"release": release, "ids": ids, "kind": kind, "matched_at": when}))
            .collect();
        json!({"size": matches.len(), "matches": matches})
    }

    /// A changed source edition leaves a folded row rather than relabeling its other
    /// versions. A person's locked edition remains authoritative.
    fn feed_edition_key(&mut self, key: &str, source: &str, item: &Item) -> (String, bool) {
        let Some(edition) = item.edition.as_deref() else { return (key.to_string(), false) };
        let Some(original) = self.catalog.get(key).cloned() else { return (key.to_string(), false) };
        let Some(object) = original.as_object() else { return (key.to_string(), false) };
        if original.get("type").and_then(Value::as_str) != Some("movie") {
            return (key.to_string(), false);
        }
        let mut media = tagged_media(&original);
        let index = versions(&original).into_iter().find(|(of, sid, _)| of == source && sid == &item.id).map_or(0, |(_, _, index)| index);
        let raw_changed = media.get(index).and_then(|media| media.get("_editionTitle")).and_then(Value::as_str) != Some(edition);
        let title_changed = !super::edit::field_locked(object, "editionTitle")
            && original.get("editionTitle").and_then(Value::as_str).unwrap_or("") != edition;
        if !raw_changed && !title_changed {
            return (key.to_string(), false);
        }
        if let Some(selected) = media.get_mut(index).and_then(Value::as_object_mut) {
            selected.insert("_editionTitle".to_string(), json!(edition));
        }
        if title_changed && media.len() > 1 {
            self.freeze_merged_collections(key);
            self.settle_playlists(key);
            let selected = media.remove(index);
            if let Some(row) = self.catalog.get_mut(key).and_then(Value::as_object_mut) {
                row.insert("Media".to_string(), json!(media));
                name_by_release(row, &media[0]);
                if let Some(duration) = media[0].get("duration") { row.insert("duration".to_string(), duration.clone()); }
            }
            let new_key = self.mint_key();
            let mut split = original;
            if let Some(row) = split.as_object_mut() {
                take_release(row, &selected);
                if let Some(duration) = selected.get("duration") { row.insert("duration".to_string(), duration.clone()); }
                row.insert("ratingKey".to_string(), json!(new_key));
                row.insert("key".to_string(), json!(format!("/library/metadata/{new_key}")));
                row.insert("editionTitle".to_string(), json!(edition));
                row.insert("_editionTitle".to_string(), json!(edition));
            }
            super::agent_extras::forget_extras(&mut split);
            self.add_split(key, &mut split);
            self.deleted.remove(&new_key);
            for collection in self.collections.values_mut().filter(|collection| !collection.smart) {
                if let Some(position) = collection.items.iter().position(|item| item == key) {
                    collection.items.insert(position + 1, new_key.clone());
                }
            }
            self.push_created_frames(&new_key);
            self.push_timeline_entry(&split, 5, None, None, None, None);
            if let Some(remaining) = self.catalog.get(key).cloned() {
                self.push_timeline_entry(&remaining, 5, None, None, None, None);
            }
            self.dirty = true;
            return (new_key, true);
        }
        if let Some(row) = self.catalog.get_mut(key).and_then(Value::as_object_mut) {
            row.insert("Media".to_string(), json!(media));
            if index == 0 {
                row.insert("_editionTitle".to_string(), json!(edition));
            }
            if title_changed {
                row.insert("editionTitle".to_string(), json!(edition));
            }
        }
        (key.to_string(), true)
    }

    /// An existing row and a push of its id: adopt it for the source, restore it from the
    /// trash, follow a moved file and a new size, and queue a probe it was waiting for.
    /// Answers whether anything changed.
    fn feed_update_row(&mut self, key: &str, source: &str, item: &Item, adopt: bool, probed: &mut Vec<(String, Option<i64>, Value)>) -> bool {
        let mut changed = false;
        if self.catalog.get(key).is_some_and(|row| row.get("deletedAt").is_some()) {
            // Measured (6a2): the file back before the trash was emptied is the same row.
            self.untrash_row(key);
            changed = true;
        }
        let Some(row) = self.catalog.get(key).cloned() else {
            return changed;
        };
        if adopt {
            let ids = row_ids(&row);
            if let Some(object) = self.catalog.get_mut(key).and_then(Value::as_object_mut) {
                object.insert("_source".to_string(), json!(source));
                object.insert("_sid".to_string(), json!(item.id));
                object.insert("_ids".to_string(), Value::Object(ids));
            }
            info!("FEED {source} adopted {key} for {}", item.id);
            changed = true;
        }
        let (index, part_at) = item_at(&row, source, &item.id).unwrap_or((0, 0));
        // On a Media of several Parts the item's own fields are its Part's (`PART_FIELDS`); the
        // Media and the row hold the first Part's.
        let own_part = row.pointer(&format!("/Media/{index}/Part/{part_at}/_sid")).is_some();
        let first = part_at == 0;
        if let Some(hash) = &item.hash {
            let previous = row.pointer(&format!("/Media/{index}/_hash")).or_else(|| row.get("_hash").filter(|_| index == 0));
            if previous.and_then(Value::as_str) != Some(hash.as_str()) {
                if let Some(object) = self.catalog.get_mut(key).and_then(Value::as_object_mut) {
                    if let Some(media) = object.get_mut("Media").and_then(|media| media.get_mut(index)).and_then(Value::as_object_mut) {
                        media.insert("_hash".to_string(), json!(hash));
                    }
                    if index == 0 { object.insert("_hash".to_string(), json!(hash)); }
                }
                changed = true;
            }
        }
        let tagged = row.pointer(&format!("/Media/{index}/_sid")).is_some();
        // The item's own field written where it is kept: its Part's, and the Media's and the row's
        // when they hold this item's (`None` removes it).
        let own = |field: &str| {
            if own_part {
                row.pointer(&format!("/Media/{index}/Part/{part_at}/{field}"))
            } else if tagged || field == "_probe" {
                row.pointer(&format!("/Media/{index}/{field}"))
            } else {
                row.get(field)
            }
        };
        let put = |runtime: &mut Self, field: &str, value: Option<Value>| {
            let Some(object) = runtime.catalog.get_mut(key).and_then(Value::as_object_mut) else { return };
            if let Some(media) = object.get_mut("Media").and_then(|media| media.get_mut(index)).and_then(Value::as_object_mut) {
                if own_part {
                    if let Some(part) = media.get_mut("Part").and_then(|parts| parts.get_mut(part_at)).and_then(Value::as_object_mut) {
                        write(part, field, &value);
                    }
                }
                if first && (tagged || field == "_probe") {
                    write(media, field, &value);
                }
            }
            if !first {
                return;
            }
            if index == 0 && field != "_probe" {
                write(object, field, &value);
            }
        };
        if let (Some(probe), Some(_)) = (&item.probe, &item.media_info) {
            if own("_probe").and_then(Value::as_str) != Some(probe.as_str()) {
                put(self, "_probe", Some(json!(probe)));
                changed = true;
            }
        }
        let repathed = own("_path").and_then(Value::as_str) != Some(item.path.as_str());
        if repathed {
            put(self, "_path", Some(json!(item.path)));
            changed = true;
        }
        // A new part number moves its version among the row's (`order_versions`), last: what
        // follows writes to this item's Media and Part by their places now.
        let reorder = own("_part").and_then(Value::as_i64) != item.part;
        if reorder {
            put(self, "_part", item.part.map(|part| json!(part)));
            changed = true;
        }
        // The folder the source names now, on the version and, for the first, the row: rows
        // made or folded before versions carried their folder get it from the next push.
        let folder_at = if tagged { row.pointer(&format!("/Media/{index}/_folder")) } else { row.get("_folder") };
        if let (Some(folder), true) = (&item.folder, folder_at.and_then(Value::as_str) != item.folder.as_deref()) {
            if let Some(object) = self.catalog.get_mut(key).and_then(Value::as_object_mut) {
                if tagged {
                    if let Some(media) = object.get_mut("Media").and_then(|media| media.get_mut(index)).and_then(Value::as_object_mut) {
                        media.insert("_folder".to_string(), json!(folder));
                    }
                }
                if index == 0 {
                    object.insert("_folder".to_string(), json!(folder));
                }
            }
            changed = true;
        }
        // The name and ids the source pushes now, on the version (`version_release`): one folded
        // before versions carried them takes them from the next push.
        if tagged {
            let ids = Value::Object(item.ids.clone());
            // A placement too, kept when a push sends none (`replaced`).
            let placed = item.placed.as_ref().filter(|placed| row.pointer(&format!("/Media/{index}/_placed")) != Some(*placed));
            let stale = row.pointer(&format!("/Media/{index}/_release")).and_then(Value::as_str) != Some(item.name.as_str())
                || row.pointer(&format!("/Media/{index}/_group")).and_then(Value::as_str) != Some(item.release.as_str())
                || row.pointer(&format!("/Media/{index}/_ids")) != Some(&ids)
                || placed.is_some();
            if stale {
                if let Some(media) = self
                    .catalog
                    .get_mut(key)
                    .and_then(|row| row.get_mut("Media"))
                    .and_then(|media| media.get_mut(index))
                    .and_then(Value::as_object_mut)
                {
                    media.insert("_release".to_string(), json!(item.name));
                    media.insert("_group".to_string(), json!(item.release));
                    media.insert("_ids".to_string(), ids);
                    if let Some(placed) = placed {
                        media.insert("_placed".to_string(), placed.clone());
                    }
                }
                changed = true;
            }
        }
        if index == 0 && row.get("_release").and_then(Value::as_str) != Some(item.name.as_str()) {
            if let Some(object) = self.catalog.get_mut(key).and_then(Value::as_object_mut) {
                object.insert("_release".to_string(), json!(item.name));
            }
            changed = true;
        }
        if index == 0 && row.get("_group").and_then(Value::as_str) != Some(item.release.as_str()) {
            if let Some(object) = self.catalog.get_mut(key).and_then(Value::as_object_mut) {
                object.insert("_group".to_string(), json!(item.release));
            }
            changed = true;
        }
        let part = |row: &Value| -> Option<Value> {
            row.get("Media")?.as_array()?.get(index)?.get("Part")?.as_array()?.get(part_at).cloned()
        };
        let current = part(&row).unwrap_or_default();
        let moved = current.get("file").and_then(Value::as_str) != Some(item.file.as_str());
        let resized = item.size > 0 && current.get("size").and_then(Value::as_u64) != Some(item.size);
        // A playlist has no size of its own: the file it replaces had.
        let playlist = is_playlist(&item.path) || is_playlist(&item.file);
        let sizeless = (moved || repathed) && playlist && item.size == 0 && current.get("size").is_some();
        // The details of a file that moved are asked of the first push to bring a probe of it,
        // which may come after the one that moved it.
        let waiting = first && row.pointer(&format!("/Media/{index}/_moved")).is_some();
        let elsewhere = moved || repathed || waiting;
        if first && elsewhere && waiting == item.media_info.is_some() {
            if let Some(media) = self
                .catalog
                .get_mut(key)
                .and_then(|row| row.get_mut("Media"))
                .and_then(|media| media.get_mut(index))
                .and_then(Value::as_object_mut)
            {
                if waiting {
                    media.shift_remove("_moved");
                } else {
                    media.insert("_moved".to_string(), json!(true));
                }
                changed = true;
            }
        }
        if moved || resized || sizeless {
            if let Some(part) = self
                .catalog
                .get_mut(key)
                .and_then(|row| row.get_mut("Media"))
                .and_then(Value::as_array_mut)
                .and_then(|media| media.get_mut(index))
                .and_then(|media| media.get_mut("Part"))
                .and_then(Value::as_array_mut)
                .and_then(|parts| parts.get_mut(part_at))
                .and_then(Value::as_object_mut)
            {
                if moved {
                    part.insert("file".to_string(), json!(item.file));
                }
                if resized {
                    part.insert("size".to_string(), json!(item.size));
                }
                if sizeless {
                    part.shift_remove("size");
                }
            }
            changed = true;
        }
        // Repeated snapshots must enrich existing releases too, not just new or
        // probe-pending rows. Update only this version; preserve its streams,
        // selected tracks, playback state and other versions' chapter timings.
        // ponytail: a Media of several Parts keeps its first Part's chapters; the others' would
        // need offsetting by the Parts before them, and no source sends them yet.
        if let (Some(probe), true) = (&item.media_info, first) {
            if probe.get("chapters").is_some_and(Value::is_array) {
                let chapters = mediainfo::build_chapters(probe,
                    current.get("id").and_then(Value::as_i64).unwrap_or(0));
                if row.pointer(&format!("/Media/{index}/_chapters")) != Some(&chapters) {
                    if let Some(media) = self.catalog.get_mut(key)
                        .and_then(|row| row.get_mut("Media"))
                        .and_then(|media| media.get_mut(index)).and_then(Value::as_object_mut) {
                        media.insert("_chapters".to_string(), chapters);
                        changed = true;
                    }
                }
            }
        }
        if row.get("_probePending").is_some_and(truthy) {
            if let Some(probe) = &item.media_info {
                probed.push((key.to_string(), None, probe.clone()));
                changed = true;
            }
        } else if let (Some(probe), Some(old), true) =
            (&item.media_info, row.pointer(&format!("/Media/{index}")), elsewhere || playlist)
        {
            // A playlist probed with streams at other indexes or of other codecs is another stream
            // under the same id: a Stremio addon's live channel back from another mirror
            // (2026-10-24). The conversion maps tracks by these indexes, so the row takes the new
            // streams; and a scan type newly known on the same layout too, which decides the
            // deinterlace (rex-live-sports reading field_order off the frames, 2026-10-27). So is
            // one of another picture size, and a title its source now plays from another file: a
            // YouTube video set to 360p kept the details of its 1080p playlist (2027-01-02). Only
            // these: a file does not change under its id and path, and building every pushed file's
            // Media to compare would cost each push of a large library.
            let parts = old.get("Part").and_then(Value::as_array).map_or(0, Vec::len);
            let part = old.pointer("/Part/0").cloned().unwrap_or_default();
            let fresh = mediainfo::build_media(
                probe,
                old.get("id").and_then(Value::as_i64).unwrap_or(0),
                part.get("id").and_then(Value::as_i64).unwrap_or(0),
                part.get("key").and_then(Value::as_str).unwrap_or_default(),
                &item.file,
                item.size as i64,
                Some(&extension(&item.file)),
            );
            let other = |field: &str| fresh.get(field) != old.get(field);
            // A Media of several Parts would lose the others: it is not built from one's probe.
            if parts <= 1 && (stream_layout(&fresh) != stream_layout(old) || other("width") || other("height") || elsewhere && other("container")) {
                // The old probe's digest says nothing of the new details.
                if item.probe.is_none() {
                    put(self, "_probe", None);
                }
                probed.push((key.to_string(), part.get("id").and_then(Value::as_i64), probe.clone()));
                changed = true;
            }
        }
        if let Some(display) = &item.display {
            changed |= self.redress(key, display);
        }
        if let Some(channel) = &item.channel {
            if row.get("_channel") != channel.as_ref() {
                if let Some(object) = self.catalog.get_mut(key).and_then(Value::as_object_mut) {
                    match channel {
                        Some(channel) => object.insert("_channel".to_string(), channel.clone()),
                        None => object.shift_remove("_channel"),
                    };
                    changed = true;
                }
            }
        }
        // A Media of several Parts is made again from its Parts on each push of one: one joined
        // before its bitrate was its last Part's (rex-fun's Monk S01E01) takes it then.
        if own_part {
            if let Some(media) = self.catalog.get_mut(key).and_then(|row| row.get_mut("Media")).and_then(|media| media.get_mut(index)).and_then(Value::as_object_mut) {
                let before = media.clone();
                sync_parts(media);
                changed |= *media != before;
            }
        }
        if reorder || (own_part && changed) {
            self.order_versions(key);
        }
        changed
    }

    /// The Part a source's item `id` is on row `key` (its version's), as a JSON pointer.
    pub(super) fn item_part(&self, key: &str, source: &str, id: &str) -> Option<String> {
        let row = self.catalog.get(key)?;
        let (index, part) = item_at(row, source, id)?;
        row.pointer(&format!("/Media/{index}/Part/{part}")).map(|_| format!("/Media/{index}/Part/{part}"))
    }

    /// The streams of the Part a source's item `id` is on row `key`.
    pub(super) fn item_streams(&self, key: &str, source: &str, id: &str) -> Option<std::borrow::Cow<'_, [Value]>> {
        let at = self.item_part(key, source, id)?;
        Some(crate::catalog::part_streams(self.catalog.get(key)?.pointer(&at)?))
    }

    /// The item's sidecar subtitles on its Part, as `wanted` lists them: one whose text was
    /// fetched (`texts`) is written, on the id its path had; one the Part holds stays, its
    /// fields brought up to date; one the Part holds that the list no longer names goes. Other
    /// subtitles -- uploads, search results, embedded tracks -- are never touched. Answers
    /// whether the Part changed.
    fn write_subtitles(&mut self, key: &str, source: &str, id: &str, wanted: &[SourceSubtitle], texts: &HashMap<(&str, &str), String>) -> bool {
        let (Some(at), Some(old)) = (self.item_part(key, source, id), self.item_streams(key, source, id).map(std::borrow::Cow::into_owned)) else {
            return false;
        };
        let path = |stream: &Value| stream.get("_sourceSubtitle").and_then(Value::as_str).map(str::to_string);
        // The stream each entry has now: fresh fields over the Part's own (its selection kept).
        let mut fresh: Vec<(&str, Value)> = Vec::new();
        for subtitle in wanted {
            let had = old.iter().find(|stream| path(stream).as_deref() == Some(subtitle.path.as_str()));
            let text = texts.get(&(id, subtitle.path.as_str())).cloned();
            if text.is_none() && !had.is_some_and(|had| subtitle.kept_by(had)) {
                // Not fetched: a new one waits for a later push, a changed one keeps its old text.
                fresh.extend(had.map(|had| (subtitle.path.as_str(), had.clone())));
                continue;
            }
            let stream_id = had.and_then(|had| had.get("id")?.as_i64()).unwrap_or_else(|| self.mint_subtitle_ids(1));
            let mut merged = had.and_then(Value::as_object).cloned().unwrap_or_default();
            for field in SUBTITLE_FIELDS {
                merged.shift_remove(field);
            }
            // A kept text still says what the stream is (a VobSub's language).
            let text = text.or_else(|| merged.get("_content").and_then(Value::as_str).map(str::to_string));
            merged.extend(subtitle.stream(stream_id, text));
            fresh.push((subtitle.path.as_str(), Value::Object(merged)));
        }
        // In place, so a push that changes nothing leaves the Part as it was; new ones last.
        let mut streams: Vec<Value> = old
            .iter()
            .filter_map(|stream| match path(stream) {
                None => Some(stream.clone()),
                Some(path) => fresh.iter().find(|(of, _)| *of == path).map(|(_, stream)| stream.clone()),
            })
            .collect();
        streams.extend(fresh.iter().filter(|(of, _)| !old.iter().any(|stream| path(stream).as_deref() == Some(*of))).map(|(_, stream)| stream.clone()));
        if streams == old {
            return false;
        }
        let prefs = self.track_prefs.clone();
        let Some(part) = self.catalog.get_mut(key).and_then(|row| row.pointer_mut(&at)).filter(|part| part.is_object()) else {
            return false;
        };
        let packed = part.as_object_mut().is_some_and(crate::catalog::unpack_part);
        part["Stream"] = Value::Array(streams);
        // Selected only as the account's track settings select an embedded track.
        if let Some(prefs) = &prefs {
            mediainfo::select_tracks(part, prefs);
        }
        if packed {
            part.as_object_mut().map(crate::catalog::repack_part);
        }
        info!("FEED {source} {id}: {} sidecar subtitle(s) on {key}", wanted.len());
        true
    }

    /// An item's `collections` on its title: the film's row, or the episode's show. Only what
    /// changed since the source's last list is applied, as a person's `Collection` tag write is
    /// (`join_tag_collection`), so a member a person took out stays out until the source drops
    /// and names that collection again. Answers whether anything changed.
    fn put_collections(&mut self, key: &str, wanted: &[String]) -> bool {
        let Some(row) = self.catalog.get(key).cloned() else { return false };
        let title = match row.get("type").and_then(Value::as_str) {
            Some("movie") => key.to_string(),
            Some("episode") => row.get("grandparentRatingKey").map(string_value).unwrap_or_default(),
            _ => return false,
        };
        let Some(owner) = self.catalog.get(&title).cloned() else { return false };
        let before: Vec<String> = owner
            .get("_feedCollections")
            .and_then(Value::as_array)
            .map(|names| names.iter().map(string_value).collect())
            .unwrap_or_default();
        let has = |names: &[String], name: &str| names.iter().any(|other| other.to_lowercase() == name.to_lowercase());
        if before.len() == wanted.len() && wanted.iter().all(|name| has(&before, name)) {
            return false;
        }
        let section = owner.get("librarySectionID").map(string_value).unwrap_or_default();
        for name in before.iter().filter(|name| !has(wanted, name)) {
            if owner["_curation"].get(name.to_lowercase()).is_some() {
                if let Some(tag) = self.catalog.get_mut(&title)
                    .and_then(|row| row.get_mut("_curation"))
                    .and_then(|tags| tags.get_mut(name.to_lowercase()))
                    .filter(|tag| tag.is_object())
                {
                    tag["managed"] = json!(true);
                }
                continue;
            }
            self.untag_collection_member(&title, name);
            self.leave_tag_collection(&title, &section, name);
        }
        for name in wanted.iter().filter(|name| !has(&before, name)) {
            self.tag_collection_member(&title, name);
            self.join_tag_collection(&title, &owner, &section, name);
        }
        if let Some(object) = self.catalog.get_mut(&title).and_then(Value::as_object_mut) {
            if wanted.is_empty() {
                object.shift_remove("_feedCollections");
            } else {
                object.insert("_feedCollections".to_string(), json!(wanted));
            }
        }
        true
    }

    /// Sync identities from a catalog independently of who supplies their media.
    fn curate(&mut self, source: &str, lists: &[CuratedList]) -> usize {
        // What it sends is kept for the titles that arrive later (`curate_arrivals`). A name a
        // person deleted stays unmade while the source sends it; once it stops, the next time
        // it is made again.
        let deleted: BTreeSet<String> = self.curated.get(source).and_then(|entry| entry["deleted"].as_array())
            .into_iter().flatten().filter_map(Value::as_str)
            .filter(|name| lists.iter().any(|(list, _)| list.to_lowercase() == *name)).map(str::to_string).collect();
        let entry = json!({"lists": if lists.is_empty() { Value::Null } else { json!(lists) }, "deleted": deleted});
        if lists.is_empty() && deleted.is_empty() {
            self.dirty |= self.curated.remove(source).is_some();
        } else if self.curated.get(source) != Some(&entry) {
            self.curated.insert(source.to_string(), entry);
            self.dirty = true;
        }
        let lists: Vec<CuratedList> = lists.iter().filter(|(name, _)| !deleted.contains(&name.to_lowercase())).cloned().collect();
        let lists = lists.as_slice();
        let mut index: HashMap<(String, String), Vec<String>> = HashMap::new();
        let mut before = HashSet::new();
        for row in self.catalog.hot().lazy() {
            let Some(kind @ ("movie" | "show")) = row.get("type").and_then(Field::as_str) else { continue };
            let Some(key) = row.get("ratingKey").map(string_value) else { continue };
            row.with_body(|body| {
                if body.get("_curation").and_then(Value::as_object).into_iter().flat_map(|value| value.values())
                    .any(|tag| tag["owners"].as_array().is_some_and(|owners| owners.iter().any(|owner| owner.as_str() == Some(source)))) {
                    before.insert(key.clone());
                }
                if lists.is_empty() || body.get("deletedAt").is_some() { return; }
                for id in row_external_ids(body) { index.entry((kind.to_string(), id)).or_default().push(key.clone()); }
            });
        }
        let mut desired: HashMap<String, Vec<&str>> = HashMap::new();
        let mut ordered = Vec::new();
        for (name, entries) in lists {
            let mut keys = HashSet::new();
            let mut order = Vec::new();
            for (kind, ids) in entries {
                let matching = ids.iter().find_map(|id| index.get(&(kind.clone(), id.clone())));
                for key in matching.into_iter().flatten() {
                    if keys.insert(key.clone()) {
                        desired.entry(key.clone()).or_default().push(name);
                        order.push(key.clone());
                    }
                }
            }
            ordered.push((name, order));
        }
        let count = desired.len();
        before.extend(desired.keys().cloned());
        for key in before {
            let wanted = desired.get(&key).map(Vec::as_slice).unwrap_or_default();
            self.curate_title(source, &key, wanted);
        }
        for (name, order) in ordered {
            let ranks: HashMap<_, _> = order.iter().enumerate().map(|(index, key)| (key, index)).collect();
            for collection in self.collections.values_mut().filter(|collection| !collection.smart &&
                collection.extra.get("_curationOwner").and_then(Value::as_str) == Some(source) &&
                collection.tag.eq_ignore_ascii_case(name)) {
                let mut members = collection.items.to_vec();
                members.sort_by_key(|key| ranks.get(key).copied().unwrap_or(usize::MAX));
                if members.as_slice() != collection.items.as_slice() {
                    collection.items = members.into();
                    self.dirty = true;
                }
            }
        }
        self.drop_emptied_curations();
        count
    }

    /// A collection a source's curation made goes once nothing is in it, as a list manager
    /// deletes the collections it emptied: one a person made, or edited since it was made
    /// (`curation_fingerprint`), stays.
    fn drop_emptied_curations(&mut self) {
        let emptied: Vec<String> = self.collections.values()
            .filter(|collection| !collection.smart && collection.items.is_empty() && collection.extra.contains_key("_curationOwner")
                && collection.extra.get("_curationMade") == Some(&curation_fingerprint(collection)))
            .map(|collection| collection.id.clone())
            .collect();
        for id in emptied {
            let _ = self.delete_collection(&id);
            self.dirty = true;
        }
    }

    /// A person deleted the collection `name` holding `members`: each source curating it there
    /// makes it no more while it sends it (`curate`). Making a collection of that name again
    /// (`create_collection`) undoes it.
    pub(super) fn curation_deleted(&mut self, name: &str, members: &[String]) {
        let lower = name.to_lowercase();
        let mut owners = BTreeSet::new();
        for key in members {
            let Some(row) = self.catalog.get(key) else { continue };
            owners.extend(row["_curation"][&lower]["owners"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string));
        }
        for owner in owners {
            let entry = self.curated.entry(owner).or_insert_with(|| json!({"lists": null, "deleted": []}));
            let deleted = entry["deleted"].as_array_mut();
            match deleted {
                Some(deleted) if !deleted.iter().any(|known| known.as_str() == Some(&lower)) => deleted.push(json!(lower)),
                Some(_) => {}
                None => entry["deleted"] = json!([lower]),
            }
            self.dirty = true;
        }
    }

    /// A collection named `name` made again: no source keeps it deleted.
    pub(super) fn curation_restored(&mut self, name: &str) {
        let lower = name.to_lowercase();
        for entry in self.curated.values_mut() {
            if let Some(deleted) = entry["deleted"].as_array_mut() {
                let before = deleted.len();
                deleted.retain(|known| known.as_str() != Some(&lower));
                self.dirty |= deleted.len() != before;
            }
        }
    }

    /// The film or show an `extra_for` names: a row of that kind, not deleted, holding one of
    /// the ids.
    fn extra_parent(&self, kind: &str, ids: &[String]) -> Option<String> {
        self.catalog.hot().lazy().find_map(|row| {
            if row.get("type").and_then(Field::as_str) != Some(kind) { return None; }
            row.with_body(|body| (body.get("deletedAt").is_none() && row_external_ids(body).iter().any(|id| ids.contains(id)))
                .then(|| key_of(body)).flatten())
        })
    }

    /// The first film or show library, for an extra whose title's library is the one it joins.
    fn first_playable_library(&self) -> Option<Library> {
        let section = self.catalog.sections.iter().find(|section| matches!(section.get("type").and_then(Field::as_str), Some("movie" | "show")))?;
        let key = string_value(section.get("key").unwrap_or(&Value::Null));
        Some(Library {
            kind: section.get("type").and_then(Value::as_str).unwrap_or_default().to_string(),
            title: string_value(section.get("title").unwrap_or(&Value::Null)),
            language: self.section_language(&key),
            plex: self.plex.clone(),
            key,
        })
    }

    /// The held `extra_for` extras whose title is among `keys` (a push's rows), with the source
    /// that sent each, to be pushed again.
    fn waiting_extras(&self, keys: &HashSet<String>) -> Vec<(Source, Value)> {
        let waiting: Vec<(&String, &Value)> = self.feed_held.iter().filter(|(_, record)| record["_item"].is_object()).collect();
        if waiting.is_empty() || keys.is_empty() {
            return Vec::new();
        }
        let titles: Vec<(String, ExternalIds)> = keys.iter().filter_map(|key| {
            let row = self.catalog.get(key)?;
            let kind = row.get("type").and_then(Value::as_str).filter(|kind| matches!(*kind, "movie" | "show"))?;
            (row.get("deletedAt").is_none()).then(|| (kind.to_string(), row_external_ids(row)))
        }).collect();
        waiting.into_iter().filter_map(|(key, record)| {
            let item = &record["_item"];
            let kind = item["extra_for"]["kind"].as_str()?;
            let ids = external_ids(&item["extra_for"]["ids"]);
            titles.iter().any(|(title, known)| title == kind && known.iter().any(|id| ids.contains(id))).then_some(())?;
            let (source, _) = key.split_once(':')?;
            let source = self.sources.iter().find(|known| known.name == source)?;
            Some(((**source).clone(), item.clone()))
        }).collect()
    }

    /// Titles a push made or changed that a curating source's kept lists name and that hold
    /// none of its collections yet: its lists are applied again, so they join now rather than
    /// at the source's next sync.
    fn curate_arrivals(&mut self, keys: &HashSet<String>) {
        if self.curated.is_empty() || keys.is_empty() {
            return;
        }
        let mut titles = HashSet::new();
        for key in keys {
            let Some(row) = self.catalog.get(key) else { continue };
            let title = match row.get("type").and_then(Value::as_str) {
                Some("movie" | "show") => Some(key.clone()),
                Some("episode") => row.get("grandparentRatingKey").map(string_value),
                Some("season") => row.get("parentRatingKey").map(string_value),
                _ => None,
            };
            titles.extend(title);
        }
        let mut due = Vec::new();
        for (source, entry) in &self.curated {
            let Some(lists) = entry.get("lists").filter(|lists| !lists.is_null()).and_then(|lists| serde_json::from_value::<Vec<CuratedList>>(lists.clone()).ok()) else { continue };
            let wanted: HashSet<(&str, &str)> = lists.iter().flat_map(|(_, entries)| entries.iter()
                .flat_map(|(kind, ids)| ids.iter().map(move |id| (kind.as_str(), id.as_str())))).collect();
            let arrived = titles.iter().any(|key| self.catalog.get(key).is_some_and(|row| {
                let kind = row.get("type").and_then(Value::as_str).unwrap_or_default();
                let joined = row["_curation"].as_object().is_some_and(|tags| tags.values()
                    .any(|tag| tag["owners"].as_array().is_some_and(|owners| owners.iter().any(|owner| owner.as_str() == Some(source)))));
                !joined && row.get("deletedAt").is_none() && row_external_ids(row).iter().any(|id| wanted.contains(&(kind, id.as_str())))
            }));
            if arrived {
                due.push((source.clone(), lists));
            }
        }
        for (source, lists) in due {
            if self.sources.iter().any(|known| known.name == source && known.record["curation"] == json!(true)) {
                self.curate(&source, &lists);
            }
        }
    }

    fn curate_title(&mut self, source: &str, key: &str, wanted: &[&str]) {
        let Some(row) = self.catalog.get(key).cloned() else { return };
        let section = row.get("librarySectionID").map(string_value).unwrap_or_default();
        let tags = |value: &Value, name: &str| value.get("Collection").and_then(Value::as_array).into_iter().flatten()
            .any(|tag| tag.get("tag").and_then(Value::as_str).is_some_and(|tag| tag.eq_ignore_ascii_case(name)));
        let old = row.get("_curation").and_then(Value::as_object).cloned().unwrap_or_default();
        let mut state = old.clone();
        for (lower, existing) in &old {
            if wanted.iter().any(|name| name.to_lowercase() == *lower) { continue; }
            let entry = state.get_mut(lower).expect("state starts from old");
            let Some(owners) = entry.get_mut("owners").and_then(Value::as_array_mut) else { continue };
            owners.retain(|owner| owner.as_str() != Some(source));
            if owners.is_empty() {
                if existing["managed"].as_bool() == Some(true) {
                    let name = existing["name"].as_str().unwrap_or(lower);
                    let from_media = row.get("_feedCollections").and_then(Value::as_array).into_iter().flatten()
                        .any(|tag| tag.as_str().is_some_and(|tag| tag.eq_ignore_ascii_case(name)));
                    if !from_media {
                        self.untag_collection_member(key, name);
                        self.leave_tag_collection(key, &section, name);
                    }
                }
                state.shift_remove(lower);
            }
        }
        for name in wanted {
            let lower = name.to_lowercase();
            if let Some(owners) = state.get_mut(&lower).and_then(|entry| entry.get_mut("owners")).and_then(Value::as_array_mut) {
                if !owners.iter().any(|owner| owner.as_str() == Some(source)) { owners.push(json!(source)); }
                continue;
            }
            let managed = !tags(&row, name);
            if managed {
                let existed = self.collections.values().any(|collection| collection.section == section &&
                    (collection.tag.eq_ignore_ascii_case(name) || collection.title.eq_ignore_ascii_case(name)));
                self.tag_collection_member(key, name);
                self.join_tag_collection(key, &row, &section, name);
                if !existed {
                    if let Some(collection) = self.collections.values_mut().find(|collection| collection.section == section && collection.title.eq_ignore_ascii_case(name)) {
                        collection.prefs.insert("collectionSort".into(), "2".into());
                        collection.extra.insert("_curationOwner".into(), json!(source));
                        let made = curation_fingerprint(collection);
                        collection.extra.insert("_curationMade".into(), made);
                    }
                }
            }
            state.insert(lower, json!({"name": name, "owners": [source], "managed": managed}));
        }
        if state != old {
            if let Some(row) = self.catalog.get_mut(key).and_then(Value::as_object_mut) {
                if state.is_empty() { row.shift_remove("_curation"); }
                else { row.insert("_curation".into(), Value::Object(state)); }
            }
            self.dirty = true;
        }
    }

    /// A later push's `display` over a row nothing identified, its show and its season: each
    /// field it names and a person did not lock (`Field`). Artwork changes are `_poster_url` /
    /// `_art_url`, which `restamp_artwork` mints new paths for; a person's upload stays theirs.
    fn redress(&mut self, key: &str, display: &Map<String, Value>) -> bool {
        let Some(row) = self.catalog.get(key).and_then(Value::as_object).cloned() else {
            return false;
        };
        if !row.get("guid").and_then(Value::as_str).is_some_and(|guid| guid.starts_with("local://")) {
            return false;
        }
        let episode = row.get("type").and_then(Value::as_str) == Some("episode");
        let part = |name: &str| display.get(name).and_then(Value::as_object).cloned().unwrap_or_default();
        let mut leaf = Map::new();
        super::scan::dress(&mut leaf, display, episode);
        // `dress` writes a new leaf's fields; on a placed episode its still is its own poster.
        if episode {
            if let Some(still) = leaf.remove("_art_url") {
                leaf.insert("_poster_url".to_string(), still);
            }
        }
        let mut changed = self.write_display(key, &leaf, Some(Value::Object(display.clone())));
        if episode {
            for (parent, from, fields) in [
                ("grandparentRatingKey", "show", &[("summary", "summary"), ("poster", "_poster_url"), ("art", "_art_url")][..]),
                ("parentRatingKey", "season", &[("summary", "summary"), ("poster", "_poster_url")][..]),
            ] {
                let Some(parent) = row.get(parent).map(string_value) else { continue };
                let given = part(from);
                let values: Map<String, Value> = fields
                    .iter()
                    .filter_map(|(field, target)| Some((target.to_string(), given.get(*field)?.clone())))
                    .collect();
                changed |= self.write_display(&parent, &values, None);
            }
        }
        changed
    }

    /// `values` onto one row, leaving any field a person locked: `title` and `summary` by name,
    /// a date as `originallyAvailableAt`, the poster and background as `thumb` and `art`.
    pub(super) fn write_display(&mut self, key: &str, values: &Map<String, Value>, kept: Option<Value>) -> bool {
        let Some(row) = self.catalog.get(key).and_then(Value::as_object).cloned() else {
            return false;
        };
        fn lock(field: &str) -> &str {
            match field {
                "year" => "originallyAvailableAt",
                "_poster_url" => "thumb",
                "_art_url" => "art",
                other => other,
            }
        }
        let writes: Vec<(String, Value)> = values
            .iter()
            .filter(|(field, value)| {
                // An upload is a person's too, and is no lock: it only names `upload://` (`upload_artwork`).
                let uploaded = row.get(field.as_str()).and_then(Value::as_str).is_some_and(|url| url.starts_with("upload://"));
                !field.starts_with("_show_") && !field.starts_with("_season_") && !uploaded
                    && !super::edit::field_locked(&row, lock(field)) && row.get(field.as_str()) != Some(value)
            })
            .map(|(field, value)| (field.clone(), value.clone()))
            .collect();
        let keep = kept.filter(|kept| row.get("_display") != Some(kept));
        if writes.is_empty() && keep.is_none() {
            return false;
        }
        if let Some(object) = self.catalog.get_mut(key).and_then(Value::as_object_mut) {
            for (field, value) in writes {
                if field == "title" {
                    object.shift_remove("_generatedTitle");
                }
                object.insert(field, value);
            }
            if let Some(kept) = keep {
                object.insert("_display".to_string(), kept);
            }
        }
        true
    }

    /// Whether every release of `row` belongs in `library`: a row of several releases moves only
    /// when all of them do, or it would move with whichever was pushed last. One that does not
    /// stays where it is, said once since the start.
    fn releases_agree(&self, row: &Value, item: &Item, library: &Library) -> bool {
        let agree = self.releases_in(row, item, library);
        if let Some(key) = key_of(row).filter(|key| !agree && first_time(format!("held {key}"))) {
            let here = row.get("librarySectionID").map(string_value).unwrap_or_default();
            info!(
                "FEED {key} stays in {}: its releases sit in folders of different libraries, {} among them",
                self.section_title(&here),
                library.title
            );
        }
        agree
    }

    /// Whether every release of `row` is in a folder `library` holds (`releases_agree`, unsaid).
    fn releases_in(&self, row: &Value, item: &Item, library: &Library) -> bool {
        let all = versions(row);
        all.len() < 2
            || all.iter().all(|(_, _, index)| {
                match (row.pointer(&format!("/Media/{index}/_path")).and_then(Value::as_str), media_file(row, *index)) {
                    (Some(path), Some(file)) => self
                        .feed_library(&Item { path: path.to_string(), file, ..item.clone() })
                        .is_some_and(|found| found.key == library.key),
                    _ => false,
                }
            })
    }

    /// Whether `item`, a version of `row` holding several, is placed as another title than the row:
    /// a film as another film, an episode under another show, when none of the ids it is placed by
    /// (TMDB, IMDb, TVDB) is one the row's title is known by -- the `Guid`s Plex's agent lists for
    /// the film or the episode's show, and the ids the row and its title were identified by. A row
    /// of several is never re-identified by one of its releases, so on fun (2026-12-17) Netflix's
    /// Monster S2E1, grabbed for Digimon S2E1 and placed so, stayed one of six versions of Digimon's
    /// S2E1 once zurg placed it as Monster's: the numbers were the same, and nothing compared the
    /// show. So did Peter Pan.mkv in the 1953 film once placed as the 2003 one. Ids in common keep it:
    /// one title can be several TMDB entries (Monster's Menendez season is TMDB 225634 and its
    /// anthology 113988, both Plex's Monster), and a version that left by its TMDB id alone would join
    /// the same row again on every push.
    fn version_retitled(&self, row: &Value, item: &Item, library: &str) -> bool {
        let wanted = match (row.get("type").and_then(Value::as_str), library) {
            (Some("movie"), "movie") => "movie",
            (Some("episode"), "show") => "show",
            _ => return false,
        };
        if versions(row).len() < 2 {
            return false;
        }
        let Some((kind, _, _)) = super::scan::identified_by(Some(&item.ids), item.placed.as_ref(), library) else {
            return false;
        };
        if kind != wanted {
            return false;
        }
        let pushed: Vec<String> = ["tmdb", "imdb", "tvdb"]
            .iter()
            .filter_map(|field| {
                let id = item.ids.get(*field).map(string_value).filter(|id| !id.is_empty() && id != "0")?;
                Some(format!("{field}://{id}"))
            })
            .collect();
        // The title's own Guids: the film's, or the episode's show's (an episode's are its own and
        // name no show). The identification reports of both name the title as well.
        let title = if wanted == "show" {
            row.get("grandparentRatingKey").map(string_value).and_then(|key| self.catalog.get(&key)).cloned()
        } else {
            Some(row.clone())
        };
        let mut known: HashSet<String> = HashSet::new();
        for guid in title.as_ref().and_then(|title| title.get("Guid")).and_then(Value::as_array).into_iter().flatten() {
            if let Some(id) = guid.get("id").and_then(Value::as_str) {
                known.insert(id.to_string());
            }
        }
        for source in [Some(row), title.as_ref()].into_iter().flatten() {
            if let Some(report) = source.get("_identify").filter(|report| report.is_object()) {
                for field in ["tmdb", "imdb", "tvdb"] {
                    if let Some(id) = report.get(field).filter(|id| !id.is_null()).map(string_value).filter(|id| !id.is_empty()) {
                        known.insert(format!("{field}://{id}"));
                    }
                }
            }
        }
        !known.is_empty() && !pushed.is_empty() && !pushed.iter().any(|id| known.contains(id))
    }

    /// Whether `item`, a version of `row` holding several, leaves it for `library`, the one its
    /// folder picks now: a library of the row's kind other than the row's, which the row's other
    /// releases do not all go to (all of them do, and the row moves whole, `relocate`). A user's
    /// rex (2026-11-05) had folded a film's 2160p and 1080p releases from zurg's `movies` and
    /// `movies_fhd` into one Debrid Movies row before `movies_fhd` was declared REX-1080p Movies;
    /// the row stayed whole where it was, the 1080p version listed there for good and missing
    /// from the library declared for it.
    fn version_strays(&self, row: &Value, item: &Item, library: &Library) -> bool {
        let fits = matches!((row.get("type").and_then(Value::as_str), library.kind.as_str()), (Some("movie"), "movie") | (Some("episode"), "show"));
        fits && versions(row).len() > 1
            && row.get("librarySectionID").map(string_value).as_deref() != Some(library.key.as_str())
            && !self.releases_in(row, item, library)
    }

    /// A row moved to `library` as it is, on its key: its identification, a hand match among
    /// it, its watch state (every account's, kept by key) and its edits stay. An episode goes
    /// under its show's identity there, else under a copy of the show and season it leaves,
    /// which keeps everything a person did to them; those it leaves go once empty.
    fn relocate(&mut self, library: &Library, key: &str) -> bool {
        let Some(mut row) = self.catalog.get(key).cloned() else {
            return false;
        };
        let section_id = library.key.parse::<i64>().map(Value::from).unwrap_or_else(|_| json!(library.key));
        let into = |row: &mut Value| {
            if let Some(object) = row.as_object_mut() {
                object.insert("librarySectionID".to_string(), section_id.clone());
                object.insert("librarySectionTitle".to_string(), json!(library.title));
                object.insert("librarySectionKey".to_string(), json!(format!("/library/sections/{}", library.key)));
            }
        };
        into(&mut row);
        let mut left = Vec::new();
        let mut made = Vec::new();
        if row.get("type").and_then(Value::as_str) == Some("episode") {
            let parent = |field: &str| row.get(field).map(string_value).filter(|key| self.catalog.get(key).is_some());
            let (Some(season), Some(show)) = (parent("parentRatingKey"), parent("grandparentRatingKey")) else {
                return false;
            };
            let identity = self.catalog.get(&show).and_then(|row| row.get("_identity")).filter(|value| !value.is_null()).cloned();
            let there = identity.and_then(|identity| {
                self.catalog
                    .find_where(|row| {
                        row.get("type").and_then(Field::as_str) == Some("show")
                            && string_value(row.get("librarySectionID").unwrap_or(Field::Null)) == library.key
                            && row.get("_identity") == Some(Field::from(&identity))
                    })
                    .and_then(key_of)
            });
            let index = self.catalog.get(&season).and_then(|row| row.get("index")).cloned();
            let mut keys = HashMap::new();
            let new_show = match there {
                Some(found) => found,
                None => self.mint_key(),
            };
            keys.insert(show.clone(), new_show.clone());
            let new_season = self
                .catalog
                .find_where(|row| {
                    row.get("type").and_then(Field::as_str) == Some("season")
                        && row.get("parentRatingKey").map(string_value).as_deref() == Some(new_show.as_str())
                        && row.get("index") == index.as_ref().map(Field::from)
                })
                .and_then(key_of)
                .unwrap_or_else(|| self.mint_key());
            keys.insert(season.clone(), new_season.clone());
            // A show or season not there yet is the one left, copied onto a new key.
            for (old, new) in [(&show, &new_show), (&season, &new_season)] {
                if self.catalog.get(new).is_some() {
                    self.carry_edits(old, new);
                    continue;
                }
                let mut copy = vec![self.catalog.get(old).cloned().unwrap_or_default()];
                super::scan::rekey(&mut copy, &keys);
                let mut copy = copy.remove(0);
                into(&mut copy);
                super::agent_extras::forget_extras(&mut copy);
                if copy.get("guid").and_then(Value::as_str) == Some(format!("local://{old}").as_str()) {
                    copy["guid"] = json!(format!("local://{new}"));
                }
                self.catalog.add(copy);
                if let Some(edits) = self.edits.get(old.as_str()).cloned() {
                    self.edits.insert(new.clone(), edits);
                }
                self.carry_collections(new);
                made.push(new.clone());
            }
            let mut moved = vec![row];
            super::scan::rekey(&mut moved, &keys);
            row = moved.remove(0);
            left = vec![season, show];
        }
        if let Some(slot) = self.catalog.get_mut(key) {
            *slot = row;
        }
        self.inherit_parents(key);
        for parent in &left {
            self.drop_if_empty(parent);
        }
        for created in &made {
            self.push_created_frames(created);
        }
        if let Some(row) = self.catalog.get(key).cloned() {
            self.push_timeline_entry(&row, 5, None, None, None, None);
        }
        info!("FEED moved {key} to {} as it was", library.title);
        true
    }

    /// What a person changed on a show or season, carried to the one its episodes moved to:
    /// each field of its edit record the target has no edit of its own for (titles, sort
    /// title, summary, labels, collections, locks), and the artwork they picked or uploaded
    /// unless the target's own is locked.
    fn carry_edits(&mut self, from: &str, to: &str) {
        let (Some(old), Some(mut row)) = (self.catalog.get(from).cloned(), self.catalog.get(to).cloned()) else {
            return;
        };
        let theirs = self.edits.get(to).cloned().unwrap_or_default();
        let carried: Map<String, Value> =
            self.edits.get(from).into_iter().flatten().filter(|(field, _)| !theirs.contains_key(*field)).map(|(f, v)| (f.clone(), v.clone())).collect();
        let Some(object) = row.as_object_mut() else {
            return;
        };
        let locked = |row: &Map<String, Value>, field: &str| super::edit::field_locked(row, field);
        let own = object.clone();
        for (field, value) in &carried {
            if field == "Field" {
                // Locks join the target's own, which a picked poster's lock is among.
                let mut locks = object.get("Field").and_then(Value::as_array).cloned().unwrap_or_default();
                for lock in value.as_array().into_iter().flatten() {
                    if !locks.iter().any(|known| known.get("name") == lock.get("name")) {
                        locks.push(lock.clone());
                    }
                }
                object.insert(field.clone(), Value::Array(locks));
            } else if value.is_null() {
                object.shift_remove(field);
            } else {
                object.insert(field.clone(), value.clone());
            }
        }
        let mut artwork = false;
        for (field, private) in [("thumb", "_poster_url"), ("art", "_art_url")] {
            if !old.as_object().is_some_and(|old| locked(old, field)) || locked(&own, field) {
                continue;
            }
            match old.get(private) {
                Some(value) => object.insert(private.to_string(), value.clone()),
                None => object.shift_remove(private),
            };
            object.insert(field.to_string(), json!(format!("/library/metadata/{to}/{field}/{}", now())));
            let mut locks = object.get("Field").and_then(Value::as_array).cloned().unwrap_or_default();
            locks.retain(|lock| lock.get("name").and_then(Value::as_str) != Some(field));
            locks.push(json!({"locked": true, "name": field}));
            object.insert("Field".to_string(), Value::Array(locks));
            if let Some(uploads) = old.get("_uploads") {
                object.insert("_uploads".to_string(), uploads.clone());
            }
            artwork = true;
        }
        if carried.is_empty() && !artwork {
            return;
        }
        let written: HashSet<String> = carried.keys().cloned().collect();
        if let Some(slot) = self.catalog.get_mut(to) {
            *slot = row.clone();
        }
        self.edits.entry(to.to_string()).or_default().extend(carried);
        self.follow_parent(&row, &written);
        if written.contains("Collection") {
            self.carry_collections(to);
        }
        if artwork {
            self.cascade_artwork_from(to);
        }
    }

    /// The collections of its new library a moved show or season was a member of by name: a
    /// collection is one library's, so the one it was in stays behind.
    fn carry_collections(&mut self, to: &str) {
        let Some(row) = self.catalog.get(to) else {
            return;
        };
        let section = row.get("librarySectionID").map(string_value).unwrap_or_default();
        let titles: Vec<String> = row
            .get("Collection")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|tag| tag.get("tag").and_then(Value::as_str).map(str::to_lowercase))
            .collect();
        for collection in self.collections.values_mut() {
            let tag = if collection.tag.is_empty() { &collection.title } else { &collection.tag };
            if collection.section == section && titles.contains(&tag.to_lowercase()) && !collection.items.contains(to) {
                collection.items.push(to.to_string());
                collection.extra.shift_remove("_frozenCounts");
            }
        }
    }

    /// A corrected source label is not identification. Known release fallbacks may follow
    /// it; an agent title needs a title-bearing answer from that very same guid.
    fn refresh_source_title(&mut self, key: &str, item: &Item, arrival: &Arrival) -> bool {
        let Some(leaf) = self.catalog.get(key).cloned() else { return false };
        if self.matched_by_hand(&leaf) { return false; }
        let show = leaf.get("grandparentRatingKey").map(string_value);
        let target = show.as_deref().unwrap_or(key);
        let Some(old) = self.catalog.get(target).cloned() else { return false };
        let Some(object) = old.as_object() else { return false };
        if super::edit::field_locked(object, "title") || self.edits.get(target).is_some_and(|fields| fields.contains_key("title")) {
            return false;
        }
        let meta = arrival.meta.as_ref();
        let local_identity = old.get("_identity").and_then(Value::as_str).is_some_and(|identity| identity.starts_with("title:"));
        let source_title = old.get("_titleGuid").is_some_and(Value::is_null)
            || old.get("guid").and_then(Value::as_str).is_some_and(|guid| guid.starts_with("local://"))
                && (local_identity || leaf.get("_identify").is_some_and(|report| report.get("plex").is_some_and(Value::is_null)));
        let guid_field = if show.is_some() { "_show_titleGuid" } else { "_titleGuid" };
        let title_field = if show.is_some() { "_show_title" } else { "title" };
        let authoritative = meta
            .filter(|meta| meta.get(guid_field).and_then(Field::as_str).is_some() && meta.get(guid_field) == old.get("guid").map(Field::from))
            .and_then(|meta| meta.get(title_field)).cloned();
        let (title, metadata_title) = if let Some(title) = authoritative {
            (title, true)
        } else {
            if !source_title || versions(&leaf).len() > 1
                || old.get("title").and_then(Value::as_str) != leaf.get("_release").and_then(Value::as_str)
            {
                return false;
            }
            (json!(item.name), false)
        };
        let owner = if metadata_title { old.get("guid").cloned().unwrap_or(Value::Null) } else { Value::Null };
        let mut changed = old.get("title") != Some(&title) || old.get("_titleGuid") != Some(&owner);
        if let Some(row) = self.catalog.get_mut(target).and_then(Value::as_object_mut) {
            row.insert("title".to_string(), title);
            row.insert("_titleGuid".to_string(), owner);
            super::edit::derive_title_sort(row);
        }
        if !metadata_title {
            let identity = if local_identity {
                json!(format!("title:{}", crate::hierarchy::fold_title(&item.name).to_lowercase()))
            } else {
                old.get("_identity").cloned().unwrap_or(Value::Null)
            };
            let mut keys: Vec<String> = show.as_deref().map(|show| self.leaves(show).iter().filter_map(key_of).collect()).unwrap_or_default();
            keys.push(target.to_string());
            for key in keys {
                if let Some(row) = self.catalog.get_mut(&key).and_then(Value::as_object_mut) {
                    if row.get("_identity") == old.get("_identity") {
                        changed |= row.get("_identity") != Some(&identity);
                        row.insert("_identity".to_string(), identity.clone());
                        if show.is_some() && key != target {
                            row.insert("_tmdb_id".to_string(), identity.clone());
                            row.insert("_show_title".to_string(), json!(item.name));
                        }
                    }
                    if row.get("_source").and_then(Value::as_str) == leaf.get("_source").and_then(Value::as_str)
                        && row.get("_release") == leaf.get("_release")
                    {
                        row.insert("_release".to_string(), json!(item.name));
                    }
                }
            }
        }
        if changed {
            if let Some(row) = self.catalog.get(target).cloned() {
                self.follow_parent(&row, &HashSet::from(["title".to_string()]));
                self.push_timeline_entry(&row, 5, None, None, None, None);
            }
        }
        changed
    }

    /// A row whose source now names it by an id it was not identified by: identified
    /// again on the same ratingKey. A movie is rewritten in place; an episode is placed
    /// under the show its new identity names, and the show and season it leaves go when
    /// they are left empty. What a person did to the row stays (`IDENTITY_FIELDS`).
    fn reidentify(&mut self, library: &Library, key: &str, arrival: Arrival, moving: &HashMap<String, String>) -> bool {
        let Some(old) = self.catalog.get(key).cloned() else {
            return false;
        };
        let meta = arrival.meta.clone().unwrap_or_default();
        // A row whose id still names nothing gets no guid from identification and keeps
        // its own: nothing changed, so it is not placed again on every push -- unless its
        // library changed, or the same identity now brings artwork its tile lacks (TMDB had
        // no poster yet for Camp CrunchLabs when the production rex first asked, 2026-10-12).
        let guid = meta.get("guid").or(old.get("guid").filter(|guid| guid.as_str().is_some_and(|guid| guid.starts_with("local://"))));
        let moved = old.get("librarySectionID").map(string_value).as_deref() != Some(library.key.as_str());
        let has = |row: Option<&Value>, field: &str| {
            row.and_then(|row| row.get(field)).is_some_and(|value| !value.is_null() && value.as_str() != Some(""))
        };
        let parent = |field: &str| old.get(field).map(string_value).and_then(|key| self.catalog.get(&key));
        // An identification that names nothing takes no title away: since a name alone is no
        // longer searched (2026-10-17), the start's retry found nothing for the rows the name
        // search had named, and placed Wallace & Gromit's episodes off their show.
        let named = |row: Option<&Value>| {
            row.and_then(|row| row.get("guid")).and_then(Value::as_str).is_some_and(|guid| !guid.starts_with("local://"))
        };
        // A show its source names itself is a placement, though it names nothing at Plex's agent:
        // One Pace's episodes stayed under One Piece, which Plex named (2026-11-09).
        let source_named = super::scan::source_named(arrival.extra.get("_ids").and_then(Value::as_object), arrival.extra.get("_placed"), &library.kind);
        if !meta.contains_key("_identity") && !source_named && !moved && (named(Some(&old)) || named(parent("grandparentRatingKey"))) {
            return false;
        }
        let brought = Value::Object(meta.clone());
        // A show's poster draws its seasons' too, but only the episodes that brought it would
        // place their season again: Wallace & Gromit's Specials stayed blank in a rehearsal
        // on the production rex's rows once Season 1's episodes had given the show Plex's poster.
        let gains_art = if old.get("type").and_then(Value::as_str) == Some("episode") {
            (!has(parent("grandparentRatingKey"), "_poster_url") || !has(parent("parentRatingKey"), "_poster_url"))
                && (has(Some(&brought), "_show_poster") || has(Some(&brought), "_season_poster"))
        } else {
            !has(Some(&old), "_poster_url") && has(Some(&brought), "_poster_url")
        };
        // An episode its source placed on other numbers than it sits on moves there: re-identification
        // only ever compared ids, so a placement arriving with the same ids moved nothing.
        let here = (old.get("parentIndex").and_then(Value::as_i64), old.get("index").and_then(Value::as_i64));
        let renumbered = old.get("type").and_then(Value::as_str) == Some("episode")
            && library.kind == "show"
            && arrival.numbers.is_some_and(|(season, episode)| here != (Some(season), Some(episode)));
        if meta.get("_identity") == old.get("_identity") && guid == old.get("guid") && !moved && !gains_art && !renumbered {
            return false;
        }
        let Some(mut leaf) = self.leaf_for(library, &arrival, Some(key.to_string())) else {
            return false;
        };
        // Every field a person locked keeps their value, as a push's own update keeps it (a
        // locked title stayed only until a push re-identified the row, which the retry of a placed
        // row Plex had no episode for did on every push).
        if let Some(row) = old.as_object() {
            let locked: Vec<String> = row.get("Field").and_then(Value::as_array).into_iter().flatten()
                .filter_map(|entry| entry.get("name").and_then(Value::as_str).map(str::to_string))
                .filter(|field| super::edit::field_locked(row, field))
                .collect();
            for field in locked {
                if let Some(value) = row.get(&field) {
                    leaf[field.as_str()] = value.clone();
                }
            }
        }
        let pending = old.get("_probePending").is_some_and(truthy);
        if !pending {
            // The file is the same file: its Media, ids and part URL stay.
            for field in ["Media", "duration"] {
                if let Some(value) = old.get(field) {
                    leaf[field] = value.clone();
                }
            }
            if let Some(object) = leaf.as_object_mut() {
                object.shift_remove("_probePending");
            }
        }
        if let Some(added) = old.get("addedAt") {
            leaf["addedAt"] = added.clone();
        }
        let (season, show) = (
            old.get("parentRatingKey").map(string_value),
            old.get("grandparentRatingKey").map(string_value),
        );
        let old_was_movie = old.get("type").and_then(Value::as_str) == Some("movie");
        let old_parent_key = if old_was_movie { Some(key.to_string()) } else { show.clone() };
        let old_parent_guid = old_parent_key.as_deref().and_then(|k| self.catalog.get(k)).and_then(|r| r.get("guid")).cloned();
        if let Some(show) = show.as_deref() {
            self.reidentify_show(library, show, &leaf, moving);
        }
        self.catalog.remove(key);
        self.place_leaves(library, vec![leaf], &HashSet::from([key.to_string()]), true);
        if let Some(row) = self.catalog.get_mut(key).and_then(Value::as_object_mut) {
            for (field, value) in old.as_object().into_iter().flatten() {
                let placed = field.starts_with("parent") || field.starts_with("grandparent") || field.starts_with("librarySection");
                if !placed && !IDENTITY_FIELDS.contains(&field.as_str()) && !row.contains_key(field) {
                    row.insert(field.clone(), value.clone());
                }
            }
            // The row's own source fields stay its first Media's, as the Media stayed: re-identified
            // by an episode's second Part, the row read that Part's id and path beside the first's file.
            if let Some(first) = row.get("Media").and_then(|media| media.get(0)).filter(|media| media.get("_sid").is_some()).cloned() {
                for field in ["_source", "_sid", "_path", "_part"] {
                    match first.get(field) {
                        Some(value) => row.insert(field.to_string(), value.clone()),
                        None => row.shift_remove(field),
                    };
                }
            }
        }
        if old_was_movie && library.kind == "show" {
            self.remove_clips(key, true);
        }
        let parent_key = if library.kind == "show" {
            self.catalog.get(key).and_then(|row| row.get("grandparentRatingKey")).map(string_value)
        } else {
            Some(key.to_string())
        };
        // The agent's extras are the old title's: dropped, and asked for the new one on its next open.
        if let Some(parent_key) = parent_key.filter(|k| !k.is_empty()) {
            if old_parent_key.as_deref() == Some(parent_key.as_str())
                && old_parent_guid.as_ref() != self.catalog.get(&parent_key).and_then(|row| row.get("guid"))
            {
                self.remove_clips(&parent_key, true);
            }
        }
        // The show its last episode left is the show that episode is in now, as one re-identified
        // in place is (`reidentify_show`): its lists follow, and its season's. Two shows of one
        // story made one dropped the collection the first was in (Monster's, 2027-01-01).
        let mut merged = HashMap::new();
        for (left, field) in [(&season, "parentRatingKey"), (&show, "grandparentRatingKey")] {
            let (Some(left), Some(row)) = (left, self.catalog.get(key)) else { continue };
            let there = |field: &str| row.get(field).map(string_value).filter(|key| !key.is_empty());
            if let Some(to) = there(field).filter(|to| to != left && there("grandparentRatingKey") != show) {
                if self.leaves_refs(left).is_empty() {
                    merged.insert(left.clone(), to);
                }
            }
        }
        if !merged.is_empty() {
            self.carry_lists(&merged);
            self.carry_views(&merged, &HashMap::new());
        }
        for parent in [season, show].into_iter().flatten() {
            self.drop_if_empty(&parent);
        }
        if let Some(row) = self.catalog.get(key).cloned() {
            self.push_timeline_entry(&row, 5, None, None, None, None);
        }
        info!(
            "FEED re-identified {key}: {} -> {}",
            old.get("_identity").map(string_value).unwrap_or_default(),
            meta.get("_identity").map(string_value).unwrap_or_default()
        );
        true
    }

    /// zurg's matcher keeps the SHOW's key for an episode's release, so a show whose
    /// episodes all move to one new identity, which no other show here has, is that show
    /// re-identified: it takes the new identity's fields on its own key (its seasons keep
    /// theirs, found again by index), as Fix Match re-identifies a show in place.
    fn reidentify_show(&mut self, library: &Library, show: &str, leaf: &Value, moving: &HashMap<String, String>) {
        let Some(identity) = leaf.get("_identity").map(string_value) else {
            return;
        };
        // Another show, not this one: a show placed before Plex's agent could name it already holds
        // the identity its episodes are named by again, and found itself here, so the 7,035 releases
        // a sponsor's rex took before its claim left every show on its release name (2026-10-24).
        let taken = self.catalog.hot().lazy().any(|row| {
            key_of(&row).as_deref() != Some(show)
                && row.get("type").and_then(Field::as_str) == Some("show")
                && string_value(row.get("librarySectionID").unwrap_or(Field::Null)) == library.key
                && row.get("_identity").map(string_value).as_deref() == Some(identity.as_str())
        });
        let leaves = self.leaves(show);
        let all = !leaves.is_empty()
            && leaves.iter().all(|row| key_of(row).and_then(|key| moving.get(&key)) == Some(&identity));
        if taken || !all {
            return;
        }
        let built = crate::hierarchy::build(vec![leaf.clone()]);
        let Some(fresh) = built.iter().find(|row| row.get("type").and_then(Field::as_str) == Some("show")) else {
            return;
        };
        if let Some(row) = self.catalog.get_mut(show).and_then(Value::as_object_mut) {
            for field in [
                "title", "summary", "year", "guid", "Guid", "contentRating", "studio", "Genre", "Country",
                "Role", "rating", "audienceRating", "audienceRatingImage", "Rating", "tagline", "_poster_url", "_art_url", "_titleGuid",
                "Network", "originalTitle", "_theme_url", "_clearLogo_url", "_squareArt_url", "_described",
            ] {
                match fresh.get(field).filter(|value| field == "_titleGuid" || !value.is_null()) {
                    Some(value) => {
                        row.insert(field.to_string(), value.clone());
                    }
                    None => {
                        row.shift_remove(field);
                    }
                }
            }
            row.insert("_identity".to_string(), json!(identity));
            // A show nobody identified has the local agent's guid on its own key; `build`
            // copied the episode's up.
            if row.get("guid").and_then(Value::as_str).is_none_or(|guid| guid.starts_with("local://")) {
                row.insert("guid".to_string(), json!(format!("local://{show}")));
            }
        }
        info!("FEED re-identified show {show} in place -> {identity}");
    }

    /// Rows a source pushed that are one title (`version_slot`) made one row holding each
    /// release as a Media, as a real PMS's scanner and agent make several files of one movie
    /// one item. The row someone watched survives, else one not in the trash, else the oldest;
    /// a row in the trash brings no Media, its files being gone. `only` limits it to slots
    /// holding one of those keys. Answers the keys folded away.
    /// `unannounced`: rows no client has heard of, folded without a `deleted` frame.
    pub(super) fn fold_versions(&mut self, only: Option<&HashSet<String>>, unannounced: &HashSet<String>) -> HashMap<String, String> {
        // (unwatched, trashed, key): the row someone watched survives, else one not in the trash.
        let mut slots: BTreeMap<String, Vec<(bool, bool, i64, String)>> = BTreeMap::new();
        if only.is_some_and(HashSet::is_empty) {
            return HashMap::new();
        }
        let hot = self.catalog.hot();
        let mut visit = |row: crate::hotrow::Lazy<'_, '_>| {
            if let (Some(slot), Some(key)) = (version_slot(&row), key_of(&row)) {
                let watched = ["viewCount", "viewOffset", "lastViewedAt", "userRating"].iter().any(|field| row.get(*field).is_some_and(truthy));
                slots.entry(slot).or_default().push((!watched, row.get("deletedAt").is_some(), key.parse().unwrap_or(i64::MAX), key));
            }
        };
        // A movie shares its guid with every possible sibling. An episode
        // shares its parent, even when two releases have different guids.
        // Narrow the candidates first, then apply the exact same slot and
        // survivor rules as the startup pass. Read each season only once.
        if let Some(keys) = only {
            use crate::catalog::By;
            let mut movies = HashSet::new();
            let mut seasons = HashSet::new();
            let mut parentless = false;
            for key in keys {
                let Some(row) = self.catalog.by_id.get(key).and_then(|pos| hot.at(*pos)) else { continue };
                match row.get("type").and_then(Field::as_str) {
                    Some("movie") => {
                        if let Some(guid) = row.get("guid").and_then(Field::as_str) {
                            movies.insert(guid.to_string());
                        }
                    }
                    Some("episode") => {
                        let parent = row.get("parentRatingKey").map(string_value).unwrap_or_default();
                        if parent.is_empty() {
                            parentless = true;
                        } else {
                            seasons.insert(parent);
                        }
                    }
                    _ => {}
                }
            }
            for guid in movies {
                for row in hot.lazy_by(By::Guid, &guid) {
                    if row.get("type").and_then(Field::as_str) == Some("movie") {
                        visit(row);
                    }
                }
            }
            if parentless {
                // Older catalogs can lack the parent lookup altogether.
                for row in hot.lazy() {
                    if row.get("type").and_then(Field::as_str) == Some("episode") {
                        visit(row);
                    }
                }
            } else {
                for parent in seasons {
                    for row in hot.lazy_by(By::Parent, &parent) {
                        if row.get("type").and_then(Field::as_str) == Some("episode") {
                            visit(row);
                        }
                    }
                }
            }
        } else {
            hot.lazy().for_each(visit);
        }
        let mut folded = HashMap::new();
        let mut gone = Vec::new();
        let mut untrash = Vec::new();
        // Files made Parts of one Media: where each row's own start in it (`carry_views`).
        let mut starts: HashMap<String, Vec<(i64, Option<i64>)>> = HashMap::new();
        for (_, pending) in slots {
            // Rows in the trash are folded only into what is there: their files are gone.
            if pending.len() < 2 || pending.iter().all(|row| row.1) || only.is_some_and(|only| !pending.iter().any(|row| only.contains(&row.3))) {
                continue;
            }
            // In rounds: episodes the survivor cannot take -- another file of one of its releases --
            // that Plex's agent names as one episode fold into one another, beside it. On fun
            // (2026-12-18) Animaniacs' S1E66 slot held a local row of the three Jockey for Position
            // files (placed on ids Plex lists for no episode, so on their numbers) beside three rows of
            // You Risk Your Life, one release each: that row survived, every other was another file of
            // one of its releases, and the three were never folded into one another. Only a guid an
            // agent gave says two such files are one episode: a release's other files are not.
            let mut rounds = vec![pending];
            while let Some(mut rows) = rounds.pop() {
                if rows.len() < 2 || rows.iter().all(|row| row.1) {
                    continue;
                }
                rows.sort();
                let mut deferred: Vec<_> = Vec::new();
                let (survivor, revived) = (rows[0].3.clone(), rows[0].1);
                let Some(first) = self.catalog.get(&survivor).cloned() else {
                    continue;
                };
                let mut releases = release_files(&first);
                let mut media = if revived { Vec::new() } else { tagged_media(&first) };
                let mut emptied = false;
                let mut joined = false;
                let mut taken = vec![first.clone()];
                for entry in &rows[1..] {
                    let (_, trashed, _, other) = entry;
                    let Some(row) = self.catalog.get(other).cloned() else {
                        continue;
                    };
                    let theirs = release_files(&row);
                    if !trashed && join_parts(&mut media, &tagged_media(&row)) {
                        joined = true;
                        info!("FEED folded {other} into {survivor} as another part");
                    } else if theirs.iter().any(|(release, file)| releases.iter().any(|(held, name)| held == release && name != file)) {
                        deferred.push(entry.clone());
                        continue;
                    } else {
                        // A save stopped between the survivor's write and the others' deletes
                        // brings an absorbed row back: its release is already a Media here.
                        let held: HashSet<(String, String)> = media.iter().filter_map(media_release).collect();
                        if !trashed {
                            media.extend(tagged_media(&row).into_iter().filter(|version| media_release(version).is_none_or(|release| !held.contains(&release))));
                        }
                        emptied |= *trashed;
                        info!("FEED folded {other} into {survivor} as another version");
                    }
                    releases.extend(theirs);
                    folded.insert(other.clone(), survivor.clone());
                    taken.push(row.clone());
                    gone.push(row);
                }
                if joined {
                    starts.extend(taken.iter().filter_map(|row| Some((key_of(row)?, part_starts(&media, row)))));
                }
                // A row in the trash that another release of its episode joins leaves it with that
                // release's files, as a real PMS's item takes a new file of its episode: Freakazoid's
                // S1E1 and S1E2 were trashed when zurg stopped naming their archives' members, and a
                // release of them coming later would have been a row beside them.
                if !(revived && media.is_empty()) {
                    if let Some(object) = self.catalog.get_mut(&survivor).and_then(Value::as_object_mut) {
                        if revived || joined {
                            take_release(object, &media[0]);
                            if let Some(duration) = media[0].get("duration") {
                                object.insert("duration".to_string(), duration.clone());
                            }
                        }
                        object.insert("Media".to_string(), Value::Array(media));
                    }
                    if revived || emptied {
                        untrash.push(survivor.clone());
                    }
                }
                self.order_versions(&survivor);
                if let Some(row) = self.catalog.get(&survivor).cloned() {
                    self.push_timeline_entry(&row, 5, None, None, None, None);
                }
                let mut episodes: HashMap<String, Vec<_>> = HashMap::new();
                for entry in deferred {
                    let Some(row) = self.catalog.get(&entry.3).cloned() else {
                        continue;
                    };
                    let guid = row.get("guid").and_then(Value::as_str).unwrap_or_default();
                    if row.get("type").and_then(Value::as_str) != Some("episode") || guid.is_empty() || guid.starts_with("local://") {
                        continue;
                    }
                    let guid = Some(guid.to_string());
                    if let Some(guid) = guid {
                        episodes.entry(guid).or_default().push(entry);
                    }
                }
                rounds.extend(episodes.into_values());
            }
        }
        if folded.is_empty() {
            return folded;
        }
        // Movies and episodes have no rows beneath them: retired the way `retire_row`
        // retires one, with one reindex for them all rather than one each.
        for (key, survivor) in &folded {
            self.remove_clips(key, true);
            let source_clips: Vec<String> = self.extras_of(key).into_iter().filter_map(key_of).collect();
            if !source_clips.is_empty() {
                let parent_art = self.catalog.get(survivor).and_then(|row| row.get("art")).cloned();
                let parent_section = self.catalog.get(survivor).and_then(|row| row.get("librarySectionID")).cloned();
                for clip_key in source_clips {
                    if let Some(clip) = self.catalog.get_mut(&clip_key).and_then(Value::as_object_mut) {
                        clip.insert("_parentRatingKey".to_string(), json!(survivor));
                        if let Some(art) = &parent_art {
                            clip.insert("art".to_string(), art.clone());
                        }
                        if let Some(section) = &parent_section {
                            clip.insert("_librarySectionID".to_string(), section.clone());
                        }
                    }
                }
                self.refresh_primary_extra(survivor);
            }
        }
        self.carry_lists(&folded);
        self.carry_views(&folded, &starts);
        let folded_keys: HashSet<String> = folded.keys().cloned().collect();
        self.catalog.remove_many(&folded_keys);
        // Once the trashed rows are gone, their season and show leave the trash with them.
        for key in &untrash {
            self.untrash_row(key);
        }
        for row in &gone {
            if let Some(key) = key_of(row) {
                self.forget_row(&key);
            }
            if key_of(row).is_none_or(|key| !unannounced.contains(&key)) {
                self.push_timeline_entry(row, 9, Some("deleted"), None, None, None);
            }
        }
        self.drop_from_queues(&folded_keys.into_iter().collect::<Vec<_>>());
        self.dirty = true;
        folded
    }

    /// One release of a row holding several gone: its Media dropped, the row's own
    /// source fields its new first Media's. Answers false for a row of one release.
    pub(super) fn drop_version(&mut self, key: &str, source: &str, sid: &str) -> bool {
        self.settle_playlists(key);
        let Some(row) = self.catalog.get(key) else {
            return false;
        };
        // One Part of a Media of several: that Part goes, its Media the rest of the episode.
        if let Some((index, part)) = item_at(row, source, sid).filter(|(index, _)| {
            row.pointer(&format!("/Media/{index}/Part")).and_then(Value::as_array).is_some_and(|parts| parts.len() > 1)
        }) {
            if let Some(id) = row.pointer(&format!("/Media/{index}/Part/{part}/id")).map(string_value) {
                self.remove_part_analysis(key, &id);
            }
            if let Some(object) = self.catalog.get_mut(key).and_then(Value::as_object_mut) {
                if let Some(media) = object.get_mut("Media").and_then(|media| media.get_mut(index)).and_then(Value::as_object_mut) {
                    if let Some(parts) = media.get_mut("Part").and_then(Value::as_array_mut) {
                        parts.remove(part);
                    }
                    sync_parts(media);
                }
                let first = object.get("Media").and_then(|media| media.get(0)).cloned().unwrap_or_default();
                if index == 0 {
                    name_by_release(object, &first);
                    if let Some(duration) = first.get("duration") {
                        object.insert("duration".to_string(), duration.clone());
                    }
                }
            }
            self.order_versions(key);
            if let Some(row) = self.catalog.get(key).cloned() {
                self.push_timeline_entry(&row, 5, None, None, None, None);
            }
            info!("FEED {source} dropped part {sid} from {key}");
            return true;
        }
        let all = versions(row);
        let Some(index) = all.iter().find(|(of, id, _)| of == source && id == sid).map(|(_, _, index)| *index).filter(|_| all.len() > 1) else {
            return false;
        };
        self.remove_media_analysis(key, index);
        if let Some(object) = self.catalog.get_mut(key).and_then(Value::as_object_mut) {
            if let Some(media) = object.get_mut("Media").and_then(Value::as_array_mut) {
                media.remove(index);
            }
            let first = object.get("Media").and_then(|media| media.get(0)).cloned().unwrap_or_default();
            name_by_release(object, &first);
            if let Some(duration) = first.get("duration") {
                object.insert("duration".to_string(), duration.clone());
            }
        }
        self.order_versions(key);
        if let Some(row) = self.catalog.get(key).cloned() {
            self.push_timeline_entry(&row, 5, None, None, None, None);
        }
        info!("FEED {source} dropped {sid} from {key}");
        true
    }

    /// Complete versions first. Plex reports the first duration even on
    /// a decision for a longer version, then rejects progress past it. Among
    /// equally complete episodes put the longest first. Keep movie editions,
    /// partial files and ties in source order. The row's own source
    /// fields and duration its new first Media's. Answers whether they moved.
    pub(super) fn order_versions(&mut self, key: &str) -> bool {
        let Some(row) = self.catalog.get(key) else { return false };
        let mut media = tagged_media(row);
        let episode = row.get("type").and_then(Value::as_str) == Some("episode");
        let rank = |media: &Value| {
            let class = completeness(media);
            let duration = if episode && class <= 1 {
                media.get("duration").and_then(Value::as_u64).unwrap_or(0)
            } else {
                0
            };
            (class, std::cmp::Reverse(duration))
        };
        if media.windows(2).all(|pair| rank(&pair[0]) <= rank(&pair[1])) {
            return false;
        }
        media.sort_by_key(rank);
        if let Some(object) = self.catalog.get_mut(key).and_then(Value::as_object_mut) {
            take_release(object, &media[0]);
            if let Some(duration) = media[0].get("duration") {
                object.insert("duration".to_string(), duration.clone());
            }
            object.insert("Media".to_string(), Value::Array(media));
        }
        true
    }

    /// A show or season a re-identified episode left with no children: deleted, its key
    /// retired, announced in `state 9` as a deleted row is.
    pub(super) fn drop_if_empty(&mut self, key: &str) {
        let Some(row) = self.catalog.get(key).cloned() else {
            return;
        };
        if !self.catalog.children(key).is_empty() {
            return;
        }
        self.remove_clips(key, false);
        self.catalog.remove(key);
        self.deleted.insert(key);
        if let Ok(number) = key.parse::<i64>() {
            self.retired_keys.push(number);
        }
        self.push_timeline_entry(&row, 9, Some("deleted"), None, None, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_part_starts_after_those_ahead_of_it() {
        let part = |id: i64| json!({"id": id, "duration": id * 1000});
        let row = |parts: &[i64]| json!({"Media": [{"Part": parts.iter().map(|id| part(*id)).collect::<Vec<_>>()}]});
        // Another release first, then 1 and 3 with 2 between them.
        let media = [row(&[9])["Media"][0].clone(), row(&[1, 2, 3])["Media"][0].clone()];
        assert_eq!(part_starts(&media, &row(&[1, 3])), [(0, Some(0)), (1000, Some(3000))]);
        assert_eq!(part_starts(&media, &row(&[2])), [(0, Some(1000))]);
        assert_eq!(part_starts(&media, &row(&[9])), [(0, Some(0))]);
        assert_eq!(part_starts(&media, &row(&[7])), [(0, Some(0))], "a trashed row's");
        let unknown = [json!({"Part": [{"id": 1}, part(2)]})];
        assert_eq!(part_starts(&unknown, &row(&[2])), [(0, None)]);
    }

    #[test]
    fn describing_again_at_a_start_lets_requests_in_between_short_batches() {
        // A copy of the production rex had 40,019 rows to describe: batches of 500, each found by
        // reading from the first row again, held the lock up to 6 s for four minutes (2026-11-04).
        let dir = std::env::temp_dir().join(format!("rex-describe-again-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let rows = 3000;
        let items: Vec<Value> = (0..rows)
            .map(|n| json!({"ratingKey": (100000 + n).to_string(), "key": format!("/library/metadata/{}", 100000 + n),
                            "type": "movie", "title": format!("M{n}"), "librarySectionID": 1, "_scanned": true,
                            "guid": format!("plex://movie/{n:024x}"), "summary": "x".repeat(400)}))
            .chain([json!({"ratingKey": "99", "key": "/library/metadata/99", "type": "movie", "title": "Matched", "librarySectionID": 1,
                           "_scanned": true, "_matched": true, "guid": "plex://movie/000000000000000000000063"})])
            .collect();
        let catalog = dir.join("catalog.json");
        std::fs::write(&catalog, serde_json::to_vec(&json!({"machineIdentifier": "describe-again", "friendlyName": "d",
            "sections": [{"key": "1", "type": "movie", "title": "Movies", "uuid": "d"}], "items": items})).unwrap()).unwrap();
        let mut runtime = Runtime::load(RuntimeOptions { catalog, state: Some(dir.join("state.disabled")), assert_claimed: true, ..RuntimeOptions::default() }).unwrap();
        let claim = Arc::new(Mutex::new(super::super::plextv::Claim::load("describe-again", dir.join("claim_state.json"), "d", "1.43.5.11029-6bf8af3f0")));
        runtime.plex = Some(Arc::new(super::super::plexmeta::PlexMeta::new(claim, dir.join("plex_cache.json"))));
        let shared: SharedRuntime = Arc::new(Mutex::new(runtime));
        let described = |shared: &SharedRuntime| lock(shared).catalog.hot().lazy().filter(|row| row.get("_described").is_some()).count();
        let describing = { let shared = Arc::clone(&shared); std::thread::spawn(move || describe_again(&shared, DESCRIBE_BATCH)) };
        // A request's view of it: the rows are marked a batch at a time under the lock, so each
        // count a request can see between batches is one the pass let it in at.
        let mut seen = std::collections::BTreeSet::new();
        while !describing.is_finished() {
            seen.insert(described(&shared));
            std::thread::sleep(std::time::Duration::from_micros(200));
        }
        describing.join().unwrap();
        let all = described(&shared);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(all, rows, "every row its source placed, and not the one matched by hand");
        // Batches of 500 let a request in seven times at most; 50 let it in up to sixty.
        assert!(seen.len() > 3 * rows / 500, "requests got in between batches {} times: {seen:?}", seen.len());
    }

    #[test]
    fn a_vobsub_is_the_language_its_idx_names_last() {
        // Real ones (`fixtures/subtitles/vobsub/`): Samurai Champloo E20's forced track and McBain's four.
        // Compiled in: the Windows tests run a binary built on dmm, where this path is not.
        let read = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        assert_eq!(idx_language(&read(include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/fixtures/subtitles/vobsub/stars-samurai.champloo.e20.1080p-forced.idx")))).as_deref(), Some("de"));
        assert_eq!(idx_language(&read(include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/fixtures/subtitles/vobsub/mcbain.1080p-hd4u.idx")))).as_deref(), Some("sv"));
        assert_eq!(idx_language("# VobSub index file, v7\r\nid: --, index: 0\r\n"), None);
        assert_eq!(idx_language(""), None);
    }

    #[test]
    fn a_media_of_parts_takes_its_last_parts_bitrate_and_sorts_first() {
        // As a real PMS's stacked pair (`parts_stack_s1434.json`): parts of 2137 and 415 kbps, a Media of 415.
        let tagged = |sid: &str, part: i64, rate: Option<i64>| {
            let mut part = json!({"_source": "s", "_sid": sid, "_path": sid, "_part": part, "duration": 10_000, "size": 1_000_000});
            if let Some(rate) = rate { part["_bitrate"] = json!(rate); }
            part
        };
        let mut media = json!({"bitrate": 2137, "Part": [tagged("one", 1, Some(2137)), tagged("two", 2, Some(415))]});
        sync_parts(media.as_object_mut().unwrap());
        assert_eq!((media["bitrate"].clone(), media["duration"].clone(), media["_sid"].clone()), (json!(415), json!(20_000), json!("one")));
        // Joined before Parts kept their own: the last Part's size over its duration (rex-fun's Monk S01E01).
        let mut media = json!({"bitrate": 23599, "Part": [tagged("one", 1, None), tagged("two", 2, None)]});
        sync_parts(media.as_object_mut().unwrap());
        assert_eq!(media["bitrate"], json!(800));
        let lone = |part: Option<i64>| json!({"_part": part, "Part": [{"file": "f"}]});
        let order: Vec<u8> = [lone(Some(2)), lone(Some(1)), lone(None), media].iter().map(completeness).collect();
        assert_eq!(order, vec![3, 2, 1, 0]);
    }

    #[test]
    fn playlists_map_each_title_to_a_position_from_one() {
        let source = Source::register("test", &json!({"url": "http://127.0.0.1:9"})).unwrap();
        let parse = |playlists: Value| Item::parse(&source, &json!({"id": "a", "path": "movies/a.mkv", "playlists": playlists}));
        let kept = parse(json!({" My Mix ": 3, "Liked": 1})).unwrap().playlists.unwrap();
        assert_eq!(kept, BTreeMap::from([("My Mix".to_string(), 3), ("Liked".to_string(), 1)]));
        assert_eq!(parse(json!({})).unwrap().playlists, Some(BTreeMap::new()));
        assert_eq!(parse(Value::Null).unwrap().playlists, None);
        for refused in [json!({"Mix": 0}), json!({"Mix": "3"}), json!({"": 1}), json!(["Mix"])] {
            assert!(parse(refused.clone()).is_err(), "{refused}");
        }
    }

    #[test]
    fn an_item_sent_without_its_size_takes_the_one_ffprobe_read() {
        let source = Source::register("test", &json!({"url": "http://127.0.0.1:9"})).unwrap();
        let probe = |format: Value| json!({"streams": [{"codec_type": "video"}], "format": format});
        let item = |pushed: Value| Item::parse(&source, &pushed).unwrap().size;
        // ffprobe's JSON writes format.size as a string.
        assert_eq!(item(json!({"id": "a", "path": "movies/a.mkv", "media_info": probe(json!({"format_name": "matroska,webm", "size": "1468006400"}))})), 1468006400);
        assert_eq!(item(json!({"id": "a", "path": "movies/a.mkv", "size": 7, "media_info": probe(json!({"size": "1468006400"}))})), 7);
        assert_eq!(item(json!({"id": "a", "path": "movies/a.mkv", "size": 0, "media_info": probe(json!({"size": "9"}))})), 9);
        // A playlist's size is its text's, never the stream's.
        assert_eq!(item(json!({"id": "s", "path": "kids/s.m3u8", "media_info": probe(json!({"format_name": "hls", "size": "2048"}))})), 0);
        assert_eq!(item(json!({"id": "a", "path": "movies/a.mkv"})), 0);
    }

    #[test]
    fn the_blank_tile_pass_reads_no_row_from_disk_to_find_its_rows() {
        let directory = std::env::temp_dir().join(format!("rex-blank-pass-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("rex.db");
        let mut items = vec![json!({"ratingKey": "500", "type": "show", "title": "Named", "_poster_url": "http://p/s"}),
                             json!({"ratingKey": "501", "type": "show", "title": "Blank"})];
        for n in 0..40 {
            let poster = if n % 4 == 0 { json!(null) } else { json!(format!("http://p/{n}")) };
            items.push(json!({"ratingKey": (1000 + n).to_string(), "type": "movie", "title": format!("M{n}"), "_sid": format!("m{n}"),
                              "_release": format!("R{n}"), "_poster_url": poster, "summary": "x".repeat(400)}));
            items.push(json!({"ratingKey": (2000 + n).to_string(), "type": "episode", "title": format!("E{n}"), "_sid": format!("e{n}"),
                              "grandparentRatingKey": if n % 2 == 0 { "500" } else { "501" }, "summary": "x".repeat(400)}));
        }
        items.push(json!({"ratingKey": "3000", "type": "movie", "title": "Trashed", "_sid": "t", "deletedAt": 1}));
        let mut catalog = crate::catalog::Catalog::from_value(json!({"items": items})).unwrap();
        let mut cache = crate::store::Cache::default();
        catalog.attach(&path, crate::rows::test_support::key_of, false);
        crate::rows::test_support::save(&mut catalog, &mut cache, &path, true);
        catalog.pack_pending();
        let before = crate::rows::test_support::DISK_READS.with(std::cell::Cell::get);
        let mut tried = catalog.hot().lazy().filter(|row| may_be_blank(&catalog, row, 0)).filter_map(|row| key_of(&row)).collect::<Vec<_>>();
        let releases = catalog.hot().lazy().filter_map(|row| row.get("_release").and_then(Field::as_str).map(str::to_string)).count();
        let read = crate::rows::test_support::DISK_READS.with(std::cell::Cell::get) - before;
        let _ = std::fs::remove_dir_all(&directory);
        tried.sort();
        let mut wanted = (0..40).filter(|n| n % 4 == 0).map(|n| (1000 + n).to_string())
            .chain((0..40).filter(|n| n % 2 == 1).map(|n| (2000 + n).to_string()))
            .collect::<Vec<_>>();
        wanted.sort();
        assert_eq!(tried, wanted);
        assert_eq!(releases, 40);
        assert_eq!(read, 0, "rows read from disk to find the blank ones");
    }

    fn work(name: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("rex-feed-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn runtime_with_episode(dir: &std::path::Path) -> (SharedRuntime, String) {
        let catalog_path = dir.join("catalog.json");
        let show = json!({
            "ratingKey": "10",
            "key": "/library/metadata/10",
            "type": "show",
            "title": "Original",
            "librarySectionID": 1,
            "_identity": "tmdb:100"
        });
        let episode = json!({
            "ratingKey": "11",
            "key": "/library/metadata/11",
            "type": "episode",
            "title": "Episode",
            "librarySectionID": 1,
            "grandparentRatingKey": "10",
            "parentRatingKey": "12",
            "parentIndex": 1,
            "index": 2,
            "_release": "Original.S01E02.1080p",
            "_source": "test",
            "_sid": "one",
            "Media": [{"Part": [{"file": "/shows/Original/episode.mkv"}]}]
        });
        let catalog = json!({
            "format": 1,
            "machineIdentifier": "feed-test-machine",
            "friendlyName": "feed-test",
            "sections": [{"key": "1", "type": 2, "title": "Shows", "Location": [{"path": "/shows"}]}],
            "items": [show, episode]
        });
        std::fs::write(&catalog_path, serde_json::to_vec(&catalog).unwrap()).unwrap();
        let runtime = Runtime::load(RuntimeOptions {
            catalog: catalog_path,
            state: Some(dir.join("no-state")),
            // The suites' stand-in for a claim: an unclaimed server serves no client.
            assert_claimed: true,
            ..RuntimeOptions::default()
        })
        .unwrap();
        (Arc::new(Mutex::new(runtime)), "11".to_string())
    }

    /// A stand-in show merged into a show its source identified: the version paired onto the
    /// target's episode and the episode moved under it are the person's, and listed with the
    /// target's ids; the target's own release is its source's and is not. Unmatch takes both back.
    #[test]
    fn a_merge_lists_what_it_moved_and_unmatch_takes_it_back() {
        let dir = work("matches-merge");
        let row = |key: &str, kind: &str, extra: Value| {
            let mut row = json!({"ratingKey": key, "key": format!("/library/metadata/{key}"), "type": kind,
                                 "title": kind, "librarySectionID": 1, "guid": format!("local://{key}")});
            row.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            row
        };
        let episode = |key: &str, show: &str, season: &str, index: i64, sid: &str| row(key, "episode", json!({
            "grandparentRatingKey": show, "parentRatingKey": season, "parentIndex": 1, "index": index,
            "_source": "test", "_sid": sid, "_path": sid, "Media": [{"Part": [{"file": format!("/shows/{sid}")}]}]}));
        let items = vec![
            row("10", "show", json!({"guid": "plex://show/5d9c0853e98e47001eb0ce95", "_identity": "tmdb:46922",
                                     "Guid": [{"id": "imdb://tt2293002"}, {"id": "tmdb://46922"}, {"id": "tvdb://260995"}]})),
            row("12", "season", json!({"parentRatingKey": "10", "index": 1})),
            episode("11", "10", "12", 2, "shows/Ben.10.Omniverse.S01/e02.mkv"),
            row("20", "show", json!({"_identity": "title:konosuba"})),
            row("22", "season", json!({"parentRatingKey": "20", "index": 1})),
            episode("21", "20", "22", 2, "shows/KonoSuba.S02E01.German.DL/e.mkv"),
            episode("23", "20", "22", 3, "shows/KonoSuba.S02E02.German.DL/e.mkv"),
        ];
        let catalog_path = dir.join("catalog.json");
        std::fs::write(&catalog_path, serde_json::to_vec(&json!({"format": 1, "machineIdentifier": "feed-test-machine",
            "friendlyName": "feed-test", "sections": [{"key": "1", "type": 2, "title": "Shows", "Location": [{"path": "/shows"}]}],
            "items": items})).unwrap()).unwrap();
        let mut runtime = Runtime::load(RuntimeOptions {
            catalog: catalog_path,
            state: Some(dir.join("no-state")),
            assert_claimed: true,
            ..RuntimeOptions::default()
        })
        .unwrap();
        let source = Source::register("test", &json!({"url": "http://127.0.0.1:9"})).unwrap();
        assert_eq!(runtime.feed_matches(&source), json!({"size": 0, "matches": []}), "nothing is matched by hand yet");
        let stand_in = runtime.catalog.get("20").cloned().unwrap();
        runtime.merge_shows("10", &[("20".to_string(), stand_in)]);
        let listed = runtime.feed_matches(&source);
        // S1E2 paired with the target's own, so its version moved onto row 11; S1E3 moved on its key.
        let releases: Vec<&Value> = listed["matches"].as_array().unwrap().iter().map(|entry| &entry["release"]).collect();
        assert_eq!(releases, [&json!("shows/KonoSuba.S02E01.German.DL"), &json!("shows/KonoSuba.S02E02.German.DL")], "{listed}");
        for entry in listed["matches"].as_array().unwrap() {
            assert_eq!((&entry["kind"], &entry["ids"]), (&json!("tv"), &json!({"tmdb": 46922, "imdb": "tt2293002", "tvdb": 260995})), "{listed}");
            assert!(entry["matched_at"].as_i64().unwrap() > 1_700_000_000, "{listed}");
        }
        runtime.unmatch_row("10");
        assert_eq!(runtime.feed_matches(&source)["size"], json!(0), "Unmatch takes the merge back");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_dropped_release_leaves_the_row_named_and_identified_by_the_one_left() {
        let dir = work("drop-version");
        let (shared, key) = runtime_with_episode(&dir);
        let mut guard = shared.lock().unwrap();
        guard.catalog.get_mut(&key).unwrap()["Media"] = json!([
            {"_source": "test", "_sid": "one", "_path": "shows/Original/one.mkv", "_release": "Original.S01E02.1080p",
             "_ids": {"tmdb": 100}, "Part": [{"file": "/shows/Original/one.mkv"}]},
            {"_source": "test", "_sid": "two", "_path": "shows/Other/two.mkv", "_release": "Other.S01E02.720p",
             "_ids": {"tmdb": 200}, "Part": [{"file": "/shows/Other/two.mkv"}]}]);
        guard.catalog.get_mut(&key).unwrap()["_ids"] = json!({"tmdb": 100});
        assert!(guard.drop_version(&key, "test", "one"));
        let row = guard.catalog.get(&key).unwrap();
        assert_eq!((&row["_sid"], &row["_release"], &row["_ids"]), (&json!("two"), &json!("Other.S01E02.720p"), &json!({"tmdb": 200})));
        drop(guard);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A moved file's new details go on the version it is, and never on a Media of several Parts,
    /// which would lose the other Parts.
    #[test]
    fn a_moved_file_of_another_size_keeps_its_version_and_its_other_parts() {
        let probes: Value = serde_json::from_str(include_str!("../../../tests/fixtures/feed/quality_probes_0102.json")).unwrap();
        let dir = work("moved-quality");
        let (shared, key) = runtime_with_episode(&dir);
        let mut guard = shared.lock().unwrap();
        let source = Source::register("test", &json!({"url": "http://127.0.0.1:9"})).unwrap();
        let media = || {
            let mut media = mediainfo::build_media(&probes["hls1080"], 1, 11, "/library/parts/11/1/file.m3u8", "/shows/one.m3u8", 0, Some("m3u8"));
            for (field, value) in [("_source", "test"), ("_sid", "one"), ("_path", "one.m3u8"), ("_folder", ""), ("_hash", "abc"), ("_probe", "old"), ("_matched_at", "then")] {
                media[field] = json!(value);
            }
            media["_analysis"] = json!({"11": {"fingerprint": "f"}});
            media["_chapters"] = json!([{"index": 1}]);
            media["Part"][0]["_trackChosen"] = json!(true);
            media
        };
        let pushed = json!({"id": "one", "path": "one.mp4", "file": "/shows/one.mp4", "folder": "", "probe": "new", "media_info": probes["mp4360"]});
        let item = Item::parse(&source, &pushed).unwrap();

        guard.catalog.get_mut(&key).unwrap()["Media"] = json!([media()]);
        let mut probed = Vec::new();
        assert!(guard.feed_update_row(&key, "test", &item, false, &mut probed));
        assert_eq!(probed.len(), 1);
        guard.fill_probes(std::mem::take(&mut probed));
        let now = guard.catalog.get(&key).unwrap().pointer("/Media/0").unwrap().clone();
        assert_eq!((&now["height"], &now["Part"][0]["file"]), (&json!(360), &json!("/shows/one.mp4")));
        for (field, value) in [("_source", "test"), ("_sid", "one"), ("_path", "one.mp4"), ("_hash", "abc"), ("_probe", "new"), ("_matched_at", "then")] {
            assert_eq!(now[field], json!(value), "{field}");
        }
        assert_eq!((&now["_analysis"]["11"]["fingerprint"], &now["_chapters"][0]["index"]), (&json!("f"), &json!(1)));
        assert_eq!(now["Part"][0]["_trackChosen"], json!(true), "the tracks a person chose stay chosen");
        assert!(!guard.feed_update_row(&key, "test", &item, false, &mut probed), "the same push again changes nothing");

        // `file` is only what Get Info shows: another `path` alone is another file.
        let pushed = json!({"id": "one", "path": "hd/one.mp4", "file": "/shows/one.mp4", "folder": "", "media_info": probes["hls720"]});
        assert!(guard.feed_update_row(&key, "test", &Item::parse(&source, &pushed).unwrap(), false, &mut probed));
        assert_eq!(probed.len(), 1);
        guard.fill_probes(std::mem::take(&mut probed));
        assert!(guard.catalog.get(&key).unwrap().pointer("/Media/0/_probe").is_none(), "no digest came with the new details");

        // Moved by a push without a probe, its details come with the next one that has one.
        let mut pushed = json!({"id": "one", "path": "sd/one.mp4", "file": "/shows/one.mp4", "folder": ""});
        assert!(guard.feed_update_row(&key, "test", &Item::parse(&source, &pushed).unwrap(), false, &mut probed));
        assert!(!guard.feed_update_row(&key, "test", &Item::parse(&source, &pushed).unwrap(), false, &mut probed));
        assert!(probed.is_empty());
        pushed["media_info"] = probes["mp4360"].clone();
        assert!(guard.feed_update_row(&key, "test", &Item::parse(&source, &pushed).unwrap(), false, &mut probed));
        assert_eq!(probed.len(), 1);
        guard.fill_probes(std::mem::take(&mut probed));
        assert!(!guard.feed_update_row(&key, "test", &Item::parse(&source, &pushed).unwrap(), false, &mut probed));

        // A version that a new part number moves among the row's is still the one rebuilt.
        let mut other = media();
        (other["_sid"], other["_path"], other["id"], other["Part"][0]["id"]) = (json!("whole"), json!("whole.m3u8"), json!(2), json!(12));
        guard.catalog.get_mut(&key).unwrap()["Media"] = json!([media(), other]);
        let pushed = json!({"id": "one", "path": "one.mp4", "file": "/shows/one.mp4", "folder": "", "part": 2, "media_info": probes["mp4360"]});
        guard.feed_update_row(&key, "test", &Item::parse(&source, &pushed).unwrap(), false, &mut probed);
        guard.fill_probes(std::mem::take(&mut probed));
        let heights: HashMap<String, i64> = guard.catalog.get(&key).unwrap()["Media"].as_array().unwrap().iter()
            .map(|media| (media["_sid"].as_str().unwrap().to_string(), media["height"].as_i64().unwrap())).collect();
        assert_eq!(heights, HashMap::from([("one".to_string(), 360), ("whole".to_string(), 1080)]));

        // Versions stand longest first, by the lengths they have now.
        let long = |probe: &Value, seconds: &str| {
            let mut probe = probe.clone();
            probe["format"]["duration"] = json!(seconds);
            probe
        };
        let (mut one, mut two) = (media(), media());
        (one["duration"], two["duration"]) = (json!(3_000_000), json!(2_400_000));
        (two["_sid"], two["_path"], two["id"], two["Part"][0]["id"]) = (json!("whole"), json!("whole.m3u8"), json!(2), json!(12));
        guard.catalog.get_mut(&key).unwrap()["Media"] = json!([one, two]);
        let pushed = json!({"id": "whole", "path": "whole.mp4", "file": "/shows/whole.mp4", "folder": "", "media_info": long(&probes["mp4360"], "3600")});
        guard.feed_update_row(&key, "test", &Item::parse(&source, &pushed).unwrap(), false, &mut probed);
        guard.fill_probes(std::mem::take(&mut probed));
        let row = guard.catalog.get(&key).unwrap();
        assert_eq!((&row["Media"][0]["_sid"], &row["duration"]), (&json!("whole"), &json!(3_600_000)));

        // What is left of a Media of several Parts has its item's fields on the Part as well.
        let mut left = media();
        for (field, value) in [("_source", "test"), ("_sid", "one"), ("_path", "one.m3u8"), ("_probe", "old")] {
            left["Part"][0][field] = json!(value);
        }
        guard.catalog.get_mut(&key).unwrap()["Media"] = json!([left]);
        let pushed = json!({"id": "one", "path": "one.mp4", "file": "/shows/one.mp4", "folder": "", "media_info": probes["mp4360"]});
        guard.feed_update_row(&key, "test", &Item::parse(&source, &pushed).unwrap(), false, &mut probed);
        guard.fill_probes(std::mem::take(&mut probed));
        let now = guard.catalog.get(&key).unwrap().pointer("/Media/0").unwrap().clone();
        assert_eq!((&now["height"], now.get("_probe"), now["Part"][0].get("_probe")), (&json!(360), None, None));

        // A digest alone cannot say that a playlist is live, which a channel has to be.
        let channel = |channel: Value| Item::parse(&source, &json!({"id": "c", "path": "c.m3u8", "file": "/shows/c.m3u8", "probe": "d", "channel": channel}));
        assert!(channel(json!({"number": "1"})).is_err());
        assert!(channel(Value::Null).is_ok());

        let mut stacked = media();
        let mut second = stacked["Part"][0].clone();
        second["id"] = json!(12);
        second["file"] = json!("/shows/two.m3u8");
        stacked["Part"].as_array_mut().unwrap().push(second);
        guard.catalog.get_mut(&key).unwrap()["Media"] = json!([stacked]);
        guard.feed_update_row(&key, "test", &item, false, &mut probed);
        assert!(probed.is_empty(), "a Media of several Parts is not built from one's probe");
        // Its second Part's probe does not answer for the first, which moved without one.
        for (at, sid) in [(0, "one"), (1, "two")] {
            let media = guard.catalog.get_mut(&key).unwrap().pointer_mut("/Media/0").unwrap();
            media["_moved"] = json!(true);
            (media["Part"][at]["_source"], media["Part"][at]["_sid"]) = (json!("test"), json!(sid));
        }
        let pushed = json!({"id": "two", "path": "two.mp4", "file": "/shows/two.mp4", "folder": "", "media_info": probes["mp4360"]});
        guard.feed_update_row(&key, "test", &Item::parse(&source, &pushed).unwrap(), false, &mut probed);
        assert!(guard.catalog.get(&key).unwrap().pointer("/Media/0/_moved").is_some());
        drop(guard);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn chapters_feed_updates_existing_versions_and_clears_explicit_empty() {
        let dir = work("chapters");
        let (shared, key) = runtime_with_episode(&dir);
        let mut guard = shared.lock().unwrap();
        guard.catalog.get_mut(&key).unwrap()["Media"] = json!([
            {"_source": "test", "_sid": "one", "_path": "one.mkv", "_folder": "",
             "Part": [{"id": 11, "file": "/shows/one.mkv", "Stream": [{"id": 123, "selected": true}]}]},
            {"_source": "test", "_sid": "two", "_path": "two.mkv", "_folder": "",
             "Part": [{"id": 22, "file": "/shows/two.mkv", "Stream": [{"id": 223, "selected": true}]}]}
        ]);
        let row = guard.catalog.get_mut(&key).unwrap();
        crate::catalog::pack_streams(row);
        let streams = row.pointer("/Media/1/Part/0").unwrap().clone();
        let source = Source::register("test", &json!({"url": "http://127.0.0.1:9"})).unwrap();
        let mut pushed = json!({"id": "two", "path": "two.mkv", "file": "/shows/two.mkv", "folder": "",
            "media_info": {"streams": [{"codec_type": "video"}],
                "chapters": [{"start_time": "0", "end_time": "1", "tags": {"title": "Opening"}}]}});
        let mut probed = Vec::new();
        let item = Item::parse(&source, &pushed).unwrap();
        assert!(guard.feed_update_row(&key, "test", &item, false, &mut probed));
        assert!(!guard.feed_update_row(&key, "test", &item, false, &mut probed));
        let row = guard.catalog.get(&key).unwrap();
        assert_eq!(row.pointer("/Media/1/_chapters/0/id"), Some(&json!(220001)));
        assert!(row.pointer("/Media/0/_chapters").is_none());
        assert_eq!(row.pointer("/Media/1/Part/0"), Some(&streams), "chapter updates preserve packed streams and track selections");
        pushed["media_info"].as_object_mut().unwrap().shift_remove("chapters");
        assert!(!guard.feed_update_row(&key, "test", &Item::parse(&source, &pushed).unwrap(), false, &mut probed));
        assert_eq!(guard.catalog.get(&key).unwrap().pointer("/Media/1/_chapters/0/index"), Some(&json!(1)));
        pushed["media_info"]["chapters"] = json!([]);
        assert!(guard.feed_update_row(&key, "test", &Item::parse(&source, &pushed).unwrap(), false, &mut probed));
        assert_eq!(guard.catalog.get(&key).unwrap().pointer("/Media/1/_chapters"), Some(&json!([])));
        assert!(probed.is_empty());
        drop(guard);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn chapters_reach_metadata_and_play_queues_only_when_requested() {
        let dir = work("chapter-routes");
        let (shared, key) = runtime_with_episode(&dir);
        let mut runtime = shared.lock().unwrap();
        let fixture: Value = serde_json::from_str(include_str!("../../../tests/fixtures/chapters/embedded.json")).unwrap();
        let chapters = mediainfo::build_chapters(&fixture["probe"], 11);
        runtime.catalog.get_mut(&key).unwrap()["Media"] = json!([
            {"Part": [{"id": 11}], "_chapters": chapters},
            {"Part": [{"id": 22}], "_chapters": []}
        ]);
        let request = |method: &str, target: &str| Request {
            method: method.to_string(), target: target.to_string(), version: "HTTP/1.1".to_string(),
            headers: HashMap::new(), body: Vec::new(), body_complete: true,
        };
        let read = |runtime: &mut Runtime, method: &str, target: &str| -> Value {
            let response = runtime.request_route(&request(method, target));
            assert_eq!(response.status, 200, "{method} {target}: {}", String::from_utf8_lossy(&response.body));
            let body: Value = serde_json::from_slice(&response.body).unwrap();
            assert!(!String::from_utf8_lossy(&response.body).contains("_chapters"));
            body
        };
        for suffix in ["", "?includeChapters=0", "?includeChapters=1"] {
            let body = read(&mut runtime, "GET", &format!("/library/metadata/11{suffix}"));
            let row = &body["MediaContainer"]["Metadata"][0];
            assert_eq!(row["chapterSource"], "media");
            if suffix.ends_with('1') { assert_eq!(row["Chapter"], chapters); }
            else { assert!(row.get("Chapter").is_none()); }
        }
        let body = read(&mut runtime, "POST", "/playQueues?type=video&includeChapters=1&uri=server://feed-test-machine/com.plexapp.plugins.library/library/metadata/11");
        assert_eq!(body["MediaContainer"]["Metadata"][0]["Chapter"], chapters);
        let id = body["MediaContainer"]["playQueueID"].as_i64().unwrap();
        for suffix in ["", "?includeChapters=0", "?includeChapters=1"] {
            let body = read(&mut runtime, "GET", &format!("/playQueues/{id}{suffix}"));
            let row = &body["MediaContainer"]["Metadata"][0];
            assert_eq!(row["chapterSource"], "media");
            if suffix.ends_with('1') { assert_eq!(row["Chapter"], chapters); }
            else { assert!(row.get("Chapter").is_none()); }
        }
        drop(runtime);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A confirmed delete removes its source holding the feed lock. A push for that source
    /// already waiting on the lock must find it gone, so zurg hears the 404 that makes it
    /// register again: one that looked its source up before it waited put the deleted
    /// source's rows back under a name nothing registers.
    #[test]
    fn a_push_waiting_behind_a_source_delete_finds_the_source_gone() {
        let dir = work("delete-race");
        let (shared, _) = runtime_with_episode(&dir);
        shared.lock().unwrap().put_source(Source::register("b", &json!({"url": "http://127.0.0.1:9"})).unwrap());
        let feed = FEED.lock().unwrap();
        let push = {
            let shared = shared.clone();
            std::thread::spawn(move || {
                let request = Request {
                    method: "POST".to_string(),
                    target: "/rex/feed/b/items".to_string(),
                    version: "HTTP/1.1".to_string(),
                    headers: HashMap::new(),
                    body: br#"{"items": []}"#.to_vec(),
                    body_complete: true,
                };
                handle(&shared, &request, "/rex/feed/b/items").status
            })
        };
        // The push reaches the feed lock and waits there, as behind a confirmed delete.
        std::thread::sleep(std::time::Duration::from_millis(300));
        shared.lock().unwrap().delete_source("b");
        drop(feed);
        assert_eq!(push.join().unwrap(), 404, "a push behind the delete was applied to a source that is gone");
        let _ = std::fs::remove_dir_all(dir);
    }

    fn feed_send(shared: &SharedRuntime, method: &str, path: &str, body: Value) -> Response {
        let request = Request { method: method.into(), target: path.into(), version: "HTTP/1.1".into(),
            headers: HashMap::new(), body: serde_json::to_vec(&body).unwrap(), body_complete: true };
        handle(shared, &request, path)
    }

    fn collection_tags(shared: &SharedRuntime, key: &str) -> Vec<String> {
        let runtime = shared.lock().unwrap();
        runtime.catalog.get(key).unwrap().get("Collection").and_then(Value::as_array).into_iter().flatten()
            .filter_map(|tag| tag["tag"].as_str().map(str::to_string)).collect()
    }

    fn collection_named(shared: &SharedRuntime, name: &str) -> Option<String> {
        shared.lock().unwrap().collections.values().find(|collection| collection.tag_name().eq_ignore_ascii_case(name)).map(|collection| collection.id.clone())
    }

    fn curating(shared: &SharedRuntime, name: &str) {
        assert_eq!(feed_send(shared, "PUT", &format!("/rex/sources/{name}"), json!({"url": "http://127.0.0.1:9", "curation": true})).status, 200);
    }

    fn weekend(tmdb: &[u64]) -> Value {
        json!({"collections": [{"title": "Weekend", "items": tmdb.iter().map(|id| json!({"kind": "show", "ids": {"tmdb": id}})).collect::<Vec<_>>()}]})
    }

    /// A library of movie and show sections (`kinds`) holding `items`, for pushes.
    fn runtime_with(dir: &std::path::Path, kinds: &[&str], items: Vec<Value>) -> SharedRuntime {
        let sections: Vec<Value> = kinds.iter().enumerate().map(|(at, kind)| json!({"key": (at + 1).to_string(), "type": kind,
            "title": kind, "Location": [{"path": format!("/{kind}s")}]})).collect();
        let catalog = json!({"format": 1, "machineIdentifier": "m", "friendlyName": "f", "sections": sections, "items": items});
        std::fs::write(dir.join("catalog.json"), serde_json::to_vec(&catalog).unwrap()).unwrap();
        Arc::new(Mutex::new(Runtime::load(RuntimeOptions { catalog: dir.join("catalog.json"), state: Some(dir.join("no-state")),
            assert_claimed: true, ..RuntimeOptions::default() }).unwrap()))
    }

    fn probe() -> Value {
        json!({"format": {"format_name": "mov,mp4", "duration": "60"}, "streams": [{"codec_type": "video", "codec_name": "h264", "width": 1280, "height": 720}]})
    }

    fn trailer(kind: &str, tmdb: u64) -> Value {
        json!({"id": format!("t{tmdb}"), "path": format!("trailers/t{tmdb}.mp4"), "kind": "extra", "extra_type": "trailer",
            "extra_for": {"kind": kind, "ids": {"tmdb": tmdb.to_string()}}, "display": {"title": "Official Trailer"}, "media_info": probe()})
    }

    /// A source that registers again without `curation` (an addon's update without
    /// `collections()`) sends no collections any more, and cannot clear them: its membership goes
    /// with the registration. A delete clears what such a source left before this was done.
    #[test]
    fn a_source_that_stops_curating_takes_its_membership_with_it() {
        let dir = work("curation-dropped");
        let (shared, _) = runtime_with_episode(&dir);
        curating(&shared, "lists");
        assert_eq!(feed_send(&shared, "PUT", "/rex/feed/lists/collections", weekend(&[100])).status, 200);
        assert_eq!(collection_tags(&shared, "10"), ["Weekend"]);
        assert_eq!(feed_send(&shared, "PUT", "/rex/sources/lists", json!({"url": "http://127.0.0.1:9"})).status, 200);
        assert_eq!(collection_tags(&shared, "10"), Vec::<String>::new());
        // What an older build left: membership of a source registered without curation.
        curating(&shared, "lists");
        assert_eq!(feed_send(&shared, "PUT", "/rex/feed/lists/collections", weekend(&[100])).status, 200);
        shared.lock().unwrap().put_source(Source::register("lists", &json!({"url": "http://127.0.0.1:9"})).unwrap());
        shared.lock().unwrap().delete_source("lists");
        assert_eq!(collection_tags(&shared, "10"), Vec::<String>::new());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A curated collection the person deleted is not made again for a title the list adds; a
    /// collection of that name made again (by the person) is filled again.
    #[test]
    fn a_curated_collection_a_person_deleted_stays_deleted_until_made_again() {
        let dir = work("curation-deleted-collection");
        let (shared, _) = runtime_with_episode(&dir);
        shared.lock().unwrap().catalog.add(json!({"ratingKey": "20", "key": "/library/metadata/20", "type": "show",
            "title": "Second", "librarySectionID": 1, "_identity": "tmdb:200"}));
        curating(&shared, "lists");
        assert_eq!(feed_send(&shared, "PUT", "/rex/feed/lists/collections", weekend(&[100])).status, 200);
        let id = collection_named(&shared, "Weekend").unwrap();
        assert_eq!(shared.lock().unwrap().delete_collection(&id).status, 200);
        assert_eq!(feed_send(&shared, "PUT", "/rex/feed/lists/collections", weekend(&[100, 200])).status, 200);
        assert_eq!(collection_named(&shared, "Weekend"), None, "the deleted collection came back");
        assert_eq!((collection_tags(&shared, "10"), collection_tags(&shared, "20")), (vec![], vec![]));
        let query = HashMap::from([("title".to_string(), "Weekend".to_string()), ("sectionId".to_string(), "1".to_string()), ("type".to_string(), "2".to_string())]);
        assert_eq!(shared.lock().unwrap().create_collection(&query).status, 200);
        assert_eq!(feed_send(&shared, "PUT", "/rex/feed/lists/collections", weekend(&[100, 200])).status, 200);
        assert_eq!((collection_tags(&shared, "10"), collection_tags(&shared, "20")), (vec!["Weekend".to_string()], vec!["Weekend".to_string()]));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A collection a curation made goes once the source stops naming anything in it; one the
    /// person edited stays, empty.
    #[test]
    fn an_emptied_curated_collection_goes_unless_the_person_edited_it() {
        let dir = work("curation-emptied");
        let (shared, _) = runtime_with_episode(&dir);
        curating(&shared, "lists");
        assert_eq!(feed_send(&shared, "PUT", "/rex/feed/lists/collections", weekend(&[100])).status, 200);
        assert!(collection_named(&shared, "Weekend").is_some());
        assert_eq!(feed_send(&shared, "PUT", "/rex/feed/lists/collections", json!({"collections": []})).status, 200);
        assert_eq!(collection_named(&shared, "Weekend"), None, "an emptied curated collection stayed");
        assert_eq!(feed_send(&shared, "PUT", "/rex/feed/lists/collections", weekend(&[100])).status, 200);
        let id = collection_named(&shared, "Weekend").unwrap();
        shared.lock().unwrap().collections.get_mut(&id).unwrap().extra.insert("summary".into(), json!("Ours"));
        assert_eq!(feed_send(&shared, "PUT", "/rex/feed/lists/collections", json!({"collections": []})).status, 200);
        assert_eq!(collection_named(&shared, "Weekend"), Some(id), "an edited one went");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A title another source pushes after the list named it joins the collection then, not at
    /// the list's next sync.
    #[test]
    fn a_title_arriving_after_its_list_joins_the_collection() {
        let dir = work("curation-arrival");
        let shared = runtime_with(&dir, &["movie"], Vec::new());
        curating(&shared, "lists");
        let lists = json!({"collections": [{"title": "Weekend", "items": [{"kind": "movie", "ids": {"tmdb": 300}}]}]});
        assert_eq!(serde_json::from_slice::<Value>(&feed_send(&shared, "PUT", "/rex/feed/lists/collections", lists).body).unwrap(), json!({"titles": 0}));
        assert_eq!(feed_send(&shared, "PUT", "/rex/sources/films", json!({"url": "http://127.0.0.1:9"})).status, 200);
        let film = json!({"id": "f", "path": "movies/Film (2001)/Film.mkv", "kind": "movie", "ids": {"tmdb": "300"},
            "display": {"title": "Film"}, "media_info": probe()});
        assert_eq!(feed_send(&shared, "POST", "/rex/feed/films/items", json!({"items": [film]})).status, 200);
        let key = shared.lock().unwrap().catalog.rows_where(|row| row.get("type").and_then(Field::as_str) == Some("movie"))
            .first().and_then(|row| key_of(row)).unwrap();
        assert_eq!(collection_tags(&shared, &key), ["Weekend"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An `extra_for` extra whose title is not here is held (and listed), and attached once the
    /// title arrives, without the source pushing it again.
    #[test]
    fn an_extra_whose_title_is_absent_is_held_and_attached_when_it_arrives() {
        let dir = work("extra-waits");
        let shared = runtime_with(&dir, &["movie"], Vec::new());
        for name in ["trailers", "films"] {
            assert_eq!(feed_send(&shared, "PUT", &format!("/rex/sources/{name}"), json!({"url": "http://127.0.0.1:9"})).status, 200);
        }
        let pushed = feed_send(&shared, "POST", "/rex/feed/trailers/items", json!({"items": [trailer("movie", 300)]}));
        assert_eq!(serde_json::from_slice::<Value>(&pushed.body).unwrap()["held"], 1);
        let listed = serde_json::from_slice::<Value>(&feed_send(&shared, "GET", "/rex/feed/trailers/held", Value::Null).body).unwrap();
        assert_eq!(listed["held"][0]["id"], "t300");
        let film = json!({"id": "f", "path": "movies/Film (2001)/Film.mkv", "kind": "movie", "ids": {"tmdb": "300"},
            "display": {"title": "Film"}, "media_info": probe()});
        assert_eq!(feed_send(&shared, "POST", "/rex/feed/films/items", json!({"items": [film]})).status, 200);
        let runtime = shared.lock().unwrap();
        let key = runtime.catalog.rows_where(|row| row.get("type").and_then(Field::as_str) == Some("movie")).first().and_then(|row| key_of(row)).unwrap();
        assert_eq!(runtime.extras_of(&key).len(), 1, "the held trailer was not attached");
        assert!(runtime.feed_held.is_empty(), "{:?}", runtime.feed_held.keys().collect::<Vec<_>>());
        drop(runtime);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A show's trailer from another source on a rex with show libraries alone attaches to the
    /// show; there is no film library for its own path to pick.
    #[test]
    fn an_extra_for_a_show_attaches_on_a_rex_of_show_libraries() {
        let dir = work("extra-tv-only");
        let show = json!({"ratingKey": "10", "key": "/library/metadata/10", "type": "show", "title": "Original",
            "librarySectionID": 1, "_identity": "tmdb:100"});
        let shared = runtime_with(&dir, &["show"], vec![show]);
        assert_eq!(feed_send(&shared, "PUT", "/rex/sources/trailers", json!({"url": "http://127.0.0.1:9"})).status, 200);
        let pushed = feed_send(&shared, "POST", "/rex/feed/trailers/items", json!({"items": [trailer("show", 100)]}));
        assert_eq!(serde_json::from_slice::<Value>(&pushed.body).unwrap()["created"], 1, "{}", String::from_utf8_lossy(&pushed.body));
        assert_eq!(shared.lock().unwrap().extras_of("10").len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn curation_matches_an_existing_show_and_clears_only_owned_membership() {
        let dir = work("curation");
        let (shared, _) = runtime_with_episode(&dir);
        let send = |path: &str, body: Value| {
            let request = Request { method: "PUT".into(), target: path.into(), version: "HTTP/1.1".into(),
                headers: HashMap::new(), body: serde_json::to_vec(&body).unwrap(), body_complete: true };
            handle(&shared, &request, path)
        };
        assert_eq!(send("/rex/sources/lists", json!({"url": "http://127.0.0.1:9"})).status, 200);
        let lists = json!({"collections": [
            {"title": "Scheduled", "items": [{"kind": "show", "ids": {"tmdb": 100}}]},
            {"title": "Personal", "items": [{"kind": "show", "ids": {"tmdb": 100}}]},
            {"title": "From Media", "items": [{"kind": "show", "ids": {"tmdb": 100}}]},
        ]});
        let path = "/rex/feed/lists/collections";
        assert_eq!(send(path, lists.clone()).status, 403);
        assert_eq!(send("/rex/sources/lists", json!({"url": "http://127.0.0.1:9", "curation": true})).status, 200);
        {
            let mut runtime = shared.lock().unwrap();
            let row = runtime.catalog.get("10").unwrap().clone();
            runtime.tag_collection_member("10", "Personal");
            runtime.join_tag_collection("10", &row, "1", "Personal");
            runtime.put_collections("11", &["From Media".into()]);
        }
        let response = send(path, lists.clone());
        assert_eq!(response.status, 200);
        assert_eq!(serde_json::from_slice::<Value>(&response.body).unwrap(), json!({"titles": 1}));
        assert_eq!(send(path, lists).status, 200);
        {
            let mut runtime = shared.lock().unwrap();
            runtime.put_collections("11", &[]);
            let tags = runtime.catalog.get("10").unwrap()["Collection"].as_array().unwrap();
            assert!(tags.iter().any(|tag| tag["tag"] == "From Media"));
        }
        assert_eq!(send(path, json!({"collections": []})).status, 200);
        let runtime = shared.lock().unwrap();
        let tags = runtime.catalog.get("10").unwrap()["Collection"].as_array().unwrap();
        assert_eq!(tags.iter().map(|tag| tag["tag"].as_str().unwrap()).collect::<Vec<_>>(), ["Personal"]);
        drop(runtime);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn source_peers_are_this_host_private_networks_tailscale_and_link_local() {
        for (peer, answered) in [
            ("127.0.0.1", true), ("127.8.9.10", true), ("::1", true),
            ("10.1.2.3", true), ("172.16.0.1", true), ("172.31.255.255", true), ("192.168.1.10", true),
            ("100.64.0.1", true), ("100.101.20.2", true), ("100.127.255.254", true),
            ("169.254.1.1", true), ("fd7a:115c:a1e0::1", true), ("fc00::1", true), ("fe80::1", true),
            ("febf::1", true), ("::ffff:192.168.1.10", true), ("::ffff:100.64.0.1", true),
            ("203.0.113.7", false), ("8.8.8.8", false), ("172.32.0.1", false), ("172.15.255.255", false),
            ("100.63.255.255", false), ("100.128.0.1", false), ("169.255.0.1", false),
            ("192.169.0.1", false), ("::ffff:203.0.113.7", false), ("2001:db8::1", false),
            ("2a00:1450:4001::1", false), ("fec0::1", false), ("0.0.0.0", false), ("::", false),
        ] {
            assert_eq!(source_peer(peer.parse().unwrap()), answered, "{peer}");
        }
    }

    /// A source at home naming rex by a host name with a global IPv6 reaches it over IPv6 since
    /// rex listens there: on the home network's /64 it is as local as 192.168.x. Only behind a
    /// home router (a private IPv4): a VPS's /64 can be shared with other customers.
    #[test]
    fn a_peer_on_the_home_ipv6_network_is_at_home_and_a_vps_neighbour_is_not() {
        let own = "2a01:4f8:c015:baa3::1".parse().ok();
        let home = home_prefix(own, "192.168.1.20".parse().ok());
        for (peer, at_home) in [
            ("2a01:4f8:c015:baa3::99", true),
            ("2a01:4f8:c015:baa3:78b4:6b3a:ca91:9d2e", true),
            ("2a01:4f8:c015:baa4::1", false),
            ("2a00:1450:4001::1", false),
        ] {
            assert_eq!(same_ipv6_network(peer.parse().unwrap(), home), at_home, "{peer}");
        }
        // A VPS: public IPv4, or none at all. Its /64 neighbours stay public.
        for ipv4 in ["203.0.113.7".parse().ok(), None] {
            let vps = home_prefix(own, ipv4);
            assert!(!same_ipv6_network("2a01:4f8:c015:baa3::99".parse().unwrap(), vps), "{ipv4:?}");
        }
        assert!(!same_ipv6_network("2a01:4f8:c015:baa3::99".parse().unwrap(), home_prefix(None, "192.168.1.20".parse().ok())));
    }

    /// rex-direct forwards rex's port from the internet, and the source API takes no token:
    /// a public peer gets the same authentication/unknown-route answer as any PMS path.
    /// Headers naming a local client cannot expose the source API.
    #[test]
    fn the_source_api_does_not_identify_itself_to_a_public_peer() {
        let dir = work("source-gate");
        let (shared, _) = runtime_with_episode(&dir);
        shared.lock().unwrap().put_source(Source::register("b", &json!({"url": "http://127.0.0.1:9"})).unwrap());
        let local: std::net::IpAddr = "192.168.1.2".parse().unwrap();
        let request = |method: &str, target: &str, headers: &[(&str, &str)]| Request {
            method: method.to_string(),
            target: target.to_string(),
            version: "HTTP/1.1".to_string(),
            headers: headers.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect(),
            body: br#"{"items": [], "url": "http://127.0.0.1:9"}"#.to_vec(),
            body_complete: true,
        };
        let forged = [("x-forwarded-for", "127.0.0.1"), ("host", "localhost")];
        for peer in ["203.0.113.7", "::ffff:203.0.113.7", "2001:db8::7"] {
            CONNECTION.with(|cell| cell.set(Some((peer.parse().unwrap(), local))));
            for (method, target) in [
                ("GET", "/rex/sources"),
                ("PUT", "/rex/sources/c"),
                ("DELETE", "/rex/sources/b"),
                ("DELETE", "/rex/sources/b/confirm/0123456789abcdef0123456789abcdef"),
                ("GET", "/rex/feed/b/items"),
                ("POST", "/rex/feed/b/items"),
                ("PUT", "/rex/feed/b/snapshot"),
                ("GET", "/rex/feed/b/matches"),
            ] {
                for headers in [&[][..], &forged[..]] {
                    let response = handle(&shared, &request(method, target, headers), target);
                    let ordinary = lock(&shared).route(&request(method, "/does-not-exist/leaf", headers));
                    assert_eq!((response.status, &response.content_type, &response.body),
                               (ordinary.status, &ordinary.content_type, &ordinary.body),
                               "{peer} {method} {target} {headers:?}");
                }
            }
        }
        let capture: Value = serde_json::from_str(include_str!("../../../tests/fixtures/pms_identity_2026_10_22.json")).unwrap();
        lock(&shared).token = Some("source-gate-token".to_string());
        for row in capture["public_rows"].as_array().unwrap().iter().filter(|row| {
            row["token"] == "valid" && row["path"].as_str().unwrap().starts_with("/rex/")
        }) {
            let method = row["method"].as_str().unwrap();
            let path = row["path"].as_str().unwrap();
            let response = handle(&shared, &request(method, path, &[("x-plex-token", "source-gate-token")]), path);
            assert_eq!(response.status as u64, row["status"].as_u64().unwrap(), "{method} {path}");
            assert_eq!(response.body, row["body"].as_str().unwrap().as_bytes(), "{method} {path}");
        }
        assert_eq!(shared.lock().unwrap().sources.len(), 1, "a refused PUT registered a source");
        for peer in ["127.0.0.1", "192.168.1.10", "100.101.20.2", "fd7a:115c:a1e0::1", "::ffff:10.0.0.5"] {
            CONNECTION.with(|cell| cell.set(Some((peer.parse().unwrap(), local))));
            assert_eq!(handle(&shared, &request("GET", "/rex/sources", &[]), "/rex/sources").status, 200, "{peer}");
        }
        CONNECTION.with(|cell| cell.set(None));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_delete_code_confirms_once_and_only_in_time() {
        let now = std::time::Instant::now();
        let code = "0123456789abcdef0123456789abcdef".to_string();
        let pending = (code.clone(), now + std::time::Duration::from_secs(DELETE_WINDOW));
        assert_eq!(confirms(Some(&pending), &code, now), (true, true), "the right code in time, spent by its use");
        assert_eq!(confirms(Some(&pending), "0123456789abcdef0123456789abcdee", now), (false, false), "a wrong code spends nothing");
        assert_eq!(confirms(Some(&pending), "0123", now), (false, false));
        assert_eq!(confirms(Some(&pending), "", now), (false, false));
        assert_eq!(confirms(None, &code, now), (false, false), "nothing asked for, or already used");
        let late = now + std::time::Duration::from_secs(DELETE_WINDOW);
        assert_eq!(confirms(Some(&pending), &code, late), (false, true), "expired: refused and forgotten");
    }

    /// The production server's Would I Lie to You? S03E01 (2026-10-16) as it held it: a WEB-DL
    /// release and the `S03E01.PROPER` NZB's archive member folded onto it at 21:45, the
    /// version with only its source fields. The start at 22:08 read the archive as its release,
    /// `aaf-wilty.301.rar`, and split it off into a show of that name.
    #[test]
    fn a_version_inside_an_archive_is_its_releases() {
        let web = "shows/Would.I.Lie.To.You.S03E09.Unseen.bits.UKTV.WEB-DL.AAC2.0.H.264-BTW/f28908120d6f4baa84e4ff62cb06b8f0.part01.rar/Would.I.Lie.To.You.S03E01.Jo.Brand.Carol.Vorderman.Russell.Howard.Larry.Lamb.UKTV.WEB-DL.AAC2.0.H.264-BTW.mkv";
        let proper = "shows/Would.I.Lie.To.You.S03E01.PROPER.WS.PDTV.XviD-aAF/aaf-wilty.301.rar/aaf-wilty.301.avi";
        let second = "shows/Would.I.Lie.To.You.S03E01.PROPER.WS.PDTV.XviD-aAF/aaf-wilty.302.rar/aaf-wilty.302.avi";
        let row = json!({"ratingKey": "160370", "type": "episode", "parentIndex": 3, "index": 1,
                         "_release": "Would.I.Lie.To.You.S03E09.Unseen.bits.UKTV.WEB-DL.AAC2.0.H.264-BTW", "_ids": {},
                         "Media": [{"_source": "usenet", "_sid": web, "_path": web, "_folder": ""},
                                   {"_source": "usenet", "_sid": proper, "_path": proper, "_folder": ""},
                                   {"_source": "usenet", "_sid": second, "_path": second, "_folder": ""}]});
        assert_eq!(version_release(&row, 0), Some("Would.I.Lie.To.You.S03E09.Unseen.bits.UKTV.WEB-DL.AAC2.0.H.264-BTW"));
        assert_eq!(version_release(&row, 1), Some("Would.I.Lie.To.You.S03E01.PROPER.WS.PDTV.XviD-aAF"));
        assert_eq!(version_release(&row, 2), Some("Would.I.Lie.To.You.S03E01.PROPER.WS.PDTV.XviD-aAF"));
        // A row split off a version takes the version's release and ids, never the archive's name.
        let mut split = row.as_object().unwrap().clone();
        let version = json!({"_source": "usenet", "_sid": proper, "_path": proper, "_ids": {"imdb": "tt1055238"}});
        take_release(&mut split, &version);
        assert_eq!(split["_release"], json!("Would.I.Lie.To.You.S03E01.PROPER.WS.PDTV.XviD-aAF"));
        assert_eq!(split["_ids"], json!({"imdb": "tt1055238"}));
        // A version folded since keeps what its source pushed.
        let pushed = json!({"_source": "usenet", "_sid": "one", "_path": "shows/one/f.mkv", "_release": "Other.Name.S03E01", "_ids": {"imdb": "tt1"}});
        let folded = tagged_media(&json!({"Media": [{"Part": []}], "_source": "usenet", "_sid": "one", "_path": "shows/one/f.mkv",
                                          "_release": "Other.Name.S03E01", "_ids": {"imdb": "tt1"}}));
        assert_eq!(folded[0]["_release"], pushed["_release"]);
        assert_eq!(folded[0]["_ids"], pushed["_ids"]);
    }

    /// Detective Conan S33E01, which TMDB numbers S1E1103 (the placement contract's own example,
    /// 2026-10-16): the placement is parsed, kept on the row, rebuilt from it for the blank-tile
    /// retry, and goes with its release when a version is split off.
    #[test]
    fn a_placement_is_kept_with_its_release() {
        let source = Source::new("zurg", "", None, None);
        let path = "shows/Detective.Conan.S33.1080p.WEB.H264-GRP/Detective.Conan.S33E01.mkv";
        let pushed = json!({"id": path, "path": path, "name": "Detective.Conan.S33.1080p.WEB.H264-GRP",
                            "ids": {"imdb": "tt0131179", "tmdb": 30983}, "kind": "episode", "season": 1, "episode": 1103});
        let item = Item::parse(&source, &pushed).unwrap();
        let placed = json!({"kind": "episode", "season": 1, "episode": 1103});
        assert_eq!(item.placed.as_ref(), Some(&placed));
        let arrival = item.arrival("zurg");
        assert_eq!((arrival.numbers, arrival.extra.get("_placed")), (Some((1, 1103)), Some(&placed)));
        let ids = arrival.extra.get("_ids").and_then(Value::as_object);
        assert_eq!(
            super::super::scan::identified_by(ids, arrival.extra.get("_placed"), "show"),
            Some(("show", Some(30983), Some("tt0131179".to_string()))),
            "placed with its ids: the title is theirs"
        );
        // A TMDB id set by hand names it in its library's kind; an IMDb or TVDB id alone names nothing.
        for (ids, want) in [
            (json!({"tmdb": "1428"}), Some(("show", Some(1428), None))),
            (json!({"imdb": "tt0383126"}), None),
            (json!({"tvdb": "73388"}), None),
        ] {
            assert_eq!(super::super::scan::identified_by(ids.as_object(), None, "show"), want, "{ids}");
        }
        assert_eq!(super::super::scan::identified_by(None, Some(&placed), "show"), None, "a placement with no ids names nothing");
        let row = json!({"type": "episode", "librarySectionID": 2, "_source": "zurg", "_sid": path, "_path": path,
                         "_release": "Detective.Conan.S33.1080p.WEB.H264-GRP", "_ids": item.ids, "_placed": placed,
                         "Media": [{"Part": [{"file": format!("/{path}"), "size": 1}]}]});
        let (_, again) = pushed_item(&row).unwrap();
        assert_eq!(Item::parse(&source, &again).unwrap().placed.as_ref(), Some(&placed), "rebuilt for retry_blank and the start");
        let range = Item::parse(&source, &json!({"id": path, "path": path, "kind": "episode", "season": 1, "episode": 1103, "episode_end": 1104})).unwrap();
        assert_eq!(range.placed, Some(json!({"kind": "episode", "season": 1, "episode": 1103, "episode_end": 1104})));
        // What rex does not know places nothing, and the name is not read instead.
        for odd in [json!({"kind": "show", "season": 1, "episode": 2}), json!({"season": 1, "episode": 2})] {
            let mut odd = odd;
            odd["id"] = json!(path);
            odd["path"] = json!(path);
            assert_eq!(Item::parse(&source, &odd).unwrap().placed, None, "{odd}");
        }
        let movie = Item::parse(&source, &json!({"id": path, "path": path, "kind": "movie", "season": 1, "episode": 2})).unwrap();
        assert_eq!(movie.placed, Some(json!({"kind": "movie"})));
        let mut split = row.as_object().unwrap().clone();
        take_release(&mut split, &json!({"_source": "zurg", "_sid": "other", "_path": "shows/Other/Other.S01E01.mkv"}));
        assert!(split.get("_placed").is_none(), "another release's placement is not the split row's");
    }

    /// The production server's The Boys S03E01 (2026-10-14): its pack was identified through
    /// the pack's IMDb id as one title, so E02-E08 carried the same guid on the same season and
    /// were folded onto it as versions.
    #[test]
    fn episodes_sharing_a_guid_are_not_versions_of_one_another() {
        let episode = |index: i64, file: &str| {
            json!({"ratingKey": format!("12523{index}"), "type": "episode", "librarySectionID": 2,
                   "parentRatingKey": "125247", "index": index, "guid": "plex://movie/fa2808235df1f6cc0b74a3df",
                   "_sid": format!("shows/The.Boys.S03.2022.BDRemux.1080p.Ukr.Eng/{file}")})
        };
        let first = episode(1, "The.Boys.S03E01.Payback.1080p.BDRemux.UkrEng.mkv");
        let second = episode(2, "The.Boys.S03E02.The.Only.Man.in.the.Sky.1080p.BDRemux.UkrEng.mkv");
        assert!(version_slot(&first).is_some());
        assert_ne!(version_slot(&first), version_slot(&second));
        let mut again = second.clone();
        again["_sid"] = json!("shows/The.Boys.S03.2160p/The.Boys.S03E02.2160p.mkv");
        assert_eq!(version_slot(&second), version_slot(&again), "another release of E02 is still a version of it");
    }

    /// A show's edits reach the show its episodes moved to field by field: what the target has
    /// no edit of its own for is carried, what it has stays; a picked poster likewise, unless
    /// the target's own is locked.
    #[test]
    fn a_moved_shows_edits_fill_only_what_the_target_left_alone() {
        let dir = work("carry");
        let (shared, _) = runtime_with_episode(&dir);
        let mut guard = shared.lock().unwrap();
        let picked = "https://image.tmdb.org/t/p/original/ours.jpg";
        guard.catalog.get_mut("10").unwrap().as_object_mut().unwrap().extend([
            ("title".to_string(), json!("Ours")), ("titleSort".to_string(), json!("Ours, The")),
            ("summary".to_string(), json!("As we tell it.")), ("Label".to_string(), json!([{"tag": "Kyoto"}])),
            ("_poster_url".to_string(), json!(picked)), ("thumb".to_string(), json!("/library/metadata/10/thumb/5")),
            ("Field".to_string(), json!([{"locked": true, "name": "title"}, {"locked": true, "name": "thumb"}])),
        ]);
        guard.edits.insert("10".to_string(), json!({"title": "Ours", "titleSort": "Ours, The", "summary": "As we tell it.",
                                                    "Label": [{"tag": "Kyoto"}], "Field": [{"locked": true, "name": "title"}]})
            .as_object().unwrap().clone());
        for (key, own) in [("20", json!({"title": "Theirs"})), ("21", json!({}))] {
            guard.catalog.add(json!({"ratingKey": key, "key": format!("/library/metadata/{key}/children"), "type": "show",
                                     "title": "Theirs", "librarySectionID": 1, "thumb": format!("/library/metadata/{key}/thumb/1")}));
            if !own.as_object().unwrap().is_empty() {
                guard.edits.insert(key.to_string(), own.as_object().unwrap().clone());
            }
        }
        guard.catalog.get_mut("21").unwrap()["Field"] = json!([{"locked": true, "name": "thumb"}]);
        guard.catalog.get_mut("21").unwrap()["_poster_url"] = json!("https://image.tmdb.org/t/p/original/theirs.jpg");
        guard.carry_edits("10", "20");
        guard.carry_edits("10", "21");
        let (twenty, twenty_one) = (guard.catalog.get("20").unwrap().clone(), guard.catalog.get("21").unwrap().clone());
        assert_eq!((&twenty["title"], &twenty["titleSort"], &twenty["summary"], &twenty["Label"]),
                   (&json!("Theirs"), &json!("Ours, The"), &json!("As we tell it."), &json!([{"tag": "Kyoto"}])), "its own title stays");
        assert_eq!(twenty["_poster_url"], json!(picked));
        assert!(twenty["thumb"].as_str().is_some_and(|thumb| thumb.starts_with("/library/metadata/20/thumb/")));
        assert_eq!(guard.edits["20"]["title"], json!("Theirs"));
        assert_eq!(guard.edits["20"]["summary"], json!("As we tell it."), "kept as its own edit across a restart");
        assert_eq!(twenty_one["title"], json!("Ours"), "no edit of its own: the moved show's title");
        assert_eq!(twenty_one["_poster_url"], json!("https://image.tmdb.org/t/p/original/theirs.jpg"), "its own locked poster stays");
        assert_eq!(twenty_one["Field"], json!([{"locked": true, "name": "thumb"}, {"locked": true, "name": "title"}]), "locks joined");
        drop(guard);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// rex-fun's two libraries, each with a folder per zurg mount, and its feed rows from the
    /// folders no Location held (`fun_unheld_folders_1019.json`), which went to the first
    /// library of their kind. Its zurgs declaring libraries for some of those folders: each
    /// titled library is made once, on the declaring source's mount, except where a library of
    /// that type already names the directory (`anime`, in TV Shows for every mount); the rows
    /// then belong to them, a type a folder does not title still to the first of its kind.
    #[test]
    fn declared_directories_get_libraries_and_their_files_follow() {
        let dir = work("declared");
        let fixture: Value = serde_json::from_str(include_str!("../../../tests/fixtures/feed/fun_unheld_folders_1019.json")).unwrap();
        let catalog_path = dir.join("catalog.json");
        let catalog = json!({"machineIdentifier": "feed-test-machine", "friendlyName": "feed-test",
                             "sections": fixture["sections"], "items": fixture["items"]});
        std::fs::write(&catalog_path, serde_json::to_vec(&catalog).unwrap()).unwrap();
        let mut runtime = Runtime::load(RuntimeOptions { catalog: catalog_path, state: Some(dir.join("no-state")), ..RuntimeOptions::default() }).unwrap();
        let rd = Source::register("rd", &json!({"url": "http://127.0.0.1:9", "mount": "/mnt/zurg", "directories": [
            {"name": "anime", "shows": "Anime"},
            {"name": "OnePieceLatest", "shows": "One Piece"},
            {"name": "music", "shows": "Music Shows", "movies": "Music Films"}]})).unwrap();
        let usenet = Source::register("usenet", &json!({"url": "http://127.0.0.1:9", "mount": "/mnt/zurg_usenet",
                                                         "directories": [{"name": "recent", "movies": "Recent"}]})).unwrap();
        let plain = Source::register("other", &json!({"url": "http://127.0.0.1:9"})).unwrap();
        runtime.declare_libraries(&rd);
        runtime.declare_libraries(&usenet);
        runtime.declare_libraries(&plain);
        let made = |runtime: &Runtime| -> Vec<(String, String, String, Vec<String>)> {
            runtime.catalog.sections.iter().map(|section| (string_value(&section["key"]), string_value(&section["type"]),
                string_value(&section["title"]), runtime.locations(section))).collect()
        };
        let sections = made(&runtime);
        let want = |key: &str, kind: &str, title: &str, folder: &str| (key.to_string(), kind.to_string(), title.to_string(), vec![folder.to_string()]);
        assert_eq!(sections[2..], [want("3", "show", "One Piece", "/mnt/zurg/OnePieceLatest"), want("4", "movie", "Music Films", "/mnt/zurg/music"),
                                   want("5", "show", "Music Shows", "/mnt/zurg/music"), want("6", "movie", "Recent", "/mnt/zurg_usenet/recent")]);
        assert_eq!(runtime.added_sections.len(), 4, "kept in the state as Add Library's are");
        runtime.declare_libraries(&rd);
        runtime.declare_libraries(&usenet);
        assert_eq!(made(&runtime), sections, "registering again makes nothing");
        // A source with no mount: beside the first library's folder, as the seed puts its own.
        let bare = Source::register("bare", &json!({"url": "http://127.0.0.1:9", "directories": [{"name": "kids", "movies": "Kids"}]})).unwrap();
        runtime.declare_libraries(&bare);
        assert_eq!(made(&runtime).last(), Some(&want("7", "movie", "Kids", "/mnt/zurg_tb/kids")));
        runtime.catalog.sections.pop();

        fn pick(runtime: &Runtime, source: &Source, file: &str, kind: Option<&str>) -> String {
            let path = source.path_under_mount(file).unwrap();
            let mut pushed = json!({"id": path, "path": path, "file": file, "media_info": {"streams": [{"codec_type": "video"}]}});
            if let Some(kind) = kind {
                pushed["kind"] = json!(kind);
                pushed["ids"] = json!({"tmdb": 1});
            }
            runtime.feed_library(&Item::parse(source, &pushed).unwrap()).map(|library| library.title).unwrap_or_default()
        }
        let mut seen = Vec::new();
        for row in fixture["items"].as_array().unwrap() {
            let file = row.pointer("/Media/0/Part/0/file").and_then(Value::as_str).unwrap();
            let source = if file.starts_with("/mnt/zurg_usenet/") { &usenet } else { &rd };
            let kind = if row["type"] == "movie" { "movie" } else { "episode" };
            seen.push((file.split('/').nth(3).unwrap().to_string(), kind, pick(&runtime, source, file, Some(kind))));
        }
        let expect = |folder: &str, kind: &'static str, title: &str| (folder.to_string(), kind, title.to_string());
        assert_eq!(seen, [
            expect("recent", "episode", "TV Shows"),        // `recent` titles films only
            expect("music", "episode", "Music Shows"),      // not TV Shows, which is merely beside Music Films
            expect("audiobooks", "movie", "Movies"),        // declared by nobody
            expect("OnePieceLatest", "episode", "One Piece"),
            expect("recent", "movie", "Recent"),
            expect("audiobooks", "episode", "TV Shows"),
            expect("music", "movie", "Music Films"),
        ]);
        let unplaced = "/mnt/zurg/music/[KH] Sword Art Online - Extra Edition (BD 1920x1080 x264-10bit FLAC) [Dual-Audio]/Extra.mkv";
        assert_eq!(pick(&runtime, &rd, unplaced, None), "Music Films", "an unplaced file goes to the folder's movie library");
        let anime = "/mnt/zurg/anime/[SubsPlease] Frieren - 01 (1080p) [ABCD1234]/[SubsPlease] Frieren - 01 (1080p) [ABCD1234].mkv";
        assert_eq!(pick(&runtime, &rd, anime, Some("episode")), "TV Shows", "a folder TV Shows names stays there");
        // Another source pushing a declared directory fills the same library.
        let usenet_music = "/mnt/zurg_usenet/music/Release/Release.S01E01.mkv";
        assert_eq!(pick(&runtime, &usenet, usenet_music, Some("episode")), "Music Shows");

        // A library a person deleted is not made again; its files go to the first of their kind.
        let one_piece = runtime.catalog.sections.iter().position(|section| section["title"] == "One Piece").unwrap();
        let gone = runtime.catalog.sections.remove(one_piece);
        runtime.deleted_locations.extend(runtime.locations(&gone).into_iter().map(|path| json!({"path": path, "type": "show"})));
        runtime.declare_libraries(&rd);
        assert!(runtime.catalog.sections.iter().all(|section| section["title"] != "One Piece"), "made again");
        assert_eq!(runtime.deleted_locations, [json!({"path": "/mnt/zurg/OnePieceLatest", "type": "show", "told": true})], "said once");
        let latest = row_file(&fixture, "OnePieceLatest");
        assert_eq!(pick(&runtime, &rd, &latest, Some("episode")), "TV Shows");
        let _ = std::fs::remove_dir_all(&dir);

        fn row_file(fixture: &Value, folder: &str) -> String {
            fixture["items"].as_array().unwrap().iter().filter_map(|row| row.pointer("/Media/0/Part/0/file").and_then(Value::as_str))
                .find(|file| file.split('/').nth(3) == Some(folder)).unwrap().to_string()
        }
    }
}

fn is_playlist(file: &str) -> bool {
    file.to_ascii_lowercase().ends_with(".m3u8")
}

/// Whether two Media have the same tracks at the same indexes, so that what a person chose on one
/// still names a track of the other.
pub(super) fn same_streams(one: &Value, other: &Value) -> bool {
    let tracks = |media: &Value| stream_layout(media).into_iter().map(|(index, codec, _)| (index, codec)).collect::<Vec<_>>();
    tracks(one) == tracks(other)
}

/// A Media's embedded streams as the conversion addresses them: index and codec. A stored
/// Part holds them packed (`catalog::part_streams`).
/// A Part's streams as a conversion reads them: index, codec, and whether the picture is
/// interlaced (`scanType`), which decides whether it is deinterlaced.
fn stream_layout(media: &Value) -> Vec<(i64, String, Option<String>)> {
    let part = media.pointer("/Part/0").cloned().unwrap_or_default();
    crate::catalog::part_streams(&part).iter()
        .filter_map(|stream| Some((
            stream.get("index")?.as_i64()?,
            stream.get("codec").and_then(Value::as_str).unwrap_or_default().to_string(),
            stream.get("scanType").and_then(Value::as_str).map(str::to_string),
        )))
        .collect()
}

/// Whether `row` can take `item` without its probe: whether the version `item` names keeps the
/// same `probe` with nothing on the row waiting for one, and whether the item would turn into a
/// row of its own -- an extra out of a title, or a version leaving a row of several
/// (`version_leaves`), which a person's match prevents -- which needs it.
fn probe_kept(row: &Value, source: &str, item: &Item, probe: &str, library: &str) -> (bool, bool) {
    let at = item_at(row, source, &item.id);
    let same = at.is_some_and(|(index, part)| {
        let own = row.pointer(&format!("/Media/{index}/Part/{part}")).filter(|part| part.get("_sid").is_some());
        !row.get("_probePending").is_some_and(truthy)
            && own.map_or_else(|| row.pointer(&format!("/Media/{index}/_probe")), |part| part.get("_probe")).and_then(Value::as_str) == Some(probe)
    });
    let titled = matches!(row.get("type").and_then(Value::as_str), Some("episode" | "movie"));
    (same, item.extra.is_some() && titled || version_leaves(row, source, item, library) || part_leaves(row, source, item))
}

/// Whether `row`, an episode, is not the episode of Plex's its source placed it on: every version
/// placed alike on one episode's ids (`tmdb_episode`, `tvdb_episode`, `imdb_episode`), none of which
/// the row's Guids, Plex's own for the episode it sits on, list. A person's locked index keeps the row where they put it. On fun
/// (2026-12-17) twelve Animaniacs episodes sat one number off their files -- S1E45 "Wakko's America"
/// held Four Score and Seven Migraines Ago, placed on TMDB episode 1906438, Plex's S1E44 -- under
/// index locks a repair had set; once unlocked, every push of the same placement changed nothing.
fn elsewhere_than_placed(row: &Value, item: &Item) -> bool {
    let wanted = super::scan::placed_episode_guids(item.placed.as_ref());
    if wanted.is_empty()
        || row.get("type").and_then(Value::as_str) != Some("episode")
        || row.as_object().is_some_and(|row| super::edit::field_locked(row, "index"))
    {
        return false;
    }
    // Every version placed on this episode: each shares an id with the push. A source pushes a row's
    // versions one at a time, so the others may still hold fewer of its ids (a TMDB id alone, before
    // its TVDB id came); one placed on another episode holds none of them.
    let alike = versions(row).iter().all(|(_, _, index)| {
        super::scan::placed_episode_guids(version_placed(row, *index)).iter().any(|id| wanted.contains(id))
    });
    let own: Vec<&str> = row
        .get("Guid")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|guid| guid.get("id").and_then(Value::as_str))
        .collect();
    // Judged only by a scheme the row's Guids name at all: one Plex lists no id of says nothing.
    let judged = wanted.iter().any(|id| own.iter().any(|own| own.split("://").next() == id.split("://").next()));
    // Nor is it the episode where its ids say as much against it as for it: Plex's agent gives QI's
    // "Jolly" the TVDB id of VG Part One, so a VG Part One file placed by both ids, its TMDB one
    // another of Plex's episodes', sat on Jolly (rex-fun, 2026-12-19; `identify::placed_fit`).
    let here = row.get("parentIndex").and_then(Value::as_i64).zip(row.get("index").and_then(Value::as_i64));
    let at_numbers = here.is_some() && super::scan::placed_numbers(item.placed.as_ref()) == here;
    alike && judged && crate::identify::placed_fit(row, &wanted, at_numbers) <= 0
}

/// Whether `item`, a version of `row` holding several, leaves it to be placed on its own: its
/// source places it on other numbers than the row's, or it goes to a `library` of the other kind
/// than the row is. Other numbers alone once did, so a film's version placed as an episode stayed:
/// a Discord user's two releases of Primal (2019) S03, which DMM once placed as the 2019 film, were
/// a film holding both S03E01s and eighteen films of one; placed as the show's S3E1-E10
/// (2026-11-04), the eighteen moved to the show, and for the row of two the feed answered
/// `updated`, moved nothing, and no snapshot asked for it again. The library, not the item's
/// `kind`: a rex with no show library (or a `library` the source names) takes an episode as a film,
/// and a version leaving for that split into films of one on new keys, which then answered
/// `updated` on every push. A film's version leaves for a show only once its source numbered it: a
/// film of one version placed as an episode with no numbers stays the film (`number_unplaced` numbers new rows only),
/// and a film of two so placed ended on the leaving version's new key, its play count lost. Both ways
/// it is the source's placement that moves it (numbers are an episode's): a push with no `kind`
/// keeps what the row is, whichever library its file's folder picks. A row of one version is
/// identified again on its key instead (`upsert`'s `reidentify`).
fn version_leaves(row: &Value, source: &str, item: &Item, library: &str) -> bool {
    let here = row.get("parentIndex").and_then(Value::as_i64).zip(row.get("index").and_then(Value::as_i64));
    let numbers = super::scan::placed_numbers(item.placed.as_ref());
    let elsewhere = match (row.get("type").and_then(Value::as_str), library) {
        (Some("movie"), "show") => numbers.is_some(),
        (Some("episode"), "movie") => item.kind() == Some("movie"),
        // Numbers that are not the row's move a version, unless the row is the episode its source
        // placed it on by id: placed by TMDB's or TVDB's episode id, the file sits under Plex's numbers
        // for it, which need not be its source's (Animaniacs' Four Score and Seven Migraines Ago, sent
        // as TMDB's S1E45, is Plex's S1E44), and every push asked for it whole again.
        (Some("episode"), _) => {
            numbers.is_some_and(|numbers| here != Some(numbers)) && !lists_placed_episode(row, item)
                || on_another_show(row, source, item, library)
        }
        _ => false,
    };
    elsewhere && versions(row).len() > 1
}

/// Whether `row`'s Guids, Plex's for the episode it is, list an id its source placed `item` by.
fn lists_placed_episode(row: &Value, item: &Item) -> bool {
    let wanted = super::scan::placed_episode_guids(item.placed.as_ref());
    // and contradicts fewer than it lists: QI's "Jolly" lists VG Part One's TVDB id beside its own
    // TMDB one, and is not VG Part One (`identify::placed_fit`)
    !wanted.is_empty() && crate::identify::placed_lists(row, &wanted) && crate::identify::placed_fit(row, &wanted, false) > 0
}

/// Whether `item` places its file on a show its source names itself (`scan::source_named`) that
/// `row`, an episode, is not under. zurg placed One Pace's files by One Piece's ids until DMM numbered
/// One Pace as its own show, then pushed them again with `kind: episode`, no ids and one `release`
/// (2026-11-09): the rows stayed under One Piece, or the show they sat in was retitled "One Pace"
/// beside the one made for the rest. A show of another name its release already sat in, under the
/// same `release`, is the same show renamed (`refresh_source_title`, as a channel renamed is).
fn on_another_show(row: &Value, source: &str, item: &Item, library: &str) -> bool {
    if row.get("type").and_then(Value::as_str) != Some("episode") || !super::scan::source_named(Some(&item.ids), item.placed.as_ref(), library) {
        return false;
    }
    let show = format!("title:{}", crate::hierarchy::fold_title(&item.name).to_lowercase());
    let identity = row.get("_identity").and_then(Value::as_str).unwrap_or_default();
    let index = item_at(row, source, &item.id).map_or(0, |(index, _)| index);
    let renamed = identity.starts_with("title:") && version_group(row, index).as_deref() == Some(item.release.as_str());
    identity != show && !renamed
}

/// Whether `item`, a Part of a Media of several on `row`, leaves it to be placed on its own: its
/// source numbers it another part or none, or places it elsewhere than the Media was placed (a
/// push with no placement leaves it where it is). The fold joins it again where it belongs.
fn part_leaves(row: &Value, source: &str, item: &Item) -> bool {
    let Some((index, part)) = item_at(row, source, &item.id) else { return false };
    let Some(parts) = row.pointer(&format!("/Media/{index}/Part")).and_then(Value::as_array).filter(|parts| parts.len() > 1) else {
        return false;
    };
    parts[part].get("_part").and_then(Value::as_i64) != item.part
        || item.placed.is_some() && version_placed(row, index) != item.placed.as_ref()
}
