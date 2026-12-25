//! Subtitle search and automatic subtitles from Plex's own provider, each candidate measured
//! against the release and corrected before it is kept.
//!
//! Measured 2026-10-20 (`probes/subsbench/README.md`, `tests/fixtures/subtitles/`): Plex's first
//! result is in sync for about half the releases that have a readable candidate, and every
//! such release has a candidate in sync or fixed by a constant shift or a frame-rate ratio.
//! Coverage is no lever (the Stremio OpenSubtitles addon found no title Plex's provider
//! lacked), measuring is. So rex ranks the candidates by their release names, measures the
//! top few against the release's own embedded text track or its audio, keeps one in sync or
//! corrects one that is off, and stores it as UTF-8.

use super::upstream;
use super::*;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

// -- the meter (probes/subsbench/measure.py) ---------------------------------------------

/// One frame of the speech and cue masks, seconds.
pub(crate) const FRAME: f64 = 0.032;
/// One reference window, seconds.
pub(crate) const WIN: f64 = 90.0;
/// Where the windows sit, as fractions of the runtime.
pub(crate) const FRACTIONS: [f64; 6] = [0.1, 0.25, 0.4, 0.55, 0.7, 0.85];
const LAG: f64 = 30.0;
/// A joint peak this many deviations above the curve's mean is a reading.
const Z: f64 = 3.0;
/// A window agrees with the joint lag within this many seconds.
const AGREE: f64 = 0.5;
/// The frame-rate ratios a candidate is also tried under: a subtitle timed for 25 fps
/// against a 23.976 release drifts by 4% across the film.
pub(crate) const RATIOS: [(&str, f64); 9] = [
    ("1", 1.0),
    ("25/23.976", 25.0 / 23.976),
    ("23.976/25", 23.976 / 25.0),
    ("24/23.976", 24.0 / 23.976),
    ("23.976/24", 23.976 / 24.0),
    ("25/24", 25.0 / 24.0),
    ("24/25", 24.0 / 25.0),
    ("30/29.97", 30.0 / 29.97),
    ("29.97/30", 29.97 / 30.0),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    InSync,
    Shift,
    Fps,
    Broken,
    Unknown,
}

impl Verdict {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Verdict::InSync => "in_sync",
            Verdict::Shift => "shift",
            Verdict::Fps => "fps",
            Verdict::Broken => "broken",
            Verdict::Unknown => "unknown",
        }
    }
}

/// What the meter read off one candidate: its verdict, the frame-rate ratio and the lag
/// (positive: the subtitle is late) at that ratio.
#[derive(Clone, Debug)]
pub(crate) struct Reading {
    pub verdict: Verdict,
    pub ratio: &'static str,
    pub factor: f64,
    pub offset: f64,
    pub z: f64,
}

impl Reading {
    fn unknown() -> Self {
        Reading { verdict: Verdict::Unknown, ratio: "1", factor: 1.0, offset: 0.0, z: 0.0 }
    }
}

/// Python's `round(x, digits)` for the meter's values, which never sit on a tie.
fn rounded(value: f64, digits: i32) -> f64 {
    let scale = 10f64.powi(digits);
    (value * scale).round() / scale
}

/// The correlation of `cues`' mask against one window's speech for every lag within LAG
/// (index k is a lag of k - pad frames), or None when the window holds too few cues or too
/// little speech to say anything. The mask and the speech are +-1 encoded, as ffsubsync's are.
/// Computed exactly from the cue mask's runs and the speech's prefix sums: measure.py's FFT
/// gives the same integers to float noise, and rex keeps its crate set.
fn lag_curve(speech: &[u8], cues: &[(f64, f64)], start: f64) -> Option<Vec<f64>> {
    let n = speech.len();
    let spoken = speech.iter().filter(|frame| **frame != 0).count();
    if n == 0 || (spoken as f64 / n as f64) < 0.02 {
        return None;
    }
    let pad = (LAG / FRAME) as usize;
    let total = n + 2 * pad;
    let mut mask = vec![false; total];
    let lo = start - LAG;
    let mut covered = 0;
    for &(a, b) in cues {
        if b < lo || a > start + WIN + LAG {
            continue;
        }
        let i = (((a - lo) / FRAME) as i64).max(0) as usize;
        let j = (((b - lo) / FRAME) as i64).clamp(0, total as i64) as usize;
        if i < j {
            mask[i..j].iter_mut().for_each(|frame| *frame = true);
        }
        if a < start + WIN && b > start {
            covered += 1;
        }
    }
    if covered < 3 {
        return None;
    }
    let mut prefix = Vec::with_capacity(n + 1);
    prefix.push(0_i64);
    for frame in speech {
        prefix.push(prefix.last().copied().unwrap_or(0) + i64::from(*frame != 0));
    }
    let mut runs = Vec::new();
    let mut at = 0;
    while at < total {
        if mask[at] {
            let begin = at;
            while at < total && mask[at] {
                at += 1;
            }
            runs.push((begin as i64, at as i64));
        } else {
            at += 1;
        }
    }
    // r[k] = sum_t c[t+k] s[t] = 4 A(k) - 2 M(k) - 2 V + n, with A the speech the mask covers
    // at lag k and M the mask's frames inside the window.
    let lags = (2 * pad + 1) as i64;
    let (n_i, voiced) = (n as i64, prefix[n]);
    let mut curve = vec![n_i - 2 * voiced; lags as usize];
    for (begin, end) in runs {
        // The run reaches the window only for lags in (begin - n, end).
        for k in (begin - n_i + 1).max(0)..end.min(lags) {
            let from = if k <= begin { begin - k } else { 0 };
            let to = if k >= end - n_i { end - k } else { n_i };
            curve[k as usize] += 4 * (prefix[to as usize] - prefix[from as usize]) - 2 * (to - from);
        }
    }
    Some(curve.into_iter().map(|value| value as f64).collect())
}

/// The curve's peak: its lag in seconds and how many deviations it stands above the mean.
fn peak(curve: &[f64]) -> (f64, f64) {
    let pad = (curve.len() - 1) / 2;
    let mut best = 0;
    for (index, value) in curve.iter().enumerate() {
        if *value > curve[best] {
            best = index;
        }
    }
    let mean = curve.iter().sum::<f64>() / curve.len() as f64;
    let deviation = (curve.iter().map(|value| (value - mean).powi(2)).sum::<f64>() / curve.len() as f64).sqrt();
    let deviation = if deviation == 0.0 { 1.0 } else { deviation };
    (rounded((best as f64 - pad as f64) * FRAME, 2), rounded((curve[best] - mean) / deviation, 1))
}

/// measure.py's `measure`: each window's lag curve summed into one joint curve per frame-rate
/// ratio. The ratio whose joint peak stands highest wins (1, the true rate, by a 10% margin);
/// a window agrees when its own peak sits within AGREE of the joint one. A reading needs a
/// joint peak Z deviations up and three agreeing windows, at least half of those that say
/// anything; otherwise the windows disagree (`broken`, another cut) or nothing is read.
pub(crate) fn measure(windows: &[(f64, Vec<u8>)], cues: &[(f64, f64)]) -> Reading {
    let mut best: Option<(Reading, usize, usize)> = None;
    for (name, factor) in RATIOS {
        let scaled = cues.iter().map(|(a, b)| (a * factor, b * factor)).collect::<Vec<_>>();
        let curves = windows.iter().map(|(start, speech)| lag_curve(speech, &scaled, *start)).collect::<Vec<_>>();
        let used = curves.iter().flatten().collect::<Vec<_>>();
        let Some(first) = used.first() else { continue };
        let mut joint = vec![0.0; first.len()];
        for curve in &used {
            joint.iter_mut().zip(curve.iter()).for_each(|(sum, value)| *sum += value);
        }
        let (lag, z) = peak(&joint);
        let agree = used.iter().filter(|curve| (peak(curve).0 - lag).abs() <= AGREE).count();
        let better = match &best {
            None => true,
            Some((reading, _, _)) => z > reading.z * if reading.ratio == "1" { 1.1 } else { 1.0 },
        };
        if better {
            best = Some((Reading { verdict: Verdict::Unknown, ratio: name, factor, offset: lag, z }, used.len(), agree));
        }
    }
    let Some((mut reading, windows, agree)) = best else {
        return Reading::unknown();
    };
    reading.verdict = if reading.z < Z || agree < 3 {
        Verdict::Unknown
    } else if agree * 2 < windows {
        Verdict::Broken
    } else if reading.ratio != "1" {
        Verdict::Fps
    } else if reading.offset.abs() <= 0.5 {
        Verdict::InSync
    } else {
        Verdict::Shift
    };
    reading
}

/// variant.py's `energy_mask`, the detector rex can run with no model: 16 kHz mono PCM that
/// FFmpeg band-passed to 300-3400 Hz, RMS per 512 samples (32 ms) in dB, speech where it is
/// above the window's median. It decides about half as often as Silero and agrees with it
/// when it does (README, "What it found").
pub(crate) fn energy_mask(pcm: &[i16]) -> Vec<u8> {
    let decibels = pcm
        .chunks_exact(512)
        .map(|frame| {
            let power = frame.iter().map(|sample| f64::from(*sample).powi(2)).sum::<f64>() / 512.0;
            20.0 * (power.sqrt() + 1.0).log10()
        })
        .collect::<Vec<_>>();
    if decibels.is_empty() {
        return Vec::new();
    }
    // numpy's percentile: linear between the two closest ranks.
    let mut sorted = decibels.clone();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let rank = 0.5 * (sorted.len() - 1) as f64;
    let (low, high) = (rank.floor() as usize, rank.ceil() as usize);
    let median = sorted[low] + (sorted[high] - sorted[low]) * (rank - low as f64);
    decibels.iter().map(|value| u8::from(*value > median)).collect()
}

/// A text track's cues as the same mask over a window: what the meter reads the candidates
/// against when the release carries a text subtitle of its own. Aligning against it agreed
/// with the audio meter on 20 of 20 in sync, 4 of 4 shifts and 4 of 6 frame-rate errors.
pub(crate) fn cue_mask(cues: &[(f64, f64)], start: f64) -> Vec<u8> {
    let frames = (WIN / FRAME) as usize;
    let mut mask = vec![0_u8; frames];
    for &(a, b) in cues {
        if b <= start || a >= start + WIN {
            continue;
        }
        let i = (((a - start) / FRAME) as i64).max(0) as usize;
        let j = (((b - start) / FRAME) as i64).clamp(0, frames as i64) as usize;
        if i < j {
            mask[i..j].iter_mut().for_each(|frame| *frame = 1);
        }
    }
    mask
}

/// Where the six windows start for a runtime of `duration_ms`: measure.py's
/// `round(duration * fraction, 1)`.
pub(crate) fn window_starts(duration_ms: i64) -> Vec<f64> {
    FRACTIONS.iter().map(|fraction| rounded(duration_ms as f64 / 1000.0 * fraction, 1)).collect()
}

// -- text ------------------------------------------------------------------------------

/// Windows-1252's 0x80-0x9F; the five holes keep their C1 code points, as Windows maps them.
const CP1252_HIGH: [char; 32] = [
    '\u{20AC}', '\u{81}', '\u{201A}', '\u{192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{2C6}', '\u{2030}', '\u{160}', '\u{2039}', '\u{152}', '\u{8D}', '\u{17D}', '\u{8F}',
    '\u{90}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{2DC}', '\u{2122}', '\u{161}', '\u{203A}', '\u{153}', '\u{9D}', '\u{17E}', '\u{178}',
];

fn cp1252_char(byte: u8) -> char {
    match byte {
        0x80..=0x9F => CP1252_HIGH[(byte - 0x80) as usize],
        other => other as char,
    }
}

fn cp1252_byte(character: char) -> Option<u8> {
    match character as u32 {
        code @ (0..=0x7F | 0xA0..=0xFF) => Some(code as u8),
        _ => CP1252_HIGH.iter().position(|high| *high == character).map(|at| 0x80 + at as u8),
    }
}

/// measure.py's count of `Ã[\x80-\xbf]|â€|â™`: UTF-8 read once more as Windows-1252.
pub(crate) fn mojibake(text: &str) -> usize {
    let characters = text.chars().collect::<Vec<_>>();
    let (mut count, mut at) = (0, 0);
    while at + 1 < characters.len() {
        let next = characters[at + 1];
        let hit = match characters[at] {
            'Ã' => ('\u{80}'..='\u{BF}').contains(&next),
            'â' => next == '€' || next == '™',
            _ => false,
        };
        if hit {
            count += 1;
            at += 2;
        } else {
            at += 1;
        }
    }
    count
}

/// Each run of characters that is UTF-8 read as Windows-1252 read back as UTF-8: a lead byte's
/// character followed by its continuation bytes' characters. Text in any other script, and a
/// real `Ã` before an ordinary letter, are left as they are.
fn unmangle(text: &str) -> String {
    let characters = text.chars().collect::<Vec<_>>();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < characters.len() {
        let follow = match cp1252_byte(characters[at]) {
            Some(0xC2..=0xDF) => 1,
            Some(0xE0..=0xEF) => 2,
            Some(0xF0..=0xF4) => 3,
            _ => 0,
        };
        let bytes = characters
            .get(at..=at + follow)
            .filter(|_| follow > 0)
            .and_then(|run| run.iter().map(|character| cp1252_byte(*character)).collect::<Option<Vec<_>>>())
            .filter(|bytes| bytes[1..].iter().all(|byte| (0x80..=0xBF).contains(byte)));
        match bytes.as_deref().and_then(|bytes| std::str::from_utf8(bytes).ok()) {
            Some(decoded) => {
                out.push_str(decoded);
                at += follow + 1;
            }
            None => {
                out.push(characters[at]);
                at += 1;
            }
        }
    }
    out
}

/// A downloaded subtitle as UTF-8 text, and how much mojibake it arrived with. A BOM is
/// dropped; bytes that are not UTF-8 are Windows-1252; provider files that are UTF-8 read
/// once as Windows-1252 and saved again (`â™ª` for `♪`, measured 2026-10-20) are put back
/// when that leaves less of it.
pub(crate) fn decode_text(raw: &[u8]) -> (String, usize) {
    let raw = raw.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(raw);
    let mut text = match std::str::from_utf8(raw) {
        Ok(text) => text.to_string(),
        Err(_) => raw.iter().map(|byte| cp1252_char(*byte)).collect(),
    };
    let found = mojibake(&text);
    // Twice: a file mangled twice over reads right after the second pass.
    for _ in 0..2 {
        let repaired = unmangle(&text);
        if mojibake(&repaired) >= mojibake(&text) {
            break;
        }
        text = repaired;
    }
    (text, found)
}

fn time_pattern() -> &'static regex::Regex {
    static PATTERN: OnceLock<regex::Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        regex::Regex::new(r"(?:(\d+):)?(\d{1,2}):(\d{2})([,.])(\d{1,3})(\s*-->\s*)(?:(\d+):)?(\d{1,2}):(\d{2})([,.])(\d{1,3})")
            .expect("the timing pattern compiles")
    })
}

/// `h:mm:ss,fff` to seconds. The fraction is read as written (`,05` is 50 ms): measure.py's
/// `int(str(int(g)).ljust(3, '0'))` read `,050` as 500 ms.
fn seconds(hours: Option<&str>, minutes: &str, secs: &str, fraction: &str) -> f64 {
    let number = |text: &str| text.parse::<f64>().unwrap_or(0.0);
    let millis = format!("{fraction:0<3}");
    hours.map_or(0.0, number) * 3600.0 + number(minutes) * 60.0 + number(secs) + number(&millis[..3]) / 1000.0
}

fn is_ass(text: &str) -> bool {
    !text.contains("-->") && text.lines().any(|line| line.trim_start().starts_with("Dialogue:"))
}

/// An ASS `Dialogue:` line's start and end fields, with where they are.
fn ass_times(line: &str) -> Option<(f64, f64)> {
    let rest = line.trim_start().strip_prefix("Dialogue:")?;
    let mut fields = rest.splitn(4, ',');
    let (_, start, end) = (fields.next()?, fields.next()?, fields.next()?);
    let parse = |stamp: &str| {
        let mut parts = stamp.trim().split(':');
        let (hours, minutes, rest) = (parts.next()?, parts.next()?, parts.next()?);
        let (secs, fraction) = rest.split_once('.')?;
        Some(seconds(Some(hours), minutes, secs, &format!("{fraction:0<2}")[..2]) + 0.0)
    };
    Some((parse(start)?, parse(end)?))
}

/// The cues of an SRT, WebVTT or ASS file, in seconds.
pub(crate) fn cues(text: &str) -> Vec<(f64, f64)> {
    if is_ass(text) {
        return text.lines().filter_map(ass_times).filter(|(a, b)| b > a).collect();
    }
    time_pattern()
        .captures_iter(text)
        .filter_map(|caps| {
            let a = seconds(caps.get(1).map(|m| m.as_str()), &caps[2], &caps[3], &caps[5]);
            let b = seconds(caps.get(7).map(|m| m.as_str()), &caps[8], &caps[9], &caps[11]);
            (b > a).then_some((a, b))
        })
        .collect()
}

/// Every timestamp of the file put right: scaled by the frame-rate ratio, then moved back by
/// the lag the meter read at that ratio. A time before the start is the start.
pub(crate) fn retime(text: &str, factor: f64, offset: f64) -> String {
    let moved = |time: f64| ((time * factor - offset).max(0.0) * 1000.0).round() as i64;
    if is_ass(text) {
        return text
            .split_inclusive('\n')
            .map(|line| {
                let Some((start, end)) = ass_times(line) else { return line.to_string() };
                let stamp = |ms: i64| format!("{}:{:02}:{:02}.{:02}", ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000 / 10);
                let (head, rest) = line.split_once("Dialogue:").unwrap_or(("", line));
                let mut fields = rest.splitn(4, ',');
                let layer = fields.next().unwrap_or_default();
                let (_, _, tail) = (fields.next(), fields.next(), fields.next().unwrap_or_default());
                format!("{head}Dialogue:{layer},{},{},{tail}", stamp(moved(start)), stamp(moved(end)))
            })
            .collect();
    }
    time_pattern()
        .replace_all(text, |caps: &regex::Captures| {
            let stamp = |ms: i64, separator: &str| {
                format!("{:02}:{:02}:{:02}{separator}{:03}", ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000)
            };
            let a = seconds(caps.get(1).map(|m| m.as_str()), &caps[2], &caps[3], &caps[5]);
            let b = seconds(caps.get(7).map(|m| m.as_str()), &caps[8], &caps[9], &caps[11]);
            format!("{}{}{}", stamp(moved(a), &caps[4]), &caps[6], stamp(moved(b), &caps[10]))
        })
        .into_owned()
}

// -- the OpenSubtitles hash ---------------------------------------------------------------

/// The hash Plex's provider matches a release by: its size plus the 64-bit
/// little-endian words of its first and last 64 KiB, wrapping (candidates.py, which agreed
/// with the PMS's own `openSubtitlesHash` for plexlab's Sintel).
pub(crate) fn opensubtitles_hash(size: u64, head: &[u8], tail: &[u8]) -> String {
    let mut hash = size;
    for chunk in [head, tail] {
        for word in chunk[..chunk.len().min(65_536)].chunks_exact(8) {
            hash = hash.wrapping_add(u64::from_le_bytes(word.try_into().unwrap_or([0; 8])));
        }
    }
    format!("{hash:016x}")
}

// -- languages -----------------------------------------------------------------------------

/// The `lang` Plex's provider is asked with for a client's `language`: measured, `en` and
/// `pt-BR` answer (and `pt` 500'd once), so Brazilian Portuguese keeps its region and every
/// other language is its two letters.
pub(crate) fn provider_language(language: &str) -> String {
    let primary = language.split(['-', '_']).next().unwrap_or_default().to_ascii_lowercase();
    if primary == "pt" && language.to_ascii_lowercase().ends_with("br") {
        return "pt-BR".to_string();
    }
    primary
}

/// A Stream row's language fields for a provider's language code. Measured on plexlab: the
/// provider's `en` is the row's `languageCode` and `languageTag` `eng`, `language` English.
pub(crate) fn row_language(language: &str) -> (String, String) {
    let primary = provider_language(language);
    let primary = primary.split('-').next().unwrap_or_default();
    let code = crate::mediainfo::language_code_of_tag(primary).unwrap_or_else(|| primary.to_string());
    let name = crate::mediainfo::language_name(&code).unwrap_or_else(|| code.clone());
    (code, name)
}

// -- ranking (probes/subsbench/analyze.py) -------------------------------------------------

/// One subtitle a source offered for a release.
#[derive(Clone, Debug, Default)]
pub(crate) struct Candidate {
    /// `plex`: Plex's provider, the one source rex asks.
    pub source: String,
    /// What Plex Web shows as its provider: the row's `providerTitle` (`OpenSubtitles`).
    pub provider: String,
    /// Where it is: Plex's `/library/streams/{id}`.
    pub locator: String,
    pub release: String,
    pub file: String,
    pub title: String,
    pub score: Option<Value>,
    pub hearing_impaired: bool,
    pub codec: String,
    /// The provider's language code (`en`, `pt-BR`).
    pub language: String,
}

const NOISE: [&str; 16] = ["mkv", "mp4", "srt", "avi", "the", "and", "of", "a", "eng", "en", "por", "pt", "br", "pob", "subs", "sub"];
const SOURCES: [&str; 10] = ["bluray", "bdrip", "brrip", "web", "webrip", "webdl", "hdtv", "dvdrip", "remux", "hdrip"];
const SERVICES: [&str; 10] = ["amzn", "nf", "dsnp", "hmax", "atvp", "pcok", "hulu", "max", "pmtp", "cr"];

fn tokens(text: &str) -> HashSet<String> {
    let lower = text.to_lowercase().replace("web-dl", "webdl").replace("web dl", "webdl");
    lower
        .split(|character: char| !(character.is_ascii_lowercase() || character.is_ascii_digit()))
        .filter(|token| !token.is_empty() && !NOISE.contains(token))
        .map(str::to_string)
        .collect()
}

/// The release group: what follows the last `-` before the extension.
fn group(text: &str) -> Option<String> {
    static TRAILER: OnceLock<regex::Regex> = OnceLock::new();
    static GROUP: OnceLock<regex::Regex> = OnceLock::new();
    let trailer = TRAILER.get_or_init(|| regex::Regex::new(r"\.(srt|mkv|mp4|ass)$").expect("compiles"));
    let pattern = GROUP.get_or_init(|| regex::Regex::new(r"-([A-Za-z0-9]+)(?:\[[^\]]*\])?(?:\.[a-z]{2,4})?$").expect("compiles"));
    let stem = trailer.replace(text.trim(), "");
    pattern.captures(&stem).map(|caps| caps[1].to_lowercase())
}

fn similarity(file: &str, release: &str) -> f64 {
    let (a, b) = (tokens(file), tokens(release));
    let union = a.union(&b).count().max(1);
    let mut score = a.intersection(&b).count() as f64 / union as f64;
    if group(file).is_some_and(|mine| Some(mine) == group(release)) {
        score += 1.0;
    }
    let set = |tokens: &HashSet<String>, of: &[&str]| tokens.iter().filter(|token| of.contains(&token.as_str())).cloned().collect::<HashSet<_>>();
    for (of, weight) in [(&SOURCES[..], 0.5), (&SERVICES[..], 0.3)] {
        let (sa, sb) = (set(&a, of), set(&b, of));
        if !sa.is_empty() && !sb.is_empty() {
            score += if sa.intersection(&sb).next().is_some() { weight } else { -weight };
        }
    }
    score
}

/// analyze.py's `rex_rank` key for Plex's rows: how alike the names are, mojibake and
/// hearing-impaired lines (its hash and frame-rate terms read fields only addons list).
pub(crate) fn rank_score(file: &str, candidate: &Candidate, mojibake: usize) -> f64 {
    let mut score = similarity(file, &candidate.release);
    if !candidate.file.is_empty() {
        score = score.max(similarity(file, &candidate.file));
    }
    if mojibake > 3 {
        score -= 1.0;
    }
    if candidate.hearing_impaired {
        score -= 0.1;
    }
    score
}

/// The candidates' indexes, best first; ties keep the sources' order.
pub(crate) fn rank(file: &str, candidates: &[Candidate], mojibake: &dyn Fn(usize) -> usize) -> Vec<usize> {
    let scores = (0..candidates.len()).map(|at| rank_score(file, &candidates[at], mojibake(at))).collect::<Vec<_>>();
    let mut order = (0..candidates.len()).collect::<Vec<_>>();
    order.sort_by(|a, b| scores[*b].total_cmp(&scores[*a]));
    order
}

/// How many of the best-ranked candidates are downloaded and measured: five found 56 of 75
/// English and 32 of 47 Brazilian releases a good subtitle, eight 57 and 34 (the corpus).
pub(crate) const MEASURED: usize = 5;

/// A correction: scale by the ratio, then take the lag off.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Fix {
    pub ratio: &'static str,
    pub factor: f64,
    pub offset: f64,
}

impl Fix {
    fn of(reading: &Reading) -> Option<Fix> {
        matches!(reading.verdict, Verdict::Shift | Verdict::Fps).then(|| Fix { ratio: reading.ratio, factor: reading.factor, offset: reading.offset })
    }
}

/// rex's pick: the best-ranked candidates measured one at a time (`read` downloads and
/// measures one, answering its reading and mojibake, None when it cannot be had), ranked again
/// now their mojibake is known; the first in sync, else the first a shift or a frame-rate
/// ratio fixes, corrected, else the first. `top` is 1 when there is nothing to measure against.
pub(crate) fn pick(
    file: &str,
    candidates: &[Candidate],
    top: usize,
    mut read: impl FnMut(usize) -> Option<(Reading, usize)>,
) -> Option<(usize, Option<Fix>)> {
    let mut measured = Vec::new();
    for at in rank(file, candidates, &|_| 0) {
        if measured.len() == top {
            break;
        }
        if let Some((reading, garbled)) = read(at) {
            measured.push((at, reading, garbled));
        }
    }
    let garbled = measured.iter().map(|(at, _, garbled)| (*at, *garbled)).collect::<HashMap<_, _>>();
    let order = rank(file, candidates, &|at| garbled.get(&at).copied().unwrap_or(0));
    let measured = order.iter().filter_map(|at| measured.iter().find(|entry| entry.0 == *at)).collect::<Vec<_>>();
    if let Some((at, _, _)) = measured.iter().find(|entry| entry.1.verdict == Verdict::InSync) {
        return Some((*at, None));
    }
    if let Some((at, reading, _)) = measured.iter().find(|entry| Fix::of(&entry.1).is_some()) {
        return Some((*at, Fix::of(reading)));
    }
    measured.first().map(|(at, _, _)| (*at, None))
}

// -- the sources ---------------------------------------------------------------------------

const PROVIDER: &str = "https://metadata.provider.plex.tv";
/// A search that found nothing is not run again for an item for a day.
const MISS_FOR: Duration = Duration::from_secs(86_400);
/// How long a playback decision waits for its item's subtitle job.
const DECISION_WAIT: Duration = Duration::from_secs(3);
/// The largest subtitle file kept.
const MAX_FILE: usize = 16 * 1024 * 1024;

/// Who asks Plex's provider: this server, with the claim's server token.
#[derive(Clone)]
pub(crate) struct Agent {
    token: String,
    machine: String,
    name: String,
    version: String,
}

impl std::fmt::Debug for Agent {
    // The token is an account credential; it never reaches a debug print.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Agent").field("machine", &self.machine).finish()
    }
}

impl Agent {
    /// The headers a claimed PMS asks the provider with, in its order (plexlab's outbound
    /// capture in `plex_search_apply_s143.json`), as rex names itself to plex.tv elsewhere.
    fn headers(&self) -> Vec<(&'static str, String)> {
        vec![
            ("User-Agent", format!("PlexMediaServer/{}", self.version)),
            ("Accept-Encoding", "gzip".to_string()),
            ("Accept", "application/json".to_string()),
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
            // The recorded PMS sent `X-Plex-Api-Token`, a credential rex does not hold: the claim's
            // server token is refused there ("Invalid api token", 401) and taken as `X-Plex-Token`
            // (measured 2026-10-20 on the search and the download alike).
            ("X-Plex-Token", self.token.clone()),
        ]
    }
}

/// Where a Part's bytes are, and what the searches and the meter need to know of it.
#[derive(Clone, Debug, Default)]
pub(crate) struct PartInfo {
    pub id: String,
    url: String,
    auth: Option<String>,
    size: u64,
    /// The file's name, as the provider is told it.
    pub file: String,
    duration: i64,
    content_version: Option<String>,
    audio_index: Option<i64>,
    video_codec: String,
    resolution: String,
    /// The ffprobe indexes of the embedded text subtitles the meter can read the timing of.
    text_tracks: Vec<i64>,
    /// The OpenSubtitles hash kept on the Part (`_osHash`).
    hash: Option<String>,
}

/// A source's subtitle service (`subtitles.url`) and the credentials the source registered,
/// which its search, file and translate requests carry as its Part reads do.
#[derive(Clone)]
pub(crate) struct AddonSource {
    pub url: String,
    pub auth: Option<String>,
}

impl std::fmt::Debug for AddonSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("AddonSource").field("url", &self.url).field("auth", &self.auth.as_ref().map(|_| "<set>")).finish()
    }
}

/// How long rex waits on a source's subtitle service. rex-addons gives an addon's `subtitles()`
/// 8 s in all (`sandbox::SUBTITLES`), and `subtitle()` 90 s (`sandbox::OPEN`) before its own
/// download of up to 30 s more: rex's 8 s for both lost every file not ready in time.
const ADDON_SEARCH_TIME: Duration = Duration::from_secs(15);
const ADDON_FILE_TIME: Duration = Duration::from_secs(150);
/// A translation job is polled this long; asking again for the same lines answers the job
/// rex-addons kept (or its result, kept 30 days), so a later apply picks up where this ended.
const TRANSLATE_TIME: Duration = Duration::from_secs(3600);
/// rex-addons refuses a `filename` over 255 bytes.
const ADDON_FILENAME_BYTES: usize = 255;

/// `text` cut to at most `most` bytes, on a character boundary.
fn cut_bytes(text: &str, most: usize) -> &str {
    let mut end = text.len().min(most);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// What a search asks about one release.
#[derive(Clone, Debug)]
pub(crate) struct Search {
    language: String,
    agent: Option<Agent>,
    guid: Option<String>,
    episode: bool,
    year: String,
    addon_sources: Vec<AddonSource>,
    external_ids: Vec<(&'static str, String)>,
    numbering: Option<(i64, i64)>,
    pub part: PartInfo,
}

impl Candidate {
    fn to_value(&self) -> Value {
        json!({"source": self.source, "provider": self.provider, "locator": self.locator, "release": self.release,
               "file": self.file, "title": self.title, "score": self.score, "hearingImpaired": self.hearing_impaired, "codec": self.codec,
               "language": self.language})
    }

    fn from_value(value: &Value) -> Candidate {
        let text = |name: &str| value.get(name).and_then(Value::as_str).unwrap_or_default().to_string();
        Candidate {
            source: text("source"),
            provider: text("provider"),
            locator: text("locator"),
            release: text("release"),
            file: text("file"),
            title: text("title"),
            score: value.get("score").filter(|score| !score.is_null()).cloned(),
            hearing_impaired: value.get("hearingImpaired").and_then(Value::as_bool).unwrap_or(false),
            codec: text("codec"),
            language: text("language"),
        }
    }
}

fn encode(pairs: &[(&str, String)]) -> String {
    pairs.iter().map(|(name, value)| format!("{name}={}", upstream::quote_plus(value))).collect::<Vec<_>>().join("&")
}

/// A GET one at a time per host, a 429's `Retry-After` waited out: Plex's provider downloads
/// answered 429 to parallel requests (measured 2026-10-20).
fn polite(url: &str, headers: &[(&str, String)]) -> Result<(u16, Vec<u8>), String> {
    static HOSTS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
    let host = url.split("://").nth(1).unwrap_or(url).split('/').next().unwrap_or_default().to_string();
    let lane = HOSTS.get_or_init(Default::default).lock().unwrap_or_else(PoisonError::into_inner).entry(host).or_default().clone();
    let _turn = lane.lock().unwrap_or_else(PoisonError::into_inner);
    for attempt in 0..4_u32 {
        let (status, answer, body) = upstream::fetch("GET", url, headers, b"", Duration::from_secs(30))?;
        if status != 429 {
            let gzipped = answer.iter().any(|(name, value)| name.eq_ignore_ascii_case("content-encoding") && value.contains("gzip"));
            return Ok((status, if gzipped || body.starts_with(&[0x1F, 0x8B]) { gunzip(&body)? } else { body }));
        }
        let retry = answer.iter().find(|(name, _)| name.eq_ignore_ascii_case("retry-after")).and_then(|(_, value)| value.trim().parse::<u64>().ok());
        thread::sleep(Duration::from_secs(retry.unwrap_or(5 << attempt).min(60)));
    }
    Err("429 after four tries".to_string())
}

fn gunzip(body: &[u8]) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(body).take(MAX_FILE as u64 + 1).read_to_end(&mut out).map_err(|error| error.to_string())?;
    Ok(out)
}

fn hash_of(part: &PartInfo) -> Option<String> {
    if part.hash.is_some() {
        return part.hash.clone();
    }
    let length = part.size.min(65_536) as usize;
    if length == 0 {
        return None;
    }
    let read = |offset| super::universal::read_range(&part.url, part.auth.as_deref(), offset, length).ok();
    Some(opensubtitles_hash(part.size, &read(0)?, &read(part.size - length as u64)?))
}

/// Plex's own search, the request a claimed PMS makes (`plex_search_apply_s143.json`'s
/// outbound): `plexHash` left out, which still answers (measured 2026-10-20). None when the
/// provider refused the request (400), which asking again does not change: a search with no
/// `openSubtitlesHash` is one (`provider_matches_refusals.json`, 2026-11-04).
fn provider_candidates(search: &Search, hash: Option<&str>) -> Option<Vec<Candidate>> {
    let Some(agent) = &search.agent else { return Some(Vec::new()) };
    let mut query = vec![("filename", search.part.file.clone())];
    query.extend(search.guid.clone().map(|guid| ("guid", guid)));
    query.push(("lang", provider_language(&search.language)));
    query.extend(hash.map(|hash| ("openSubtitlesHash", hash.to_string())));
    query.push(("type", if search.episode { "4" } else { "1" }.to_string()));
    query.push(("videoCodec", search.part.video_codec.clone()));
    let resolution = &search.part.resolution;
    let numeric = !resolution.is_empty() && resolution.bytes().all(|byte| byte.is_ascii_digit());
    query.push(("videoQuality", if numeric { format!("{resolution}p") } else { resolution.clone() }));
    query.push(("year", search.year.clone()));
    let url = super::plextv::plextv_url(&format!("{PROVIDER}/library/streams/matches?{}", encode(&query)));
    let answer = match polite(&url, &agent.headers()) {
        Ok((200, body)) => serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null),
        Ok((400, _)) => {
            info!("SUBTITLE Plex's provider answered 400 for {} ({}), which asking again does not change", search.part.file, search.language);
            return None;
        }
        Ok((status, _)) => {
            warning!("SUBTITLE Plex's provider answered {status} for {} ({})", search.part.file, search.language);
            return Some(Vec::new());
        }
        Err(error) => {
            warning!("SUBTITLE Plex's provider unreachable: {error}");
            return Some(Vec::new());
        }
    };
    Some(
        answer
            .pointer("/MediaContainer/Stream")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|row| provider_candidate(row, &search.language))
            .collect(),
    )
}

/// One of the provider's rows: `{codec, id, key, language, languageCode, providerTitle, score,
/// title, index, streamType}` (the fixture's outbound answer).
fn provider_candidate(row: &Value, language: &str) -> Option<Candidate> {
    let text = |name: &str| row.get(name).map(string_value).unwrap_or_default();
    let title = text("title");
    Some(Candidate {
        source: "plex".to_string(),
        provider: Some(text("providerTitle")).filter(|name| !name.is_empty()).unwrap_or_else(|| "OpenSubtitles".to_string()),
        locator: row.get("key").and_then(Value::as_str)?.to_string(),
        release: title.clone(),
        title,
        score: row.get("score").cloned(),
        hearing_impaired: row.get("hearingImpaired").is_some_and(truthy),
        codec: Some(text("codec")).filter(|codec| !codec.is_empty()).unwrap_or_else(|| "srt".to_string()),
        language: Some(text("languageCode")).filter(|code| !code.is_empty()).unwrap_or_else(|| provider_language(language)),
        ..Candidate::default()
    })
}

/// The query a source's subtitle search is asked with (`GET {subtitles.url}/search?...`).
fn addon_query(search: &Search, hash: Option<&str>) -> String {
    let mut query = search.external_ids.clone();
    query.push(("type", if search.episode { "episode" } else { "movie" }.into()));
    query.push(("lang", provider_language(&search.language)));
    query.push(("filename", cut_bytes(&search.part.file, ADDON_FILENAME_BYTES).to_string()));
    if let Some(hash) = hash { query.push(("hash", hash.into())); }
    if search.part.size > 0 { query.push(("size", search.part.size.to_string())); }
    if let Some((season, episode)) = search.numbering {
        query.push(("season", season.to_string()));
        query.push(("episode", episode.to_string()));
    }
    encode(&query)
}

fn search_all(search: &Search, hash: Option<&str>) -> Option<Vec<Candidate>> {
    if search.addon_sources.is_empty() {
        return provider_candidates(search, hash);
    }
    let query = addon_query(search, hash);
    std::thread::scope(|scope| {
        let requests: Vec<_> = search.addon_sources.iter().map(|addon| {
            let query = &query;
            scope.spawn(move || addon_candidates(addon, query, search.numbering))
        }).collect();
        let provider = provider_candidates(search, hash);
        let found = requests.into_iter().flat_map(|request| request.join().unwrap_or_default()).collect();
        combined(provider, found)
    })
}

/// Plex's provider's answer and the sources' candidates together. A refusal of the provider's
/// (`provider_candidates`' None, a 400 asking again does not change) stays one when no source
/// found anything either, so an automatic job records it as the refusal it is.
fn combined(provider: Option<Vec<Candidate>>, found: Vec<Candidate>) -> Option<Vec<Candidate>> {
    match provider {
        None if found.is_empty() => None,
        provider => Some(provider.unwrap_or_default().into_iter().chain(found).collect()),
    }
}

/// A GET of a source's subtitle service with the source's credentials: the body, and the
/// `X-Subtitle-Format` it was answered with.
fn addon_response(url: &str, auth: Option<&str>, max: usize, time: Duration) -> Option<(Vec<u8>, Option<String>)> {
    let deadline = Instant::now() + time;
    let headers: Vec<(&str, String)> = auth.map(|auth| ("Authorization", auth.to_string())).into_iter().collect();
    let upstream::Opened::Here(mut response) = upstream::open_here("GET", url, &headers, time).ok()? else { return None };
    if response.status != 200 { return None; }
    let format = response.header("x-subtitle-format").map(|format| format.trim().to_ascii_lowercase());
    Some((response.read_body_until(max, deadline).ok()?, format))
}

fn addon_candidates(addon: &AddonSource, query: &str, numbering: Option<(i64, i64)>) -> Vec<Candidate> {
    let base = &addon.url;
    let Some(answer) = addon_response(&format!("{base}/search?{query}"), addon.auth.as_deref(), 512 << 10, ADDON_SEARCH_TIME)
        .and_then(|(bytes, _)| serde_json::from_slice::<Value>(&bytes).ok()) else { return Vec::new() };
    answer.get("candidates").and_then(Value::as_array).into_iter().flatten().take(200).filter_map(|row| {
        let text = |field: &str| row.get(field).and_then(Value::as_str).unwrap_or_default().to_string();
        let id = row.get("id")?.as_str()?;
        let lang = row.get("lang")?.as_str()?;
        let mut query = vec![("lang", lang.to_string())];
        if let Some((season, episode)) = numbering {
            query.push(("season", season.to_string()));
            query.push(("episode", episode.to_string()));
        }
        let release = text("release");
        let provider = text("provider");
        Some(Candidate {
            source: "addon".into(),
            locator: format!("{base}/file/{}?{}", upstream::quote_plus(id).replace('+', "%20"), encode(&query)),
            title: if release.is_empty() { provider.clone() } else { release.clone() },
            // A WebVTT or MicroDVD file is converted to SubRip when it is fetched (`download`).
            codec: match text("format").as_str() { "ass" | "ssa" => text("format"), _ => "srt".into() },
            release,
            provider,
            hearing_impaired: row.get("hi").and_then(Value::as_bool).unwrap_or(false),
            language: lang.into(),
            ..Candidate::default()
        })
    }).collect()
}

fn download(candidate: &Candidate, agent: Option<&Agent>, addons: &[AddonSource]) -> Option<Vec<u8>> {
    if candidate.source == "addon" {
        let addon = addons.iter().find(|addon| candidate.locator.starts_with(&format!("{}/file/", addon.url)));
        let (bytes, format) = addon_response(&candidate.locator, addon.and_then(|addon| addon.auth.as_deref()), MAX_FILE, ADDON_FILE_TIME)?;
        return Some(as_stored(bytes, format.as_deref()));
    }
    let (url, headers) = if candidate.source == "plex" {
        // `GET /library/streams/{id}`, a 302 to the provider's own link. The token rides in the
        // header, as on the search, so no logged url carries it; the redirect drops it.
        let agent = agent?;
        let url = format!("{PROVIDER}{}", candidate.locator);
        let headers = vec![
            ("User-Agent", format!("PlexMediaServer/{}", agent.version)),
            ("Accept", "*/*".to_string()),
            ("Accept-Encoding", "gzip".to_string()),
            ("X-Plex-Token", agent.token.clone()),
        ];
        (super::plextv::plextv_url(&url), headers)
    } else {
        (candidate.locator.clone(), vec![("User-Agent", upstream::UPSTREAM_UA.to_string())])
    };
    match polite(&url, &headers) {
        Ok((200, body)) if body.len() <= MAX_FILE => Some(body),
        Ok((status, _)) => {
            warning!("SUBTITLE download of {} from {} answered {status}", candidate.title, candidate.provider);
            None
        }
        Err(error) => {
            warning!("SUBTITLE download of {} from {} failed: {error}", candidate.title, candidate.provider);
            None
        }
    }
}

// -- the reference -------------------------------------------------------------------------

/// The cues of an embedded text track, in seconds, from its index alone: a Matroska track's
/// `CueDuration`s, an MP4 track's sample times, a cue with no length lasting to the next
/// (`mkvsubs::Index::render`'s rule). An MP4's empty samples are its gaps.
fn track_cues(cues: &[super::mkvsubs::Cue]) -> Vec<(f64, f64)> {
    let kept = cues
        .iter()
        .filter(|cue| !matches!(cue.place, super::mkvsubs::Place::Sample { size, .. } if size <= 2))
        .collect::<Vec<_>>();
    kept.iter()
        .enumerate()
        .map(|(at, cue)| {
            let end = match cue.duration.filter(|duration| *duration > 0) {
                Some(duration) => cue.start + duration,
                None => kept.get(at + 1).map_or(cue.start + 4000, |next| next.start.min(cue.start + 8000)),
            };
            (cue.start as f64 / 1000.0, end as f64 / 1000.0)
        })
        .collect()
}

/// Bound output and wall time as well as FFmpeg's network reads. The stdout reader must run
/// concurrently: waiting first can deadlock on a full pipe.
fn capture(mut command: std::process::Command, maximum: usize) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    command.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null());
    let mut child = super::universal::spawn_tied(command).map_err(|error| error.to_string())?;
    let stdout = child.stdout.take().ok_or("subtitle process has no stdout")?;
    let reader = thread::spawn(move || {
        let mut raw = Vec::new();
        stdout.take(maximum as u64 + 1).read_to_end(&mut raw).map(|_| raw)
    });
    let deadline = Instant::now() + Duration::from_secs(45);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err("subtitle process exceeded its time or output bound".to_string());
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(error.to_string());
            }
        }
    };
    let raw = reader.join().map_err(|_| "subtitle stdout reader failed".to_string())?.map_err(|error| error.to_string())?;
    if !status?.success() {
        return Err("subtitle process failed".to_string());
    }
    if raw.len() > maximum {
        return Err("subtitle output exceeds limit".to_string());
    }
    Ok(raw)
}

fn input_command(ffmpeg: &Path, part: &PartInfo) -> std::process::Command {
    let mut command = std::process::Command::new(ffmpeg);
    command.args(["-v", "error", "-nostdin", "-rw_timeout", "30000000"]);
    if let Some(auth) = &part.auth {
        command.args(["-headers", &format!("Authorization: {auth}\r\n")]);
    }
    command.args(["-user_agent", upstream::UPSTREAM_UA]);
    command
}

/// One window of the release's first audio track: bounded 16 kHz mono PCM.
fn audio_window(ffmpeg: &Path, part: &PartInfo, start: f64) -> Result<Vec<i16>, String> {
    let mut command = input_command(ffmpeg, part);
    command.args(["-ss", &format!("{start:.3}"), "-i", &part.url, "-t", "90"]);
    let audio = part.audio_index.map_or_else(|| "0:a:0".to_string(), |index| format!("0:{index}"));
    command.args(["-map", &audio, "-ac", "1", "-ar", "16000", "-af", "highpass=f=300,lowpass=f=3400", "-f", "s16le", "-"]);
    let raw = capture(command, 90 * 16000 * 2)?;
    if raw.len() < 32_000 { return Err("subtitle audio window is unreadable or too short".to_string()) }
    Ok(raw.chunks_exact(2).map(|pair| i16::from_le_bytes([pair[0], pair[1]])).collect())
}

#[derive(Clone, Debug)]
struct Reference {
    windows: Vec<(f64, Vec<u8>)>,
    voice: bool,
    /// A reference must never be used to measure itself.
    track: Option<i64>,
}

impl Reference {
    fn to_value(&self) -> Value {
        json!({"windows": self.windows, "voice": self.voice, "track": self.track})
    }

    fn from_value(value: &Value) -> Option<Self> {
        let windows = value.get("windows")?.as_array()?.iter().map(|window| {
            let pair = window.as_array()?;
            let start = pair.first()?.as_f64().filter(|start| start.is_finite() && *start >= 0.0)?;
            let mask = pair.get(1)?.as_array()?.iter().map(|frame| frame.as_u64().and_then(|frame| u8::try_from(frame).ok()).filter(|frame| *frame <= 1)).collect::<Option<Vec<_>>>()?;
            (!mask.is_empty() && mask.len() <= (WIN / FRAME).ceil() as usize + 1).then_some((start, mask))
        }).collect::<Option<Vec<_>>>()?;
        if windows.is_empty() || windows.len() > FRACTIONS.len() { return None }
        let voice = value.get("voice")?.as_bool()?;
        let track = value.get("track").and_then(Value::as_i64);
        if voice && track.is_some() { return None }
        Some(Self { windows, voice, track })
    }
}

fn audio_reference(part: &PartInfo, ffmpeg: &Path) -> Result<Option<Reference>, String> {
    let mut windows = Vec::new();
    for start in window_starts(part.duration) {
        let mask = energy_mask(&audio_window(ffmpeg, part, start)?);
        let active = mask.iter().filter(|frame| **frame != 0).count();
        if active >= 10 && active * 20 < mask.len() * 19 { windows.push((start, mask)); }
    }
    Ok((windows.len() >= 3).then_some(Reference { windows, voice: true, track: None }))
}

/// Retain independent references by kind without duplicating audio windows on a Part.
fn keep_reference(part: &mut Value, fingerprint: &str, reference: &Reference) {
    if part.get("_subtitleSyncReference").and_then(|value| value.get("source")).and_then(Value::as_str) != Some(fingerprint) {
        part["_subtitleSyncReference"] = json!({"source": fingerprint, "references": {}});
    }
    let name = reference.track.map_or_else(|| "audio".to_string(), |track| format!("text:{track}"));
    part["_subtitleSyncReference"]["references"][name] = reference.to_value();
    if reference.voice { part["_subtitleSyncReference"]["audioAnalyzed"] = json!(true) }
}

fn saved_references(part: &Value, fingerprint: Option<&str>) -> Vec<Reference> {
    part.get("_subtitleSyncReference").filter(|value| value.get("source").and_then(Field::as_str) == fingerprint)
        .and_then(|value| value.get("references")).and_then(Value::as_object).into_iter().flat_map(|references| references.values())
        .filter_map(Reference::from_value).collect()
}

/// Embedded timing is preferable to audio, but cannot certify its own timing. Silent or
/// constant-energy audio is not voice analysis; retain only windows with measurable activity.
fn measured_reference(part: &PartInfo, ffmpeg: Option<&Path>, exclude: Option<i64>) -> Option<Reference> {
    if part.duration <= 0 {
        return None;
    }
    let starts = window_starts(part.duration);
    for stream in part.text_tracks.iter().filter(|stream| Some(**stream) != exclude) {
        let read = |offset: u64, length: usize| super::universal::read_range(&part.url, part.auth.as_deref(), offset, length);
        if let Ok(index) = super::mkvsubs::index(&read, *stream) {
            let cues = track_cues(&index.cues);
            if spans(&cues, &starts) {
                return Some(Reference { windows: starts.iter().map(|start| (*start, cue_mask(&cues, *start))).collect(), voice: false, track: Some(*stream) });
            }
        }
    }
    audio_reference(part, ffmpeg?).ok().flatten()
}

fn reference(part: &PartInfo, ffmpeg: Option<&Path>) -> Option<Vec<(f64, Vec<u8>)>> {
    measured_reference(part, ffmpeg, None).map(|reference| reference.windows)
}

// -- explicit stream reads ---------------------------------------------------------------

/// Prepared under the account's request overlay, executed after releasing SharedRuntime.
pub(super) enum SubtitleRead {
    Ready(Response),
    Pending(ReadJob),
}

pub(super) struct ReadJob {
    key: String,
    account: i64,
    stream: i64,
    part: PartInfo,
    fingerprint: String,
    original: Option<String>,
    index: Option<i64>,
    adjust: bool,
    reference: Option<Reference>,
    ffmpeg: Option<PathBuf>,
}

impl std::fmt::Debug for ReadJob {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("SubtitleReadJob").field("key", &self.key).field("stream", &self.stream).finish()
    }
}

pub(super) struct ReadResult {
    job: ReadJob,
    original: String,
    adjusted: String,
    reference: Option<Reference>,
    measured: bool,
}

fn source_fingerprint(part: &PartInfo) -> String {
    use sha2::{Digest, Sha256};
    let identity = serde_json::to_vec(&json!([part.id, part.url, part.auth, part.file, part.size, part.duration, part.content_version, part.audio_index, part.text_tracks])).unwrap_or_default();
    Sha256::digest(identity).iter().map(|byte| format!("{byte:02x}")).collect()
}

fn subtitle_content_version(row: &Value, media: &Value) -> Option<String> {
    if let Some(hash) = media.get("_hash").and_then(Value::as_str) { return Some(hash.to_string()) }
    let same_release = media.get("_source").and_then(Value::as_str).is_some()
        && media.get("_sid").and_then(Value::as_str).is_some()
        && media.get("_source") == row.get("_source") && media.get("_sid") == row.get("_sid");
    let untagged_primary = media.get("_source").is_none() && media.get("_sid").is_none()
        && media.get("id").is_some()
        && row.pointer("/Media/0/id") == media.get("id");
    if same_release || untagged_primary { row.get("_hash").and_then(Value::as_str).map(str::to_string) } else { None }
}

pub(super) struct VoiceJob {
    key: String,
    part: PartInfo,
    fingerprint: String,
    ffmpeg: PathBuf,
    /// Some(None) means a successful analysis found no usable voice activity.
    cached: Option<Option<Reference>>,
}

impl std::fmt::Debug for VoiceJob {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("VoiceJob").field("key", &self.key).field("part", &self.part.id).finish()
    }
}

pub(super) struct VoiceResult {
    job: VoiceJob,
    reference: Option<Reference>,
}

/// Deep/manual analysis calls this off the Runtime lock before advertising the official
/// client's combined hasVoiceActivity && canAutoSync gate. Silence is a real empty result.
pub(super) fn analyze_voice(job: VoiceJob) -> Result<VoiceResult, String> {
    let reference = match &job.cached {
        Some(reference) => reference.clone(),
        None => audio_reference(&job.part, &job.ffmpeg)?,
    };
    Ok(VoiceResult { job, reference })
}

impl Runtime {
    pub(super) fn prepare_voice_analysis(&self, key: &str, part_id: &str) -> Option<VoiceJob> {
        let ffmpeg = self.transcoder.as_ref()?.ffmpeg().to_path_buf();
        let row = crate::catalog::unpacked(self.catalog.get(key)?);
        for media in row.get("Media").and_then(Field::as_array).into_iter().flatten() {
            for part in media.get("Part").and_then(Value::as_array).into_iter().flatten() {
                if part.get("id").map(string_value).as_deref() != Some(part_id) { continue }
                let info = self.subtitle_read_part(&row, media, part)?;
                if info.duration <= 0 || info.audio_index.is_none() { return None }
                let fingerprint = source_fingerprint(&info);
                let saved = part.get("_subtitleSyncReference").filter(|value| value.get("source").and_then(Field::as_str) == Some(fingerprint.as_str()));
                let cached = saved.filter(|value| value.get("audioAnalyzed").and_then(Field::as_bool) == Some(true))
                    .map(|_| saved_references(part, Some(&fingerprint)).into_iter().find(|reference| reference.voice));
                return Some(VoiceJob { key: key.to_string(), part: info, fingerprint, ffmpeg, cached });
            }
        }
        None
    }

    /// True means accepted/current, including a successfully measured silent track.
    /// Call on base catalog Media, after leaving any request account overlay.
    pub(super) fn finish_voice_analysis(&mut self, result: VoiceResult) -> bool {
        let VoiceResult { job, reference } = result;
        let Some(row) = self.catalog.get(&job.key) else { return false };
        let row = crate::catalog::unpacked(row);
        let current = row.get("Media").and_then(Field::as_array).into_iter().flatten().any(|media| {
            media.get("Part").and_then(Value::as_array).into_iter().flatten().any(|part| {
                part.get("id").map(string_value).as_deref() == Some(job.part.id.as_str())
                    && self.subtitle_read_part(&row, media, part).is_some_and(|info| source_fingerprint(&info) == job.fingerprint)
            })
        });
        if !current { return false }
        // Cached reads are already persisted; do not turn every repeated Analyze into a write.
        if job.cached.is_some() { return true }
        let Some(row) = self.catalog.get_mut(&job.key) else { return false };
        crate::catalog::unpack_streams(row);
        for media in row.get_mut("Media").and_then(Value::as_array_mut).into_iter().flatten() {
            for part in media.get_mut("Part").and_then(Value::as_array_mut).into_iter().flatten() {
                if part.get("id").map(string_value).as_deref() != Some(job.part.id.as_str()) { continue }
                if part.get("_subtitleSyncReference").and_then(|value| value.get("source")).and_then(Value::as_str) != Some(job.fingerprint.as_str()) {
                    part["_subtitleSyncReference"] = json!({"source": job.fingerprint, "references": {}});
                }
                if let Some(reference) = &reference { keep_reference(part, &job.fingerprint, reference) }
                part["_subtitleSyncReference"]["audioAnalyzed"] = json!(true);
                self.dirty = true;
                return true;
            }
        }
        false
    }
}

/// The most a VobSub's `.sub` may hold, read whole: the largest of fun's 690 real ones was McBain's
/// 12.9 MB of four languages (2026-11-04).
pub(crate) const VOBSUB_SUB_CAP: usize = 64 << 20;

/// A VobSub's `.sub` a client asked for (`/library/streams/{id}.sub`): read off the lock from the
/// source that pushed it.
#[derive(Debug)]
pub(crate) struct VobSubRead {
    source: Arc<source::Source>,
    path: String,
    /// `encoding=` asked for: a real PMS answers the bitmaps with every byte over 0x7f dropped
    /// (Champloo's 28,672 B as 17,901), and Plezy asks for `.sub?encoding=utf-8`.
    ascii: bool,
}

/// The `.sub`'s bytes as a real PMS serves them: `text/html`, as its `.idx` and every sidecar.
pub(crate) fn vobsub_read(read: VobSubRead) -> Response {
    let body = match read.source.open(&read.path, &[]) {
        Ok(response) if response.status == 404 => return Response::error(404, "rex: not found"),
        Ok(mut response) if (200..300).contains(&response.status) => response.read_body(VOBSUB_SUB_CAP),
        Ok(response) => Err(format!("the source answered {}", response.status)),
        Err(error) => Err(error),
    };
    match body {
        Ok(body) => Response {
            status: 200,
            content_type: "text/html".to_string(),
            body: if read.ascii { body.into_iter().filter(|byte| *byte < 0x80).collect() } else { body },
            headers: Vec::new(),
            close: false,
            doc: None,
        },
        Err(error) => {
            warning!("VobSub {} not read: {error}", read.path);
            Response::error(502, "rex: subtitle source could not be read")
        }
    }
}

fn subtitle_response(content: &str) -> Response {
    Response { status: 200, content_type: "text/html".to_string(), body: content.as_bytes().to_vec(), headers: Vec::new(), close: false, doc: None }
}

/// The source is immutable; manual client offsets and account track selections are not
/// read or written by automatic correction. Unknown/broken readings never change text.
fn adjusted_text(original: &str, reference: Option<&Reference>) -> (String, bool) {
    let reading = reference.map_or_else(Reading::unknown, |reference| measure(&reference.windows, &cues(original)));
    let measured = matches!(reading.verdict, Verdict::InSync | Verdict::Shift | Verdict::Fps);
    let text = Fix::of(&reading).map_or_else(|| original.to_string(), |fix| retime(original, fix.factor, fix.offset));
    (text, measured)
}

/// Use existing MKV/MP4 indexes before FFmpeg. A partial read is an error, never a
/// subtitle silently missing lines. Range reading and subprocess output are both bounded.
fn embedded_text(part: &PartInfo, index: i64, ffmpeg: Option<&Path>) -> Result<String, String> {
    let deadline = Instant::now() + Duration::from_secs(45);
    let total = std::sync::atomic::AtomicUsize::new(0);
    let read = |offset: u64, length: usize| {
        use std::sync::atomic::Ordering;
        if Instant::now() >= deadline || total.fetch_add(length, Ordering::Relaxed).saturating_add(length) > MAX_FILE * 4 {
            return Err("subtitle extraction exceeds its read bound".to_string());
        }
        super::universal::read_range(&part.url, part.auth.as_deref(), offset, length)
    };
    if let Ok(index) = super::mkvsubs::index(&read, index) {
        if index.cues.len() <= 100_000 {
            let (events, failed, refused) = index.events(&read, &index.cues);
            if failed == 0 && !refused {
                let text = index.render(&events);
                if text.len() <= MAX_FILE && !events.is_empty() {
                    return Ok(text);
                }
            }
        }
    }
    let ffmpeg = ffmpeg.ok_or("embedded subtitle extraction unavailable")?;
    let mut command = input_command(ffmpeg, part);
    command.args(["-i", &part.url, "-map", &format!("0:{index}"), "-c:s", "srt", "-f", "srt", "-"]);
    let raw = capture(command, MAX_FILE)?;
    let (text, _) = decode_text(&raw);
    if cues(&text).is_empty() {
        return Err("embedded subtitle has no readable text cues".to_string());
    }
    Ok(text)
}

/// This function must never run with SharedRuntime locked.
pub(super) fn read(job: ReadJob) -> Result<ReadResult, String> {
    let original = match &job.original {
        Some(original) => original.clone(),
        None => embedded_text(&job.part, job.index.ok_or("missing subtitle stream index")?, job.ffmpeg.as_deref())?,
    };
    let reference = if job.adjust {
        job.reference.clone().or_else(|| measured_reference(&job.part, job.ffmpeg.as_deref(), job.index))
    } else { None };
    let (adjusted, measured) = if job.adjust { adjusted_text(&original, reference.as_ref()) } else { (original.clone(), false) };
    Ok(ReadResult { job, original, adjusted, reference, measured })
}

impl Runtime {
    fn subtitle_read_part(&self, row: &Value, media: &Value, part: &Value) -> Option<PartInfo> {
        let file = part.get("file")?.as_str()?;
        let (source, path) = self.part_source(row, file)?;
        let (url, auth) = source.ffmpeg_input(&path);
        let streams = crate::catalog::part_streams(part);
        Some(PartInfo {
            id: part.get("id").map(string_value).unwrap_or_default(),
            url, auth,
            size: part.get("size").and_then(Value::as_u64).unwrap_or(0),
            file: file.to_string(),
            duration: media.get("duration").or_else(|| part.get("duration")).or_else(|| row.get("duration")).and_then(Value::as_i64).unwrap_or(0),
            content_version: subtitle_content_version(row, media),
            audio_index: streams.iter().filter(|stream| stream.get("streamType").and_then(Field::as_i64) == Some(2))
                .find_map(|stream| stream.get("index").and_then(Value::as_i64).filter(|index| *index >= 0)),
            text_tracks: streams.iter().filter(|stream| {
                stream.get("_content").is_none() && stream.get("key").is_none()
                    && !stream.get("forced").is_some_and(truthy) && crate::mediainfo::subtitle_sync_text(stream)
            }).filter_map(|stream| stream.get("index").and_then(Value::as_i64)).filter(|index| *index >= 0).collect(),
            ..PartInfo::default()
        })
    }

    /// A guessed stream id must not disclose even original content.
    /// A read of `/library/streams/{id}.{extension}` on a sidecar or upload (one with a `key`):
    /// `None` reads the stream as it is (its own format's extension, a VobSub's `.idx`, or any
    /// extension on an embedded track), a VobSub's `.sub` is read from its source, and any other
    /// extension is the 404 a real PMS answers.
    pub(super) fn external_stream(&self, row: &Value, stream_id: i64, extension: &str, query: &HashMap<String, String>) -> Option<Result<VobSubRead, Response>> {
        let row = crate::catalog::unpacked(row);
        let (part, stream) = row.get("Media").and_then(Field::as_array).into_iter().flatten()
            .flat_map(|media| media.get("Part").and_then(Value::as_array).into_iter().flatten())
            .find_map(|part| Some((part, crate::catalog::part_streams(part).iter().find(|stream| stream.get("id").and_then(Field::as_i64) == Some(stream_id))?.clone())))?;
        stream.get("key")?;
        let own = stream.get("format").or_else(|| stream.get("codec")).and_then(Value::as_str).unwrap_or_default();
        let Some(sub) = stream.get("_sourceSub").and_then(Value::as_str) else {
            return (extension != own).then(|| Err(Response::error(404, "rex: not found")));
        };
        match extension {
            "idx" => None,
            "sub" if self.visible(&row) => {
                let file = part.get("file").and_then(Value::as_str).unwrap_or_default();
                let Some((source, _)) = self.part_source(&row, file) else { return Some(Err(Response::error(502, "rex: source unavailable"))) };
                Some(Ok(VobSubRead { source, path: sub.to_string(), ascii: query.contains_key("encoding") }))
            }
            _ => Some(Err(Response::error(404, "rex: not found"))),
        }
    }

    pub(super) fn prepare_subtitle_read(&self, row: &Value, stream_id: i64, query: &HashMap<String, String>) -> Result<SubtitleRead, Response> {
        if !self.visible(row) {
            return Err(Response::error(404, "rex: not found"));
        }
        let row = crate::catalog::unpacked(row);
        for media in row.get("Media").and_then(Field::as_array).into_iter().flatten() {
            for part in media.get("Part").and_then(Value::as_array).into_iter().flatten() {
                let streams = crate::catalog::part_streams(part);
                let Some(stream) = streams.iter().find(|stream| stream.get("id").and_then(Field::as_i64) == Some(stream_id)) else { continue };
                let original = stream.get("_content").and_then(Value::as_str);
                let adjust = query.get("autoAdjustSubtitle").is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"));
                if !adjust {
                    if let Some(original) = original {
                        return Ok(SubtitleRead::Ready(subtitle_response(original)));
                    }
                }
                if !crate::mediainfo::subtitle_sync_text(stream) {
                    return original.map(|text| SubtitleRead::Ready(subtitle_response(text))).ok_or_else(|| Response::error(501, "rex: not implemented"));
                }
                let Some(info) = self.subtitle_read_part(&row, media, part) else {
                    return original.map(|text| SubtitleRead::Ready(subtitle_response(text))).ok_or_else(|| Response::error(502, "rex: source unavailable"));
                };
                let fingerprint = source_fingerprint(&info);
                let account = self.viewer.id;
                let account_key = account.to_string();
                let index = if original.is_none() { stream.get("index").and_then(Value::as_i64) } else { None };
                let cached = stream.get("_subtitleSyncCache").and_then(|cache| cache.get(&account_key));
                if adjust {
                    if let Some(cache) = cached.filter(|cache| cache.get("source").and_then(Field::as_str) == Some(fingerprint.as_str())
                        && cache.get("index").and_then(Field::as_i64) == index
                        && original.is_none_or(|original| cache.get("original").and_then(Field::as_str) == Some(original))) {
                        if let Some(text) = cache.get("adjusted").and_then(Value::as_str) {
                            return Ok(SubtitleRead::Ready(subtitle_response(text)));
                        }
                    }
                }
                let reference = saved_references(part, Some(&fingerprint)).into_iter()
                    .filter(|reference| reference.track.is_none() || reference.track != index)
                    .min_by_key(|reference| reference.voice);
                return Ok(SubtitleRead::Pending(ReadJob {
                    key: row.get("ratingKey").map(string_value).unwrap_or_default(),
                    account, stream: stream_id, part: info, fingerprint,
                    original: original.map(str::to_string), index, adjust, reference,
                    ffmpeg: self.transcoder.as_ref().map(|transcoder| transcoder.ffmpeg().to_path_buf()),
                }));
            }
        }
        Err(Response::error(404, "rex: not found"))
    }

    /// Revalidate source and original stream after IO; cached output never replaces
    /// `_content` or selections. The caller persists through its normal flush.
    pub(super) fn finish_subtitle_read(&mut self, result: ReadResult) -> Response {
        let ReadResult { job, original, adjusted, reference, measured } = result;
        let Some(row) = self.catalog.get(&job.key) else { return Response::error(404, "rex: not found") };
        let unpacked = crate::catalog::unpacked(row);
        let matching = unpacked.get("Media").and_then(Field::as_array).into_iter().flatten().any(|media| {
            media.get("Part").and_then(Value::as_array).into_iter().flatten().any(|part| {
                part.get("id").map(string_value).as_deref() == Some(job.part.id.as_str())
                    && self.subtitle_read_part(&unpacked, media, part).is_some_and(|info| source_fingerprint(&info) == job.fingerprint)
                    && crate::catalog::part_streams(part).iter().any(|stream| {
                        stream.get("id").and_then(Value::as_i64) == Some(job.stream)
                            && stream.get("_content").and_then(Value::as_str) == job.original.as_deref()
                            && (job.original.is_some() || stream.get("index").and_then(Value::as_i64) == job.index)
                    })
            })
        });
        if !matching {
            return Response::error(409, "rex: subtitle source changed");
        }
        if !job.adjust { return subtitle_response(&original) }
        if let Some(row) = self.catalog.get_mut(&job.key) {
            crate::catalog::unpack_streams(row);
            for media in row.get_mut("Media").and_then(Value::as_array_mut).into_iter().flatten() {
                for part in media.get_mut("Part").and_then(Value::as_array_mut).into_iter().flatten() {
                    if part.get("id").map(string_value).as_deref() != Some(job.part.id.as_str()) { continue }
                    if let Some(reference) = &reference {
                        keep_reference(part, &job.fingerprint, reference);
                    }
                    for stream in part.get_mut("Stream").and_then(Value::as_array_mut).into_iter().flatten() {
                        if stream.get("id").and_then(Value::as_i64) != Some(job.stream) { continue }
                        let cache = stream.as_object_mut().unwrap().entry("_subtitleSyncCache").or_insert_with(|| json!({}));
                        cache[job.account.to_string()] = json!({"source": job.fingerprint, "index": job.index, "original": original, "adjusted": adjusted, "measured": measured});
                    }
                }
            }
            self.dirty = true;
        }
        subtitle_response(&adjusted)
    }

    /// Run on unpacked metadata before removing internal fields. No source IO or FFmpeg.
    pub(super) fn project_subtitle_capabilities(&self, row: &mut Value) {
        let count = row.get("Media").and_then(Value::as_array).map_or(0, Vec::len);
        for media_index in 0..count {
            let mut voice = false;
            let parts = row["Media"][media_index].get("Part").and_then(Value::as_array).map_or(0, Vec::len);
            for part_index in 0..parts {
                let media = &row["Media"][media_index];
                let info = self.subtitle_read_part(row, media, &media["Part"][part_index]);
                let fingerprint = info.as_ref().map(source_fingerprint);
                let part = &mut row["Media"][media_index]["Part"][part_index];
                let references = saved_references(part, fingerprint.as_deref());
                voice |= references.iter().any(|reference| reference.voice);
                for stream in part.get_mut("Stream").and_then(Value::as_array_mut).into_iter().flatten() {
                    if stream.get("streamType").and_then(Value::as_i64) == Some(3) {
                        let index = if stream.get("_content").is_none() { stream.get("index").and_then(Value::as_i64) } else { None };
                        let capable = crate::mediainfo::subtitle_sync_text(stream) && info.as_ref().is_some_and(|info| {
                            info.duration > 0 && (self.transcoder.is_some() || info.text_tracks.iter().any(|track| Some(*track) != index)
                                || references.iter().any(|reference| reference.track.is_none() || reference.track != index))
                        });
                        stream["canAutoSync"] = json!(capable);
                    }
                    if let Some(stream) = stream.as_object_mut() { stream.shift_remove("_subtitleSyncCache"); }
                }
                if let Some(part) = part.as_object_mut() { part.shift_remove("_subtitleSyncReference"); }
            }
            row["Media"][media_index]["hasVoiceActivity"] = json!(voice);
        }
    }
}

/// A track the meter can stand on: three cues or more in at least half the windows. Against a
/// forced track (a real WEB-DL's: 12 lines, all within its first six minutes, measured 2026-10-20)
/// every candidate reads nothing. Tracks flagged forced are passed over already; this catches
/// one whose flag is missing (ponytail: not yet seen unflagged in a real library).
fn spans(cues: &[(f64, f64)], starts: &[f64]) -> bool {
    let full = starts.iter().filter(|start| cues.iter().filter(|(a, b)| *b > **start && *a < **start + WIN).count() >= 3).count();
    full * 2 >= starts.len() && !starts.is_empty()
}

// -- the jobs --------------------------------------------------------------------------------

/// The subtitle jobs running, by item and Part (`job_name`), and the automatic searches that
/// found nothing, by item, Part and language: until when they are not run again, or None for one
/// the provider refused, never again. Each version of an item is its own (Discord #rex-support,
/// 2026-11-13: a version's job used to block, and stand for, the version being played).
#[derive(Debug, Default)]
pub(crate) struct Jobs {
    running: Mutex<HashMap<String, usize>>,
    misses: Mutex<HashMap<String, Option<Instant>>>,
    /// Automatic subtitles kept unchecked by a detail request (no text track to check against,
    /// and audio is read only for a play), by item and language: the stream a play checks.
    unchecked: Mutex<HashMap<String, i64>>,
}

impl Jobs {
    fn start(&self, key: &str) {
        *self.running.lock().unwrap_or_else(PoisonError::into_inner).entry(key.to_string()).or_insert(0) += 1;
    }

    fn finish(&self, key: &str) {
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = running.get_mut(key) {
            *count -= 1;
            if *count == 0 {
                running.remove(key);
            }
        }
    }

    /// Whether a job runs for any version of the item `key`.
    fn running(&self, key: &str) -> bool {
        let prefix = format!("{key}\u{1f}");
        self.running.lock().unwrap_or_else(PoisonError::into_inner).keys().any(|name| name.starts_with(&prefix))
    }

    /// Whether a job runs for this Part (`job_name`).
    fn busy(&self, name: &str) -> bool {
        self.running.lock().unwrap_or_else(PoisonError::into_inner).contains_key(name)
    }

    fn missed(&self, what: &str) -> bool {
        self.misses.lock().unwrap_or_else(PoisonError::into_inner).get(what).is_some_and(|until| until.is_none_or(|until| Instant::now() < until))
    }

    fn miss(&self, what: String, refused: bool) {
        let mut misses = self.misses.lock().unwrap_or_else(PoisonError::into_inner);
        misses.retain(|_, until| until.is_none_or(|until| Instant::now() < until));
        misses.insert(what, (!refused).then(|| Instant::now() + MISS_FOR));
    }

    fn unchecked(&self, what: &str) -> Option<i64> {
        self.unchecked.lock().unwrap_or_else(PoisonError::into_inner).get(what).copied()
    }

    fn set_unchecked(&self, what: String, stream: Option<i64>) {
        let mut unchecked = self.unchecked.lock().unwrap_or_else(PoisonError::into_inner);
        match stream {
            Some(stream) => unchecked.insert(what, stream),
            None => unchecked.remove(&what),
        };
    }

    fn wait(&self, key: &str, limit: Duration) {
        let deadline = Instant::now() + limit;
        while self.running(key) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
    }
}

#[derive(Debug)]
pub(crate) enum Task {
    /// Plex Web's apply of a search row: that candidate, measured and put right.
    Apply { offer: Candidate, activity: Map<String, Value>, translation: Option<Translation> },
    /// The account's settings want a subtitle the Part lacks: rex's pick. `replaces` is the
    /// stream a detail request kept unchecked, which a play's job checks against the audio.
    Automatic { replaces: Option<i64> },
}

pub(crate) struct Translation {
    endpoint: String,
    auth: Option<String>,
    language: String,
    original: String,
}

impl std::fmt::Debug for Translation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Translation").field("endpoint", &self.endpoint).field("language", &self.language).finish_non_exhaustive()
    }
}

/// A language as rex's stored streams write it: ISO 639-2 (`row_language`), terminology form.
/// A stream rex stored reads `eng` and Plex Web searches `language=en` (the reference's search
/// request, `plex_search_apply_s143.json`); `provider_language` left those two different.
fn same_language(a: &str, b: &str) -> bool {
    let code = |language: &str| crate::mediainfo::terminology(&row_language(language).0).to_ascii_lowercase();
    code(a) == code(b)
}

/// A language as a source's subtitle service takes it: ISO 639-1 where there is one (`eng` ->
/// `en`), `pt-BR` as it is. rex-addons' `from` and `to` are such codes (`en`, `my`, `pt-BR`).
fn service_language(language: &str) -> String {
    let provider = provider_language(language);
    if provider.len() != 3 {
        return provider;
    }
    crate::mediainfo::language_tag_of_code(crate::mediainfo::terminology(&provider)).unwrap_or(provider)
}

fn part_text_streams<'a>(row: &'a Value, part_id: &str, account: i64) -> impl Iterator<Item = &'a Value> {
    let part = row.get("Media").and_then(Value::as_array).into_iter().flatten()
        .flat_map(|media| media.get("Part").and_then(Value::as_array).into_iter().flatten())
        .find(|part| part.get("id").map(string_value).as_deref() == Some(part_id));
    part.and_then(|part| part.get("Stream")).and_then(Value::as_array).into_iter().flatten().filter(move |stream| {
        stream.get("streamType").and_then(Field::as_i64) == Some(3)
            && stream.get("codec").and_then(Field::as_str) == Some("srt")
            && stream.get("userID").is_none_or(|user| string_value(user).parse::<i64>().ok() == Some(account))
            && stream.get("_content").and_then(Field::as_str).is_some_and(|text| !text.is_empty() && text.len() <= 1_000_000)
    })
}

fn translate_subrip(translation: &Translation, target: &str) -> Option<String> {
    if translation.original.len() > 1_000_000 { return None; }
    let cues = text_cues(&translation.original);
    if cues.is_empty() || cues.len() > 10_000 { return None; }
    let lines: Vec<Value> = cues.iter().enumerate().map(|(index, (_, _, text))| json!({"id": index.to_string(), "text": text})).collect();
    let body = serde_json::to_vec(&json!({"from": translation.language, "to": target, "lines": lines})).ok()?;
    let mut headers = vec![("Content-Type", "application/json".to_string())];
    headers.extend(translation.auth.clone().map(|auth| ("Authorization", auth)));
    let mut reply = upstream::open("POST", &translation.endpoint, &headers, &body, ADDON_SEARCH_TIME).ok()?;
    if !matches!(reply.status, 200 | 202) { return None; }
    let mut answer: Value = serde_json::from_slice(&reply.read_body(4 << 20).ok()?).ok()?;
    if reply.status == 202 {
        let id = answer.get("job")?.as_str()?.to_string();
        if id.len() != 32 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) { return None; }
        let url = format!("{}/{}", translation.endpoint, id);
        let deadline = Instant::now() + TRANSLATE_TIME;
        loop {
            if Instant::now() >= deadline { return None; }
            thread::sleep(Duration::from_secs(2));
            answer = serde_json::from_slice(&addon_response(&url, translation.auth.as_deref(), 4 << 20, ADDON_SEARCH_TIME)?.0).ok()?;
            match answer.get("state").and_then(Value::as_str) {
                Some("done") => break,
                Some("queued" | "running") => continue,
                _ => return None,
            }
        }
    }
    let lines = answer.get("lines")?.as_array()?;
    if lines.len() != cues.len() { return None; }
    let mut translated = Vec::with_capacity(cues.len());
    for (index, ((start, end, _), line)) in cues.into_iter().zip(lines).enumerate() {
        if line.get("id")?.as_str()?.parse::<usize>().ok()? != index { return None; }
        translated.push((start, end, line.get("text")?.as_str()?.to_string()));
    }
    Some(subrip(&translated))
}

/// Blank lines between cues: real files hold runs of them, and lines of spaces.
fn blank_runs() -> &'static regex::Regex {
    static PATTERN: OnceLock<regex::Regex> = OnceLock::new();
    PATTERN.get_or_init(|| regex::Regex::new(r"\n[ \t]*\n(?:[ \t]*\n)*").expect("compiles"))
}

/// The cues of a SubRip or WebVTT text: start and end in seconds, and the text. A block with no
/// timing line (WebVTT's header, `NOTE`, `STYLE`) or no text is no cue; a cue's number or
/// WebVTT identifier, at most one line before its timing, is not kept.
fn text_cues(text: &str) -> Vec<(f64, f64, String)> {
    let text = text.trim_start_matches('\u{feff}').replace("\r\n", "\n").replace('\r', "\n");
    let mut cues = Vec::new();
    for block in blank_runs().split(text.trim_matches('\n')) {
        let lines: Vec<&str> = block.lines().collect();
        let Some(at) = lines.iter().position(|line| line.contains("-->")).filter(|at| *at <= 1) else { continue };
        let Some(caps) = time_pattern().captures(lines[at]) else { continue };
        let start = seconds(caps.get(1).map(|m| m.as_str()), &caps[2], &caps[3], &caps[5]);
        let end = seconds(caps.get(7).map(|m| m.as_str()), &caps[8], &caps[9], &caps[11]);
        let body = lines[at + 1..].join("\n");
        if !body.trim().is_empty() {
            cues.push((start, end, body));
        }
    }
    cues
}

/// Cues as SubRip, numbered from 1.
fn subrip(cues: &[(f64, f64, String)]) -> String {
    let stamp = |time: f64| {
        let ms = (time.max(0.0) * 1000.0).round() as i64;
        format!("{:02}:{:02}:{:02},{:03}", ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000)
    };
    cues.iter().enumerate().map(|(index, (start, end, text))| format!("{}\n{} --> {}\n{text}\n\n", index + 1, stamp(*start), stamp(*end))).collect()
}

/// MicroDVD (`{start}{end}text`, frames, `|` between lines) as SubRip. Its frame rate is the
/// one its first line may give (`{1}{1}23.976`), else 23.976; a wrong one is a constant ratio,
/// which the meter finds and `retime` corrects.
fn microdvd_to_subrip(text: &str) -> Option<String> {
    static LINE: OnceLock<regex::Regex> = OnceLock::new();
    static STYLE: OnceLock<regex::Regex> = OnceLock::new();
    let line = LINE.get_or_init(|| regex::Regex::new(r"^\{(\d+)\}\{(\d*)\}(.*)$").expect("compiles"));
    let style = STYLE.get_or_init(|| regex::Regex::new(r"\{[^}]*\}").expect("compiles"));
    let mut fps = 23.976;
    let mut cues = Vec::new();
    for (index, row) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        let Some(caps) = line.captures(row.trim()) else { continue };
        let (start, end) = (caps[1].parse::<f64>().ok()?, caps[2].parse::<f64>().unwrap_or(0.0));
        if index == 0 && start <= 1.0 && end <= 1.0 {
            if let Some(rate) = caps[3].trim().parse::<f64>().ok().filter(|rate| *rate > 1.0 && *rate < 200.0) {
                fps = rate;
                continue;
            }
        }
        let body = style.replace_all(&caps[3], "").replace('|', "\n");
        if !body.trim().is_empty() {
            cues.push((start / fps, end.max(start) / fps, body));
        }
    }
    (!cues.is_empty()).then(|| subrip(&cues))
}

/// A source's file as rex keeps it. SubRip, ASS and SSA stay as they are; WebVTT and MicroDVD,
/// which a real PMS takes neither as an upload nor as a sidecar (`docs/feed-api.md`), become
/// SubRip, so the stream is a format every client and the transcoder were measured with. The
/// format is the service's `X-Subtitle-Format`, else a WebVTT text's own header.
fn as_stored(bytes: Vec<u8>, format: Option<&str>) -> Vec<u8> {
    let vtt = format == Some("vtt") || bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes).starts_with(b"WEBVTT");
    let microdvd = format == Some("sub");
    if !vtt && !microdvd {
        return bytes;
    }
    let (text, _) = decode_text(&bytes);
    let converted = if vtt { Some(subrip(&text_cues(&text))).filter(|text| !text.is_empty()) } else { microdvd_to_subrip(&text) };
    converted.map(String::into_bytes).unwrap_or(bytes)
}

#[derive(Debug)]
pub(crate) struct Job {
    key: String,
    account: i64,
    search: Search,
    ffmpeg: Option<PathBuf>,
    /// An FFmpeg this job does not read audio with (a detail request's): its pick is kept
    /// unchecked for a play to check.
    audio_later: bool,
    task: Task,
    jobs: Arc<Jobs>,
}

/// What a job runs under in `Jobs`: its item and the Part it is for.
fn job_name(key: &str, part: &str) -> String {
    format!("{key}\u{1f}{part}")
}

struct Finish(Arc<Jobs>, String);

impl Drop for Finish {
    fn drop(&mut self) {
        self.0.finish(&self.1);
    }
}

/// Run a job on a thread of its own: everything but storing its answer is done off the lock.
pub(super) fn spawn(runtime: &SharedRuntime, job: Job) {
    let shared = Arc::clone(runtime);
    let (jobs, name) = (Arc::clone(&job.jobs), job_name(&job.key, &job.search.part.id));
    if thread::Builder::new().name("subtitles".to_string()).spawn(move || run(&shared, job)).is_err() {
        jobs.finish(&name);
    }
}

fn run(shared: &SharedRuntime, job: Job) {
    let _finish = Finish(Arc::clone(&job.jobs), job_name(&job.key, &job.search.part.id));
    let Job { key, account, search, ffmpeg, audio_later, task, jobs } = job;
    let begun = Instant::now();
    if let Task::Apply { offer, activity, translation: Some(translation) } = &task {
        let translated = translate_subrip(translation, &provider_language(&offer.language));
        let mut guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(text) = translated {
            guard.store_subtitle(&key, account, &search, offer, text, true);
        } else {
            warning!("SUBTITLE apply {key}: translation did not finish");
        }
        let mut activity = activity.clone();
        activity.insert("progress".into(), json!(100));
        guard.notify_activity(&activity, "ended");
        guard.catalog.pack_pending();
        let snapshot = guard.flush_state();
        drop(guard);
        write_or_log(snapshot);
        return;
    }
    let (hash, candidates, refused) = match &task {
        Task::Apply { offer, .. } => (None, vec![offer.clone()], false),
        Task::Automatic { .. } => {
            let hash = hash_of(&search.part);
            let found = search_all(&search, hash.as_deref());
            let refused = found.is_none();
            (hash.filter(|_| search.part.hash.is_none()), found.unwrap_or_default(), refused)
        }
    };
    let windows = if candidates.is_empty() { None } else { reference(&search.part, ffmpeg.as_deref()) };
    let mut texts = HashMap::new();
    let top = if windows.is_some() { MEASURED } else { 1 };
    let picked = pick(&search.part.file, &candidates, top, |at| {
        let raw = download(&candidates[at], search.agent.as_ref(), &search.addon_sources)?;
        let (text, garbled) = decode_text(&raw);
        let reading = windows.as_ref().map_or_else(Reading::unknown, |windows| measure(windows, &cues(&text)));
        info!(
            "SUBTITLE measured {key}: {} ({}) {} ratio {} lag {:.2}s z {}",
            candidates[at].title, candidates[at].provider, reading.verdict.name(), reading.ratio, reading.offset, reading.z
        );
        texts.insert(at, text);
        Some((reading, garbled))
    });
    let chosen = picked.and_then(|(at, fix)| {
        let text = texts.remove(&at)?;
        let text = match &fix {
            Some(fix) => retime(&text, fix.factor, fix.offset),
            None => text,
        };
        Some((at, fix, text))
    });
    let mut guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(hash) = &hash {
        guard.keep_hash(&key, &search.part.id, hash);
    }
    let applied = matches!(task, Task::Apply { .. });
    let replaces = match task {
        Task::Automatic { replaces } => replaces,
        Task::Apply { .. } => None,
    };
    let unchecked = format!("{}\u{1f}{}", job_name(&key, &search.part.id), provider_language(&search.language));
    match chosen {
        Some((at, fix, text)) => {
            let candidate = &candidates[at];
            let stored = match replaces {
                Some(stream) => guard.replace_subtitle(&key, stream, account, candidate, text),
                None => guard.store_subtitle(&key, account, &search, candidate, text, applied),
            };
            // Checked now, or never to be: a play's job read the audio, and without an FFmpeg
            // nothing will. Only a detail request's pick waits for a play.
            jobs.set_unchecked(unchecked.clone(), stored.filter(|_| !applied && windows.is_none() && audio_later));
            info!(
                "SUBTITLE {} {key} -> stream {} {} ({}){} in {:.1}s",
                if applied { "applied" } else { "automatic" },
                stored.map_or_else(|| "none".to_string(), |id| id.to_string()),
                candidate.title,
                candidate.provider,
                fix.map_or_else(String::new, |fix| format!(", corrected by ratio {} and {:.2}s", fix.ratio, fix.offset)),
                begun.elapsed().as_secs_f64()
            );
        }
        None if applied => warning!("SUBTITLE apply {key}: the subtitle could not be downloaded"),
        // The kept one stays as it was; it is not checked again.
        None if replaces.is_some() => jobs.set_unchecked(unchecked.clone(), None),
        // Logged where the provider answered.
        None if refused => jobs.miss(unchecked, true),
        None => {
            info!("SUBTITLE automatic {key}: nothing found in {}, not searched again for a day", search.language);
            jobs.miss(unchecked, false);
        }
    }
    if let Task::Apply { mut activity, .. } = task {
        activity.insert("progress".to_string(), json!(100));
        guard.notify_activity(&activity, "ended");
    }
    guard.catalog.pack_pending();
    let snapshot = guard.flush_state();
    drop(guard);
    write_or_log(snapshot);
}

/// A search row's fields, and a stored one's, in the order the reference writes them
/// (`plex_search_apply_s143.json`): the stored one adds `selected` (an apply), `transient` and
/// the `userID` that added it. `id` and `key` are left for the caller.
fn offer_fields(candidate: &Candidate, stored: Option<(bool, i64)>, codec: &str) -> Map<String, Value> {
    let (code, name) = row_language(&candidate.language);
    let mut fields = Map::new();
    fields.insert("id".to_string(), Value::Null);
    fields.insert("key".to_string(), Value::Null);
    fields.insert("streamType".to_string(), json!(3));
    fields.insert("canAutoSync".to_string(), json!(false));
    if stored.is_some_and(|(selected, _)| selected) {
        fields.insert("selected".to_string(), json!(true));
    }
    fields.insert("codec".to_string(), json!(codec));
    fields.insert("language".to_string(), json!(name));
    fields.insert("languageTag".to_string(), json!(code));
    fields.insert("languageCode".to_string(), json!(code));
    fields.insert("format".to_string(), json!(codec));
    fields.insert("providerTitle".to_string(), json!(candidate.provider));
    // The provider's number, which the reference answers as a string.
    if let Some(score) = &candidate.score {
        fields.insert("score".to_string(), json!(string_value(score)));
    }
    fields.insert("sourceKey".to_string(), json!(candidate.locator));
    fields.insert("title".to_string(), json!(candidate.title));
    if let Some((_, user)) = stored {
        fields.insert("transient".to_string(), json!("1"));
        fields.insert("userID".to_string(), json!(user.to_string()));
    }
    fields
}

/// What a request's account wants subtitled: its subtitle language when its settings show
/// subtitles always (2), or with audio in another language (1) and the Part's audio is.
fn wanted_language(streams: &[Value], prefs: &crate::mediainfo::TrackPrefs) -> Option<String> {
    let language = prefs.subtitle.clone().filter(|language| !language.is_empty())?;
    match prefs.subtitles {
        2 => Some(language),
        1 => {
            let (audio, _) = crate::mediainfo::chosen_tracks(streams, prefs);
            let spoken = streams
                .iter()
                .find(|stream| audio.is_some() && stream.get("id").and_then(Field::as_i64) == audio)
                .and_then(crate::mediainfo::stream_language);
            (spoken != Some(crate::mediainfo::setting_language(&language))).then_some(language)
        }
        _ => None,
    }
}

/// Where the ids of search rows and the subtitles kept from them start. A Part's own streams are
/// `part * 100 + n` with parts `key * 10` (`scan::leaf_for`), so this is a range they reach only
/// past two million rows; and it needs no pass over the library, which an upload's id does.
const SUBTITLE_IDS: i64 = 2_000_000_000;

impl Runtime {
    /// The stream id an upload takes: the next after the highest the server holds (measured on
    /// the copy), and after every id a subtitle search handed out.
    pub(super) fn next_stream_id(&self) -> i64 {
        let held = self
            .catalog
            .hot()
            .lazy()
            .flat_map(|item| item.get("Media").and_then(Field::as_array).cloned().unwrap_or_default())
            .flat_map(|media| media.get("Part").and_then(Value::as_array).cloned().unwrap_or_default())
            .filter_map(|part| crate::catalog::max_stream_id(&part))
            .max()
            .unwrap_or(0);
        (held + 1).max(self.subtitle_serial)
    }

    /// `count` ids for search rows or a kept subtitle, each search's new (the reference's 386-389,
    /// then 390-393, its applied stream 394). The counter is kept in the state file.
    pub(super) fn mint_subtitle_ids(&mut self, count: usize) -> i64 {
        let id = self.subtitle_serial.max(SUBTITLE_IDS);
        self.subtitle_serial = id + count as i64;
        id
    }

    /// Stream `id`, a subtitle with its text (`_content`), on `key`'s row: in the Part `part`
    /// names, else the first. `fields` holds the row in its order, `id` and `key` left to fill.
    /// `select` deselects every other subtitle of every Part of the row and selects it. Answers
    /// None when the row has no Part.
    pub(super) fn add_subtitle_stream(&mut self, key: &str, part: Option<&str>, id: i64, mut fields: Map<String, Value>, content: String, select: bool) -> Option<i64> {
        fields.insert("id".to_string(), json!(id));
        fields.insert("key".to_string(), json!(format!("/library/streams/{id}")));
        crate::mediainfo::stream_titles(&mut fields, None, None);
        fields.insert("_content".to_string(), json!(content));
        let row = self.catalog.get_mut(key)?;
        // Packed again with the request's other writes (`pack_pending`).
        crate::catalog::unpack_streams(row);
        let mut parts = row
            .get_mut("Media")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
            .filter_map(|media| media.get_mut("Part").and_then(Value::as_array_mut))
            .flatten()
            .filter_map(Value::as_object_mut)
            .collect::<Vec<_>>();
        let target = part.and_then(|part| parts.iter().position(|row| row.get("id").map(string_value).as_deref() == Some(part))).unwrap_or(0);
        if parts.is_empty() {
            return None;
        }
        if select {
            for streams in parts.iter_mut().filter_map(|part| part.get_mut("Stream").and_then(Value::as_array_mut)) {
                for existing in streams.iter_mut().filter(|stream| stream.get("streamType").and_then(Value::as_i64) == Some(3)) {
                    if let Some(existing) = existing.as_object_mut() {
                        existing.shift_remove("selected");
                    }
                }
            }
        }
        if let Some(streams) = parts[target].entry("Stream".to_string()).or_insert_with(|| Value::Array(Vec::new())).as_array_mut() {
            streams.push(Value::Object(fields));
        }
        self.subtitle_serial = self.subtitle_serial.max(id + 1);
        self.dirty = true;
        self.save_if_dirty();
        Some(id)
    }

    /// The OpenSubtitles hash kept on the Part it was read for.
    fn keep_hash(&mut self, key: &str, part: &str, hash: &str) {
        let Some(row) = self.catalog.get_mut(key) else { return };
        for media in row.get_mut("Media").and_then(Value::as_array_mut).into_iter().flatten() {
            for found in media.get_mut("Part").and_then(Value::as_array_mut).into_iter().flatten() {
                if found.get("id").map(string_value).as_deref() == Some(part) {
                    if let Some(object) = found.as_object_mut() {
                        object.insert("_osHash".to_string(), json!(hash));
                        self.dirty = true;
                    }
                }
            }
        }
    }

    /// A downloaded subtitle kept on the item, as the reference keeps an applied one, and for
    /// an automatic one the owner's tracks selected again by their settings.
    fn store_subtitle(&mut self, key: &str, account: i64, search: &Search, candidate: &Candidate, text: String, applied: bool) -> Option<i64> {
        let codec = if is_ass(&text) { "ass" } else { "srt" };
        let fields = offer_fields(candidate, Some((applied, account)), codec);
        let id = self.mint_subtitle_ids(1);
        self.add_subtitle_stream(key, Some(&search.part.id), id, fields, text, applied)?;
        if !applied {
            if let Some(prefs) = self.track_prefs.clone() {
                if let Some(media) = self.catalog.get_mut(key).and_then(|row| row.get_mut("Media")) {
                    crate::mediainfo::select_media_tracks(media, &prefs);
                }
            }
        }
        Some(id)
    }

    /// A kept automatic subtitle put right in place: same id and key, the play's pick and text.
    fn replace_subtitle(&mut self, key: &str, stream: i64, account: i64, candidate: &Candidate, text: String) -> Option<i64> {
        let codec = if is_ass(&text) { "ass" } else { "srt" };
        let row = self.catalog.get_mut(key)?;
        crate::catalog::unpack_streams(row);
        let found = row
            .get_mut("Media")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
            .filter_map(|media| media.get_mut("Part").and_then(Value::as_array_mut))
            .flatten()
            .filter_map(|part| part.get_mut("Stream").and_then(Value::as_array_mut))
            .flatten()
            .filter_map(Value::as_object_mut)
            .find(|existing| existing.get("id").and_then(Value::as_i64) == Some(stream))?;
        let selected = found.get("selected").is_some_and(truthy);
        let mut fields = offer_fields(candidate, Some((selected, account)), codec);
        fields.insert("id".to_string(), json!(stream));
        fields.insert("key".to_string(), json!(format!("/library/streams/{stream}")));
        crate::mediainfo::stream_titles(&mut fields, None, None);
        fields.insert("_content".to_string(), json!(text));
        *found = fields;
        self.dirty = true;
        self.save_if_dirty();
        Some(stream)
    }

    fn subtitle_agent(&self) -> Option<Agent> {
        let claim = self.plextv.claim.lock().unwrap_or_else(PoisonError::into_inner);
        let token = claim.token.clone().filter(|token| !token.is_empty())?;
        Some(Agent { token, machine: claim.machine.clone(), name: claim.name.clone(), version: claim.version.clone() })
    }

    /// What a search of `key` in `language` asks, None when there is nobody to ask
    /// or no source holds the Part. `media` is the version (`subtitle_media`).
    fn subtitle_search_spec(&self, row: &Value, language: &str, media: Option<&str>) -> Option<Search> {
        let agent = self.subtitle_agent();
        let row = crate::catalog::unpacked(row);
        let rows = row.get("Media").and_then(Field::as_array)?;
        let chosen = media
            .and_then(|wanted| rows.iter().find(|media| media.get("id").map(string_value).as_deref() == Some(wanted)))
            .or_else(|| rows.first())?;
        let part = chosen.get("Part").and_then(Value::as_array)?.first()?;
        let file = part.get("file").and_then(Value::as_str)?;
        let (source, path) = self.part_source(&row, file)?;
        let (url, auth) = source.ffmpeg_input(&path);
        let streams = part.get("Stream").and_then(Value::as_array).cloned().unwrap_or_default();
        let text = |value: &Value, name: &str| value.get(name).map(string_value).filter(|text| !text.is_empty());
        let readable = matches!(chosen.get("container").and_then(Value::as_str), Some("mkv" | "mp4" | "mov"));
        let text_tracks = streams
            .iter()
            .filter(|_| readable)
            .filter(|stream| {
                stream.get("streamType").and_then(Field::as_i64) == Some(3)
                    && stream.get("key").is_none()
                    && !stream.get("forced").is_some_and(truthy)
                    && matches!(text(stream, "codec").unwrap_or_default().to_ascii_lowercase().as_str(), "srt" | "ass" | "ssa" | "mov_text")
            })
            .filter_map(|stream| stream.get("index").and_then(Value::as_i64))
            .filter(|index| *index >= 0)
            .collect();
        let episode = row.get("type").and_then(Field::as_str) == Some("episode");
        let numbering = episode.then(|| Some((row.get("parentIndex")?.as_i64()?, row.get("index")?.as_i64()?))).flatten();
        let addon_sources = if !episode || numbering.is_some() {
            let own = row.get("_source").and_then(Field::as_str);
            let mut providers: Vec<_> = self.sources.iter().filter_map(|source| {
                Some((Some(source.name.as_str()) != own, source.subtitle_url("search")?, source.authorization()))
            }).collect();
            providers.sort_unstable();
            providers.dedup_by(|a, b| a.1 == b.1);
            providers.into_iter().take(6).map(|(_, url, auth)| AddonSource { url: url.to_string(), auth: auth.map(str::to_string) }).collect()
        } else { Vec::new() };
        if agent.is_none() && addon_sources.is_empty() && !self.sources.iter().any(|source| source.subtitle_url("translate").is_some()) { return None; }
        let title = if episode {
            row.get("grandparentRatingKey").map(string_value).and_then(|key| self.catalog.get(&key)).unwrap_or(&row)
        } else { &row };
        let external_ids = ["imdb", "tmdb"].into_iter().filter_map(|name| {
            let from_guid = title.get("Guid").and_then(Value::as_array).into_iter().flatten()
                .filter_map(|guid| guid.get("id").and_then(Value::as_str))
                .find_map(|guid| guid.split_once("://").filter(|(kind, _)| *kind == name).map(|(_, id)| id.to_string()));
            from_guid.or_else(|| row.as_ref().get("_ids").and_then(|ids| text(ids, name))).map(|id| (name, id))
        }).collect();
        Some(Search {
            language: language.to_string(),
            agent,
            guid: text(&row, "guid").filter(|guid| guid.starts_with("plex://")),
            episode,
            year: text(&row, "year").unwrap_or_default(),
            addon_sources,
            external_ids,
            numbering,
            part: PartInfo {
                id: text(part, "id").unwrap_or_default(),
                url,
                auth,
                size: part.get("size").and_then(Value::as_u64).unwrap_or(0),
                file: file.rsplit('/').next().unwrap_or(file).to_string(),
                duration: chosen.get("duration").or_else(|| part.get("duration")).and_then(Value::as_i64).unwrap_or(0),
                video_codec: text(chosen, "videoCodec").unwrap_or_default(),
                resolution: text(chosen, "videoResolution").unwrap_or_default(),
                text_tracks,
                hash: text(part, "_osHash"),
                content_version: subtitle_content_version(&row, chosen),
                audio_index: streams.iter().filter(|stream| stream.get("streamType").and_then(Field::as_i64) == Some(2))
                    .find_map(|stream| stream.get("index").and_then(Value::as_i64).filter(|index| *index >= 0)),
            },
        })
    }

    fn translation_choices(&self, row: &Value, search: &Search) -> Vec<Candidate> {
        let row = crate::catalog::unpacked(row);
        let Some(stream) = part_text_streams(&row, &search.part.id, self.viewer.id)
            .find(|stream| stream.get("languageCode").and_then(Field::as_str)
                .is_some_and(|language| !same_language(language, &search.language))) else { return Vec::new() };
        let Some(id) = stream.get("id").and_then(Value::as_i64) else { return Vec::new() };
        let language = stream.get("language").and_then(Value::as_str).unwrap_or("existing subtitles");
        self.sources.iter().filter(|source| source.subtitle_url("translate").is_some()).take(6)
            .map(|source| Candidate {
                source: "translate".into(),
                locator: format!("{}:{id}", source.name),
                provider: source.name.trim_start_matches("addon-").into(),
                title: format!("Translate from {language}"),
                codec: "srt".into(),
                language: provider_language(&search.language),
                ..Candidate::default()
            }).collect()
    }

    /// `GET /library/metadata/{id}/subtitles?language=`: Plex and registered providers asked
    /// with the lock released (`agent_answer`), their candidates ranked by rex and answered as
    /// the reference's Stream rows, each search minting new local ids (the reference's 386-389,
    /// then 390-393) that keep the candidate for the apply. With nobody to ask, the empty
    /// container it always answered.
    pub(super) fn subtitle_search(&mut self, key: &str, row: &Value, query: &HashMap<String, String>, language: &str) -> Response {
        let answer = |runtime: &Self, rows: Vec<Value>| {
            let mut fields = Map::from_iter([("size".to_string(), json!(rows.len()))]);
            if !rows.is_empty() {
                fields.insert("Stream".to_string(), Value::Array(rows));
            }
            // The oracle's `tag_container(size=0, Stream=[])`: the library identity without
            // `allowSync`, as the reference's answer with rows is.
            let mut body = runtime.container(fields, true);
            if let Some(object) = body.get_mut("MediaContainer").and_then(Value::as_object_mut) {
                object.shift_remove("allowSync");
            }
            Response::json(200, body)
        };
        let Some(search) = self.subtitle_search_spec(row, language, self.subtitle_media(key, query.get("mediaItemID").map(String::as_str))) else {
            return answer(self, Vec::new());
        };
        let asked = search.clone();
        let found = self.agent_answer(format!("subtitles\u{1f}{key}\u{1f}{language}"), move || {
            let hash = hash_of(&asked.part);
            let candidates = search_all(&asked, hash.as_deref()).unwrap_or_default();
            json!({"hash": hash, "candidates": candidates.iter().map(Candidate::to_value).collect::<Vec<_>>()})
        });
        let Some(found) = found else {
            return Response::empty(200);
        };
        if let Some(hash) = found.get("hash").and_then(Value::as_str).filter(|_| search.part.hash.is_none()) {
            self.keep_hash(key, &search.part.id, hash);
        }
        let mut candidates = found.get("candidates").and_then(Value::as_array).into_iter().flatten().map(Candidate::from_value).collect::<Vec<_>>();
        let mut order = rank(&search.part.file, &candidates, &|_| 0);
        let translations = self.translation_choices(row, &search);
        order.extend(candidates.len()..candidates.len() + translations.len());
        candidates.extend(translations);
        let base = self.mint_subtitle_ids(candidates.len());
        let mut rows = Vec::new();
        for (number, at) in order.into_iter().enumerate() {
            let id = base + number as i64;
            let candidate = &candidates[at];
            let mut fields = offer_fields(candidate, None, &candidate.codec);
            fields.insert("id".to_string(), json!(id));
            fields.insert("key".to_string(), json!(format!("/library/streams/{id}")));
            crate::mediainfo::stream_titles(&mut fields, None, None);
            rows.push(Value::Object(fields));
            self.subtitle_offers.insert(id, (key.to_string(), candidate.clone()));
        }
        // Plenty for the dialogs open at once; an older row's apply is refused.
        self.subtitle_offers.retain(|id, _| *id >= base - 4096);
        info!("SUBTITLE search {key} {language}: {} candidate(s)", rows.len());
        answer(self, rows)
    }

    /// `PUT /library/metadata/{id}/subtitles?key=/library/streams/{id}&...` (Plex Web's apply):
    /// 200 at once with the activity in `X-Plex-Activity`, its `subtitle.download` started now
    /// and ended when the subtitle is kept, as the reference answered (about 0.5 s later there).
    pub(super) fn subtitle_apply(&mut self, key: &str, row: &Value, query: &HashMap<String, String>) -> Response {
        let offer = query
            .get("key")
            .and_then(|stream| stream.strip_prefix("/library/streams/"))
            .and_then(|id| id.parse::<i64>().ok())
            .and_then(|id| self.subtitle_offers.get(&id).cloned());
        // ponytail: unmeasured -- a stream no search of this server answered for this item.
        let Some((_, offer)) = offer.filter(|(owner, _)| owner == key) else {
            return Response::error(400, "rex: bad request");
        };
        let Some(search) = self.subtitle_search_spec(row, &offer.language, self.subtitle_media(key, query.get("mediaItemID").map(String::as_str))) else {
            return Response::error(400, "rex: bad request");
        };
        let translation = if offer.source == "translate" {
            let translation = || -> Option<Translation> {
                let (name, id) = offer.locator.split_once(':')?;
                let id = id.parse::<i64>().ok()?;
                let source = self.sources.iter().find(|source| source.name == name)?;
                let endpoint = source.subtitle_url("translate")?;
                let row = crate::catalog::unpacked(row);
                let stream = part_text_streams(&row, &search.part.id, self.viewer.id)
                    .find(|stream| stream.get("id").and_then(Field::as_i64) == Some(id))?;
                Some(Translation {
                    endpoint: format!("{endpoint}/translate"),
                    auth: source.authorization().map(str::to_string),
                    language: service_language(stream.get("languageCode")?.as_str()?),
                    original: stream.get("_content")?.as_str()?.to_string(),
                })
            };
            let Some(translation) = translation() else { return Response::error(400, "rex: subtitle no longer available") };
            Some(translation)
        } else { None };
        let activity = super::butler::new_activity("subtitle.download", "Downloading Subtitle", false);
        self.notify_activity(&activity, "started");
        let uuid = activity.get("uuid").map(string_value).unwrap_or_default();
        info!("SUBTITLE apply {key} <- {} ({})", offer.title, offer.provider);
        self.subtitle_jobs.start(&job_name(key, &search.part.id));
        self.pending_subtitle = Some(Job {
            key: key.to_string(),
            account: self.viewer.id,
            search,
            ffmpeg: self.transcoder.as_ref().map(|transcoder| transcoder.ffmpeg().to_path_buf()),
            audio_later: false,
            task: Task::Apply { offer, activity, translation },
            jobs: Arc::clone(&self.subtitle_jobs),
        });
        let mut response = Response::empty(200);
        response.headers.push(("X-Plex-Activity".to_string(), uuid));
        response.headers.push(("Access-Control-Expose-Headers".to_string(), "X-Plex-Activity".to_string()));
        response
    }

    /// Automatic subtitles, on an item's detail request and a play queue's: when the requesting
    /// account's settings want subtitles in a language its Part has none in, a job finds,
    /// measures and keeps one before the playback decision picks the tracks. Only a play's job
    /// reads audio (`playing`): six 90 s windows are a few hundred MB, too much for browsing
    /// (Ben, 2026-10-20). A detail request's pick with nothing else to check it against is kept
    /// unchecked, and the play's job checks it and puts it right in place. Each is for one
    /// version: `media`, the one a playback decision plays, else `subtitle_media`'s; a play queue
    /// of a row of several versions none of which rex saw played leaves it to the decision.
    pub(super) fn subtitles_wanted(&mut self, key: &str, row: &Value, playing: bool, media: Option<&str>) {
        if !matches!(row.get("type").and_then(Value::as_str), Some("movie" | "episode")) || self.pending_subtitle.is_some() {
            return;
        }
        let prefs = if self.viewer.is_owner() { self.track_prefs.clone() } else { self.viewer.prefs.clone() };
        let Some(prefs) = prefs else { return };
        let row = crate::catalog::unpacked(row);
        // Plex's provider places a release by its guid; a real PMS never searched without one
        // (provider_matches_refusals.json's note). A search from the picker still runs.
        if !row.get("guid").and_then(Field::as_str).is_some_and(|guid| guid.starts_with("plex://")) {
            return;
        }
        let media = self.subtitle_media(key, media).map(str::to_string);
        let versions = row.get("Media").and_then(Field::as_array).map_or(&[][..], Vec::as_slice);
        if playing && media.is_none() && versions.len() > 1 {
            return;
        }
        let Some(chosen) = media
            .as_deref()
            .and_then(|wanted| versions.iter().find(|version| version.get("id").map(string_value).as_deref() == Some(wanted)))
            .or_else(|| versions.first())
        else {
            return;
        };
        let part = chosen.pointer("/Part/0").map_or_else(String::new, |part| part.get("id").map(string_value).unwrap_or_default());
        let chosen_id = chosen.get("id").map(string_value);
        let streams = chosen.pointer("/Part/0/Stream").and_then(Value::as_array).cloned().unwrap_or_default();
        let Some(language) = wanted_language(&streams, &prefs) else { return };
        let have = crate::mediainfo::setting_language(&language);
        let miss = format!("{}\u{1f}{}", job_name(key, &part), provider_language(&language));
        let ffmpeg = self.transcoder.as_ref().map(|transcoder| transcoder.ffmpeg().to_path_buf());
        let present = streams.iter().any(|stream| stream.get("streamType").and_then(Value::as_i64) == Some(3) && crate::mediainfo::stream_language(stream).as_deref() == Some(have.as_str()));
        let replaces = match (present, self.subtitle_jobs.unchecked(&miss)) {
            (false, _) => None,
            (true, Some(stream)) if playing && ffmpeg.is_some() => Some(stream),
            (true, _) => return,
        };
        if self.subtitle_jobs.busy(&job_name(key, &part)) || (replaces.is_none() && self.subtitle_jobs.missed(&miss)) {
            return;
        }
        let Some(search) = self.subtitle_search_spec(&row, &language, chosen_id.as_deref()) else { return };
        info!(
            "SUBTITLE automatic {key}: account {} wants {language}{}",
            self.viewer.id,
            if replaces.is_some() { ", checking the kept one against the audio" } else { "" }
        );
        self.subtitle_jobs.start(&job_name(key, &search.part.id));
        self.pending_subtitle = Some(Job {
            key: key.to_string(),
            account: self.viewer.id,
            search,
            audio_later: !playing && ffmpeg.is_some(),
            ffmpeg: ffmpeg.filter(|_| playing),
            task: Task::Automatic { replaces },
            jobs: Arc::clone(&self.subtitle_jobs),
        });
    }

    /// A playback decision's automatic subtitle: for the version it plays (`mediaIndex`), which
    /// rex keeps for the item when it has several (`played_media`). Only the decision names it:
    /// the detail request and the play queue carry no version.
    pub(super) fn subtitles_decided(&mut self, key: &str, query: &HashMap<String, String>) {
        let Some(row) = self.catalog.get(key).cloned() else { return };
        let row = crate::catalog::unpacked(&row).into_owned();
        // `mediaIndex` counts the versions the queue item holds, as the decision reads it.
        let mut played = row.clone();
        if self.queued_media(key, query).is_some_and(|selection| !selection.apply(&mut played)) {
            return;
        }
        let index = query.get("mediaIndex").and_then(|index| index.parse::<usize>().ok()).unwrap_or(0);
        let Some(media) = played.get("Media").and_then(|versions| versions.get(index)?.get("id")).map(string_value) else { return };
        if row.get("Media").and_then(Value::as_array).is_some_and(|versions| versions.len() > 1) {
            self.played_media.insert(key.to_string(), media.clone());
        }
        self.subtitles_wanted(key, &row, true, Some(&media));
    }

    /// Which version of `key` a subtitle is for: the client's (`mediaItemID`), else the one its
    /// last playback decision played, else None (the first). ponytail: unmeasured what a real PMS
    /// does with no `mediaItemID` on an item of several versions; rex follows the one played.
    fn subtitle_media<'a>(&'a self, key: &str, named: Option<&'a str>) -> Option<&'a str> {
        named.filter(|named| !named.is_empty()).or_else(|| self.played_media.get(key).map(String::as_str))
    }

    /// A playback decision for an item whose subtitle job is running waits for it, up to
    /// DECISION_WAIT, with the lock released (`agent_answer`): true while it must answer
    /// nothing yet and be routed again.
    pub(super) fn subtitle_wait(&mut self, key: &str) -> bool {
        let waited = format!("subtitles-wait\u{1f}{key}");
        if !self.subtitle_jobs.running(key) && !self.agent_answers.contains_key(&waited) {
            return false;
        }
        let (jobs, item) = (Arc::clone(&self.subtitle_jobs), key.to_string());
        self.agent_answer(waited, move || {
            jobs.wait(&item, DECISION_WAIT);
            Value::Null
        })
        .is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One request a stub subtitle service saw: method, target, headers (lower-cased names), body.
    type Seen = Arc<Mutex<Vec<(String, String, HashMap<String, String>, Vec<u8>)>>>;

    /// A subtitle service on loopback answering each request with `answer(method, target, body)`:
    /// status, headers, body and how long it takes first.
    fn service(answer: impl Fn(&str, &str, &[u8]) -> (u16, Vec<(&'static str, String)>, Vec<u8>, Duration) + Send + 'static) -> (String, Seen) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let seen: Seen = Arc::default();
        let kept = seen.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                if reader.read_line(&mut first).is_err() { continue; }
                let mut headers = HashMap::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() || line.trim().is_empty() { break; }
                    if let Some((name, value)) = line.split_once(':') { headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string()); }
                }
                let mut body = vec![0; headers.get("content-length").and_then(|length| length.parse().ok()).unwrap_or(0)];
                let _ = reader.read_exact(&mut body);
                let mut parts = first.split_whitespace();
                let (method, target) = (parts.next().unwrap_or_default().to_string(), parts.next().unwrap_or_default().to_string());
                let (status, extra, reply, delay) = answer(&method, &target, &body);
                kept.lock().unwrap().push((method, target, headers, body));
                thread::sleep(delay);
                let mut stream = stream;
                let mut head = format!("HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n", reply.len());
                for (name, value) in extra { head.push_str(&format!("{name}: {value}\r\n")); }
                let _ = stream.write_all(format!("{head}\r\n").as_bytes());
                let _ = stream.write_all(&reply);
            }
        });
        (origin, seen)
    }

    fn translating() -> (String, Seen) {
        service(|_, _, body| {
            let asked: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
            let lines: Vec<Value> = asked["lines"].as_array().into_iter().flatten()
                .map(|line| json!({"id": line["id"], "text": line["text"].as_str().unwrap_or_default().to_uppercase()})).collect();
            (200, vec![("Content-Type", "application/json".into())], serde_json::to_vec(&json!({"job": "0".repeat(32), "state": "done", "lines": lines})).unwrap(), Duration::ZERO)
        })
    }

    /// A stored English track, as `offer_fields` writes one (`languageCode` `eng`), on a film
    /// with a source that translates.
    fn film_with_english_track(name: &str) -> (Runtime, Value) {
        let dir = std::env::temp_dir().join(format!("rex-subtitles-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (code, language) = row_language("en");
        let row = json!({"ratingKey": "1", "key": "/library/metadata/1", "type": "movie", "title": "M", "librarySectionID": 1,
            "Media": [{"id": 1, "Part": [{"id": 5, "file": "/movies/m.mkv", "Stream": [
                {"id": 7, "streamType": 3, "codec": "srt", "languageCode": code, "language": language,
                 "_content": "1\n00:00:01,000 --> 00:00:02,000\nHi\n"}]}]}]});
        let catalog = json!({"format": 1, "machineIdentifier": "m", "friendlyName": "r",
            "sections": [{"key": "1", "type": "movie", "title": "Movies", "Location": [{"path": "/movies"}]}], "items": [row]});
        std::fs::write(dir.join("catalog.json"), serde_json::to_vec(&catalog).unwrap()).unwrap();
        let mut runtime = Runtime::load(RuntimeOptions { catalog: dir.join("catalog.json"), state: Some(dir.join("no-state")),
            assert_claimed: true, ..RuntimeOptions::default() }).unwrap();
        runtime.put_source(super::super::source::Source::register("addon-lt", &json!({"url": "http://127.0.0.1:9/bytes/lt",
            "subtitles": {"url": "http://127.0.0.1:9/subtitles/lt", "translate": true}})).unwrap());
        let row = runtime.catalog.get("1").unwrap().clone();
        (runtime, row)
    }

    fn search_for(language: &str, file: &str, addons: Vec<AddonSource>) -> Search {
        Search { language: language.into(), agent: None, guid: None, episode: false, year: String::new(), addon_sources: addons,
            external_ids: vec![("imdb", "tt0032599".into())], numbering: None,
            part: PartInfo { id: "5".into(), file: file.into(), ..PartInfo::default() } }
    }

    /// Plex Web searches `language=en` (`plex_search_apply_s143.json`) and the English track rex
    /// stored reads `eng`: that track is no translation into English. Into German it is, from `en`.
    #[test]
    fn a_track_in_the_searched_language_is_not_offered_for_translation() {
        let (runtime, row) = film_with_english_track("same-language");
        assert_eq!(row_language("en").0, "eng");
        let offers = |language: &str| runtime.translation_choices(&row, &search_for(language, "m.mkv", Vec::new()));
        assert!(offers("en").is_empty(), "offered {:?} into English", offers("en").iter().map(|offer| &offer.title).collect::<Vec<_>>());
        assert_eq!(offers("de").iter().map(|offer| offer.title.as_str()).collect::<Vec<_>>(), ["Translate from English"]);
        assert_eq!(service_language("eng"), "en", "rex-addons' `from` is a code such as en");
        assert_eq!(service_language("ger"), "de");
        assert_eq!(service_language("pt-BR"), "pt-BR");
    }

    /// Real SubRip files hold runs of blank lines between cues, and a WebVTT text can be stored
    /// as `srt`: each translates cue by cue, as numbered SubRip.
    #[test]
    fn a_translation_reads_blank_line_runs_and_webvtt() {
        let (origin, seen) = translating();
        let translate = |original: &str| translate_subrip(&Translation { endpoint: format!("{origin}/subtitles/lt/translate"), auth: None,
            language: "en".into(), original: original.into() }, "de");
        let expected = "1\n00:00:01,000 --> 00:00:02,000\nHELLO\n\n2\n00:00:03,000 --> 00:00:04,500\nWORLD\nAGAIN\n\n";
        for original in [
            "1\n00:00:01,000 --> 00:00:02,000\nHello\n\n2\n00:00:03,000 --> 00:00:04,500\nWorld\nagain\n",
            "\u{feff}1\r\n00:00:01,000 --> 00:00:02,000\r\nHello\r\n\r\n\r\n \r\n2\r\n00:00:03,000 --> 00:00:04,500\r\nWorld\r\nagain\r\n\r\n",
            "WEBVTT\n\nNOTE made by hand\n\n00:01.000 --> 00:02.000 align:start\nHello\n\nsecond\n00:00:03.000 --> 00:00:04.500\nWorld\nagain\n",
        ] {
            assert_eq!(translate(original).as_deref(), Some(expected), "{original:?}");
        }
        assert_eq!(seen.lock().unwrap().len(), 3);
    }

    /// rex-addons gives `subtitle()` 90 s and its download 30 s more: a file ready after 9 s is
    /// fetched, where rex's 8 s lost it.
    #[test]
    fn an_addon_file_ready_after_nine_seconds_is_fetched() {
        let (origin, _) = service(|_, _, _| (200, vec![("X-Subtitle-Format", "srt".into())], b"1\n00:00:01,000 --> 00:00:02,000\nHi\n".to_vec(), Duration::from_secs(9)));
        let addon = AddonSource { url: format!("{origin}/subtitles/x"), auth: None };
        let candidate = Candidate { source: "addon".into(), locator: format!("{}/file/subdl%3Aa?lang=en", addon.url), ..Candidate::default() };
        assert!(download(&candidate, None, &[addon]).is_some(), "rex gave up on the addon's file");
    }

    /// A source registered with credentials is asked for subtitles with them: its search, its
    /// files, a translation and the translation's job.
    #[test]
    fn subtitle_service_requests_carry_the_sources_credentials() {
        let (origin, seen) = service(|method, target, _| match (method, target.split('?').next().unwrap_or_default()) {
            ("GET", path) if path.ends_with("/search") => (200, vec![], br#"{"candidates": [{"id": "a/1", "lang": "en"}]}"#.to_vec(), Duration::ZERO),
            ("GET", path) if path.contains("/file/") => (200, vec![], b"1\n00:00:01,000 --> 00:00:02,000\nHi\n".to_vec(), Duration::ZERO),
            ("POST", _) => (202, vec![], format!(r#"{{"job": "{}"}}"#, "a".repeat(32)).into_bytes(), Duration::ZERO),
            _ => (200, vec![], br#"{"state": "done", "lines": [{"id": "0", "text": "Hallo"}]}"#.to_vec(), Duration::ZERO),
        });
        let source = super::super::source::Source::register("zurg", &json!({"url": format!("{origin}/dav"), "user": "u", "password": "secret",
            "subtitles": {"url": format!("{origin}/subs"), "search": true, "translate": true}})).unwrap();
        let addon = AddonSource { url: source.subtitle_url("search").unwrap().into(), auth: source.authorization().map(str::to_string) };
        let found = search_all(&search_for("en", "m.mkv", vec![addon.clone()]), None).unwrap();
        assert_eq!(found.len(), 1);
        assert!(download(&found[0], None, &[addon.clone()]).is_some());
        let translation = Translation { endpoint: format!("{}/translate", addon.url), auth: addon.auth.clone(), language: "en".into(),
            original: "1\n00:00:01,000 --> 00:00:02,000\nHi\n".into() };
        assert!(translate_subrip(&translation, "de").is_some_and(|text| text.contains("Hallo")));
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 4);
        for (method, target, headers, _) in seen.iter() {
            assert_eq!(headers.get("authorization").map(String::as_str), Some("Basic dTpzZWNyZXQ="), "{method} {target}");
        }
    }

    /// rex-addons refuses a `filename` over 255 bytes: a long Japanese name is cut by bytes, on
    /// a character, not to 250 characters (750 bytes).
    #[test]
    fn the_addon_search_filename_is_at_most_255_bytes() {
        let (origin, seen) = service(|_, _, _| (200, vec![], br#"{"candidates": []}"#.to_vec(), Duration::ZERO));
        let name: String = "進撃の巨人".repeat(60);
        let addon = AddonSource { url: format!("{origin}/subs"), auth: None };
        let _ = search_all(&search_for("en", &name, vec![addon]), None);
        let target = seen.lock().unwrap()[0].1.clone();
        let query = target.split_once('?').unwrap().1;
        let filename = query.split('&').find_map(|pair| pair.strip_prefix("filename=")).unwrap();
        let filename = crate::runtime::percent_decode(&filename.replace('+', " "));
        assert!(filename.len() <= 255 && name.starts_with(&filename) && filename.len() > 250, "{} bytes", filename.len());
    }

    /// Plex's provider's 400 (asking again does not change it) stays a refusal beside a source
    /// that found nothing, so the automatic job records it as one; a source's find still counts.
    #[test]
    fn a_provider_refusal_stays_one_beside_sources_that_found_nothing() {
        let (provider, _) = service(|_, _, _| (400, vec![], Vec::new(), Duration::ZERO));
        let (empty, _) = service(|_, _, _| (200, vec![], br#"{"candidates": []}"#.to_vec(), Duration::ZERO));
        let (finding, _) = service(|_, _, _| (200, vec![], br#"{"candidates": [{"id": "a", "lang": "en"}]}"#.to_vec(), Duration::ZERO));
        std::env::set_var("REX_PLEXTV_URL", &provider);
        let agent = Agent { token: "t".into(), machine: "m".into(), name: "rex".into(), version: "1".into() };
        let asked = |url: &str| {
            let mut search = search_for("en", "m.mkv", vec![AddonSource { url: format!("{url}/subs"), auth: None }]);
            search.agent = Some(agent.clone());
            search_all(&search, None)
        };
        let refused = asked(&empty);
        let found = asked(&finding);
        std::env::remove_var("REX_PLEXTV_URL");
        assert!(refused.is_none(), "the provider's refusal was lost: {refused:?}");
        assert_eq!(found.map(|found| found.len()), Some(1));
    }

    /// A WebVTT or MicroDVD file from a source (`X-Subtitle-Format`) is kept as SubRip, the format
    /// a real PMS's provider and uploads were measured with; neither is one a PMS takes.
    #[test]
    fn webvtt_and_microdvd_files_are_kept_as_subrip() {
        let (origin, _) = service(|_, target, _| if target.contains("vtt") {
            (200, vec![("X-Subtitle-Format", "vtt".into())], b"WEBVTT\n\n00:01.000 --> 00:02.000\nHello\n".to_vec(), Duration::ZERO)
        } else {
            (200, vec![("X-Subtitle-Format", "sub".into())], b"{1}{1}25\n{25}{50}Hello|there\n{75}{100}{y:i}World\n".to_vec(), Duration::ZERO)
        });
        let addon = AddonSource { url: format!("{origin}/subs"), auth: None };
        let fetch = |id: &str| {
            let candidate = Candidate { source: "addon".into(), locator: format!("{}/file/{id}?lang=en", addon.url), ..Candidate::default() };
            String::from_utf8(download(&candidate, None, &[addon.clone()]).unwrap()).unwrap()
        };
        assert_eq!(fetch("vtt"), "1\n00:00:01,000 --> 00:00:02,000\nHello\n\n");
        assert_eq!(fetch("mdvd"), "1\n00:00:01,000 --> 00:00:02,000\nHello\nthere\n\n2\n00:00:03,000 --> 00:00:04,000\nWorld\n\n");
    }

    #[test]
    fn a_search_the_provider_refused_is_not_run_again_the_next_day() {
        let jobs = Jobs::default();
        jobs.miss("empty".to_string(), false);
        jobs.miss("refused".to_string(), true);
        assert!(jobs.missed("empty") && jobs.missed("refused"));
        // A day later.
        for until in jobs.misses.lock().unwrap().values_mut().flatten() {
            *until = Instant::now();
        }
        assert!(!jobs.missed("empty"));
        assert!(jobs.missed("refused"));
        jobs.miss("another".to_string(), false);
        assert!(jobs.missed("refused"), "the day's expiry sweep keeps a refusal");
    }

    #[test]
    fn opensubtitles_hash_is_size_plus_head_and_tail_words() {
        // Two words of 1 and 2 in the head, one of 3 in the tail, on a 0x10000-byte file.
        let mut head = vec![0_u8; 65_536];
        head[0] = 1;
        head[8] = 2;
        let mut tail = vec![0_u8; 65_536];
        tail[65_528] = 3;
        assert_eq!(opensubtitles_hash(0x10000, &head, &tail), "0000000000010006");
        // Wrapping, as the reference's `& 0xFFFFFFFFFFFFFFFF` does.
        let ones = vec![0xFF_u8; 8];
        assert_eq!(opensubtitles_hash(2, &ones, &[]), "0000000000000001");
    }

    #[test]
    fn mojibake_from_the_provider_is_put_back() {
        // `♪ Love ♪` saved as UTF-8 after a read as Windows-1252: the bytes of `â™ª Love â™ª`.
        let raw = b"1\r\n00:00:01,000 --> 00:00:02,000\r\n\xC3\xA2\xE2\x84\xA2\xC2\xAA Love \xC3\xA2\xE2\x84\xA2\xC2\xAA\r\n";
        let (text, found) = decode_text(raw);
        assert_eq!(found, 2);
        assert!(text.contains("\u{266A} Love \u{266A}"), "{text}");
        // Portuguese the same way, and a real `Ã` before a letter kept.
        let (text, found) = decode_text("NÃ£o Ã© SÃO PAULO".as_bytes());
        assert_eq!((text.as_str(), found), ("Não é SÃO PAULO", 2));
        // Windows-1252 bytes are not UTF-8: read as Windows-1252, the BOM dropped.
        let (text, found) = decode_text(b"\xEF\xBB\xBFa\x93b\x94 \xE9");
        assert_eq!((text.as_str(), found), ("a\u{201C}b\u{201D} é", 0));
        let (text, _) = decode_text(b"Ol\xE1, voc\xEA");
        assert_eq!(text, "Olá, você");
        // Clean UTF-8 stays as it is.
        assert_eq!(decode_text("日本語 ♪ çà".as_bytes()).0, "日本語 ♪ çà");
    }

    #[test]
    fn cues_read_every_timing_form() {
        let srt = "1\n00:01:47,250 --> 00:01:50,500\nThis blade has a dark past.\n\n2\n00:01:51,05 --> 00:01:52,050\nx\n";
        assert_eq!(cues(srt), vec![(107.25, 110.5), (111.05, 112.05)]);
        let vtt = "WEBVTT\n\n01:02.500 --> 01:04.000 align:start\nx\n";
        assert_eq!(cues(vtt), vec![(62.5, 64.0)]);
        let ass = "[Events]\nFormat: Layer, Start, End, Style, Text\nDialogue: 0,0:00:01.50,0:00:03.00,Default,,0,0,0,,Hi\n";
        assert_eq!(cues(ass), vec![(1.5, 3.0)]);
    }

    #[test]
    fn retiming_scales_then_shifts_every_form() {
        let srt = "1\n00:01:40,000 --> 00:01:42,000\nx\n";
        // 2 s late: moved back.
        assert_eq!(retime(srt, 1.0, 2.0), "1\n00:01:38,000 --> 00:01:40,000\nx\n");
        // Timed for 25 fps on a 23.976 release: scaled by 25/23.976 first.
        let fixed = retime(srt, 25.0 / 23.976, 0.0);
        assert_eq!(cues(&fixed), vec![(104.271, 106.356)]);
        let vtt = "WEBVTT\n\n00:00:01.000 --> 00:00:03.000 line:0\nx\n";
        assert_eq!(retime(vtt, 1.0, 1.5), "WEBVTT\n\n00:00:00.000 --> 00:00:01.500 line:0\nx\n");
        let ass = "[Events]\nDialogue: 0,0:00:10.00,0:00:12.50,Default,,0,0,0,,Hi, there\n";
        assert_eq!(retime(ass, 1.0, -1.0), "[Events]\nDialogue: 0,0:00:11.00,0:00:13.50,Default,,0,0,0,,Hi, there\n");
    }

    #[test]
    fn explicit_adjustment_does_not_retime_without_a_confident_reference() {
        let original = "1\n00:01:40,000 --> 00:01:42,000\nKeep my timing\n";
        assert_eq!(adjusted_text(original, None), (original.to_string(), false));
        let silent = Reference { windows: vec![(60.0, vec![0; (WIN / FRAME) as usize]); 6], voice: false, track: None };
        assert_eq!(adjusted_text(original, Some(&silent)), (original.to_string(), false));
    }

    #[test]
    fn sync_capability_rejects_image_and_unaddressable_subtitles() {
        assert!(!crate::mediainfo::subtitle_sync_text(&json!({"streamType": 3, "codec": "pgs", "index": 2})));
        assert!(!crate::mediainfo::subtitle_sync_text(&json!({"streamType": 3, "codec": "srt"})));
        assert!(crate::mediainfo::subtitle_sync_text(&json!({"streamType": 3, "codec": "srt", "_content": "text"})));
        assert!(crate::mediainfo::subtitle_sync_text(&json!({"streamType": 3, "codec": "mov_text", "index": 2})));
    }

    #[test]
    fn text_reference_updates_preserve_audio_and_references_round_trip_without_derive() {
        let audio = Reference { windows: vec![(1.0, vec![0, 1, 0, 1])], voice: true, track: None };
        let text = Reference { windows: audio.windows.clone(), voice: false, track: Some(3) };
        let mut part = json!({});
        keep_reference(&mut part, "source-a", &audio);
        keep_reference(&mut part, "source-a", &text);
        let saved = saved_references(&part, Some("source-a"));
        assert_eq!(saved.len(), 2);
        assert!(saved.iter().any(|reference| reference.voice && reference.windows == audio.windows));
        assert_eq!(part["_subtitleSyncReference"]["audioAnalyzed"], true);
        assert!(saved_references(&part, Some("source-b")).is_empty());
        keep_reference(&mut part, "source-b", &text);
        assert!(!saved_references(&part, Some("source-b")).iter().any(|reference| reference.voice));
        assert!(Reference::from_value(&json!({"windows": [[1.0, [255]]], "voice": true, "track": null})).is_none());
    }

    #[test]
    fn subtitle_identity_uses_only_the_owning_media_content_version() {
        let row = json!({"_source": "first", "_sid": "one", "_hash": "primary-version",
            "Media": [{"id": 1}, {"id": 2, "_source": "other", "_sid": "two"}]});
        assert_eq!(subtitle_content_version(&row, &row["Media"][0]).as_deref(), Some("primary-version"));
        assert_eq!(subtitle_content_version(&row, &row["Media"][1]), None);
        let mut other = row["Media"][1].clone();
        other["_hash"] = json!("other-version");
        assert_eq!(subtitle_content_version(&row, &other).as_deref(), Some("other-version"));
        let mut part = PartInfo { content_version: Some("first".into()), ..PartInfo::default() };
        let before = source_fingerprint(&part);
        part.content_version = Some("second".into());
        assert_ne!(source_fingerprint(&part), before);
    }

    #[test]
    fn languages_map_to_the_provider_and_the_rows() {
        assert_eq!(provider_language("en"), "en");
        assert_eq!(provider_language("EN-us"), "en");
        assert_eq!(provider_language("pt-BR"), "pt-BR");
        assert_eq!(provider_language("pt-br"), "pt-BR");
        assert_eq!(provider_language("pt"), "pt");
        assert_eq!(row_language("en"), ("eng".to_string(), "English".to_string()));
        assert_eq!(row_language("pt-BR").0, "por");
    }

    /// The provider's recorded answer, made into rows the way the search and the apply make
    /// them, is the reference's search rows and its applied row, field for field and in order.
    #[test]
    fn rows_are_the_references() {
        let fixture: Value = serde_json::from_str(include_str!("../../../tests/fixtures/subtitles/plex_search_apply_s143.json")).unwrap();
        let provider: Value = serde_json::from_str(fixture["outbound"][0]["res_body"].as_str().unwrap()).unwrap();
        let expected = fixture["client"]["search"]["body"]["MediaContainer"]["Stream"].as_array().unwrap();
        let offered = provider["MediaContainer"]["Stream"].as_array().unwrap();
        assert_eq!(offered.len(), expected.len());
        let row = |candidate: &Candidate, id: i64, stored: Option<(bool, i64)>| {
            let mut fields = offer_fields(candidate, stored, &candidate.codec);
            fields.insert("id".to_string(), json!(id));
            fields.insert("key".to_string(), json!(format!("/library/streams/{id}")));
            crate::mediainfo::stream_titles(&mut fields, None, None);
            fields
        };
        for (offer, reference) in offered.iter().zip(expected) {
            let candidate = provider_candidate(offer, "en").unwrap();
            let built = row(&candidate, reference["id"].as_i64().unwrap(), None);
            assert_eq!(Value::Object(built.clone()), *reference);
            assert_eq!(built.keys().collect::<Vec<_>>(), reference.as_object().unwrap().keys().collect::<Vec<_>>());
        }
        let applied = &fixture["client"]["appliedStreams"][0];
        let built = row(&provider_candidate(&offered[0], "en").unwrap(), 394, Some((true, 1)));
        assert_eq!(Value::Object(built.clone()), *applied);
        assert_eq!(built.keys().collect::<Vec<_>>(), applied.as_object().unwrap().keys().collect::<Vec<_>>());
        // The account's stream reads as the language its settings name.
        assert_eq!(crate::mediainfo::stream_language(applied).as_deref(), Some("en"));
    }

    #[test]
    fn ranking_prefers_the_release() {
        let file = "Love.At.First.Sight.2023.1080p.NF.WEB-DL.DDP5.1.Atmos.x264-TFA.mkv";
        let candidate = |release: &str| Candidate { release: release.to_string(), ..Candidate::default() };
        let near = candidate("Love.at.First.Sight.2023.720p.NF.WEB-DL.DDP5.1.H.264-TFA");
        let far = candidate("Love.at.First.Sight.2023.BluRay.x264-OTHER");
        assert!(rank_score(file, &near, 0) > rank_score(file, &far, 0));
        assert!((rank_score(file, &near, 0) - rank_score(file, &near, 4) - 1.0).abs() < 1e-9);
        assert_eq!(group("Some.Release-GROUP[rarbg].srt").as_deref(), Some("group"));
    }

    // -- the measured corpus -----------------------------------------------------------

    struct Corpus {
        items: Vec<Value>,
    }

    fn corpus() -> Corpus {
        use std::io::Read as _;
        // The build's own path, else the tree the test runs in (Windows runs a cross-built binary).
        let built = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let crate_dir = if built.exists() { built } else { std::path::PathBuf::from(".") };
        let path = crate_dir.join("../tests/fixtures/subtitles/sync_corpus.json.gz");
        let mut text = String::new();
        flate2::read::GzDecoder::new(fs::File::open(path).expect("the corpus is checked in")).read_to_string(&mut text).expect("gzip");
        let document: Value = serde_json::from_str(&text).expect("json");
        Corpus { items: document["items"].as_array().cloned().unwrap_or_default() }
    }

    /// The fixture's energy masks: numpy `packbits`, most significant bit first.
    fn windows_of(item: &Value) -> Vec<(f64, Vec<u8>)> {
        item["windows"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|window| {
                let bytes = base64_decode_bytes(window["energy"].as_str().unwrap_or_default()).unwrap_or_default();
                let frames = window["frames"].as_u64().unwrap_or(0) as usize;
                let mask = (0..frames).map(|at| (bytes[at / 8] >> (7 - at % 8)) & 1).collect();
                (window["start"].as_f64().unwrap_or(0.0), mask)
            })
            .collect()
    }

    /// `cueEncoding`: flat centiseconds, each the difference from the one before.
    fn cues_of(candidate: &Value) -> Vec<(f64, f64)> {
        let mut time = 0_i64;
        let flat = candidate["cues"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|delta| {
                time += delta.as_i64().unwrap_or(0);
                time as f64 / 100.0
            })
            .collect::<Vec<_>>();
        flat.chunks_exact(2).map(|pair| (pair[0], pair[1])).collect()
    }

    fn candidate_of(row: &Value) -> Candidate {
        let text = |name: &str| row[name].as_str().unwrap_or_default().to_string();
        let file = text("file");
        Candidate {
            source: text("source"),
            release: text("release"),
            // analyze.py: Plex's flag, an addon's file name.
            hearing_impaired: row["hearingImpaired"].as_bool().unwrap_or(false) || file.contains("-HI") || file.contains(".HI."),
            file,
            ..Candidate::default()
        }
    }

    /// The corpus run through rex's own pick, on the fixture's energy masks and cue timings,
    /// against the Silero meter's verdicts (`truth`). A pick is right when its truth is in sync
    /// and rex left it as it was, or rex corrected it by the truth's ratio and an offset within
    /// 0.5 s of the truth's. Plex's pick is its provider's first result, as Plex Web lists it.
    #[test]
    fn rex_picks_in_sync_subtitles_far_more_often_than_plex() {
        let corpus = corpus();
        let mut tally: std::collections::BTreeMap<&str, [usize; 3]> = Default::default();
        let (mut both, mut agree, mut false_sync, mut measured_total, mut overall) = (0, 0, 0, 0, 0);
        for item in &corpus.items {
            let windows = windows_of(item);
            let file = item["file"].as_str().unwrap_or_default();
            for language in ["en", "pt-BR"] {
                // rex asks Plex's provider alone; the corpus's addon rows are the study's.
                let rows = item["candidates"].as_array().into_iter().flatten().filter(|row| row["lang"] == language && row["source"] == "plex").collect::<Vec<_>>();
                let truth = |row: &Value| row["truth"]["verdict"].as_str().unwrap_or("unknown").to_string();
                if !rows.iter().any(|row| truth(row) != "unknown") {
                    continue;
                }
                let candidates = rows.iter().map(|row| candidate_of(row)).collect::<Vec<_>>();
                let picked = pick(file, &candidates, MEASURED, |at| {
                    let reading = measure(&windows, &cues_of(rows[at]));
                    let expected = truth(rows[at]);
                    measured_total += 1;
                    overall += usize::from(reading.verdict.name() == expected);
                    if reading.verdict != Verdict::Unknown && expected != "unknown" {
                        both += 1;
                        agree += usize::from(reading.verdict.name() == expected);
                    }
                    false_sync += usize::from(reading.verdict == Verdict::InSync && matches!(expected.as_str(), "shift" | "fps" | "broken"));
                    Some((reading, rows[at]["mojibake"].as_u64().unwrap_or(0) as usize))
                });
                let entry = tally.entry(language).or_default();
                entry[0] += 1;
                let plex_first = rows.iter().find(|row| row["source"] == "plex");
                entry[1] += usize::from(plex_first.is_some_and(|row| truth(row) == "in_sync"));
                let right = match picked {
                    Some((at, None)) => truth(rows[at]) == "in_sync",
                    Some((at, Some(fix))) => {
                        let expected = &rows[at]["truth"];
                        matches!(truth(rows[at]).as_str(), "in_sync" | "shift" | "fps")
                            && expected["ratio"].as_str() == Some(fix.ratio)
                            && expected["offset"].as_f64().is_some_and(|offset| (offset - fix.offset).abs() <= 0.5)
                    }
                    None => false,
                };
                entry[2] += usize::from(right);
            }
        }
        for (language, [items, plex, rex]) in &tally {
            println!(
                "{language}: {items} releases with a readable candidate; Plex's first result in sync {plex} ({:.0}%), rex's pick right {rex} ({:.0}%)",
                100.0 * *plex as f64 / *items as f64,
                100.0 * *rex as f64 / *items as f64
            );
        }
        println!(
            "meter: {measured_total} candidates measured, {overall} verdicts as the truth's ({:.0}%); where both read one, {agree} of {both} agree ({:.0}%); {false_sync} called in sync that the truth calls shift/fps/broken",
            100.0 * overall as f64 / measured_total.max(1) as f64,
            100.0 * agree as f64 / both.max(1) as f64
        );
        assert_eq!(tally["en"][0], 76, "the 76 English releases with a readable candidate from Plex's provider");
        assert_eq!(tally["pt-BR"][0], 49, "the 49 Brazilian releases with one");
        assert_eq!((tally["en"][1], tally["pt-BR"][1]), (41, 22), "Plex's first result, as the README measured it");
        for (language, [items, plex, rex]) in &tally {
            // At least fifteen points better in each language.
            assert!(
                (*rex as f64 - *plex as f64) / *items as f64 >= 0.15,
                "{language}: rex {rex} against Plex {plex} of {items}"
            );
        }
        assert!(agree as f64 >= 0.9 * both as f64, "the meter port agrees with the truth where both read: {agree} of {both}");
        assert!(overall * 2 > measured_total, "the meter port's verdicts are the truth's for most candidates: {overall} of {measured_total}");
        assert!(false_sync <= 3, "{false_sync} candidates called in sync that are off");
    }

    #[test]
    fn a_sparse_track_is_no_reference() {
        // Lucky Strike 2026's forced English track (iT WEB-DL, read through a claimed rex,
        // 2026-10-20): twelve lines between 4:33 and 6:00 of a 103-minute film.
        let starts = window_starts(6_211_136);
        let forced = (0..12).map(|at| (273.9 + at as f64 * 7.5, 275.0 + at as f64 * 7.5)).collect::<Vec<_>>();
        assert!(!spans(&forced, &starts));
        let full = (0..1500).map(|at| (at as f64 * 4.0, at as f64 * 4.0 + 2.5)).collect::<Vec<_>>();
        assert!(spans(&full, &starts));
        // Three of six windows with three lines each is enough; two is not.
        let half = |windows: usize| starts.iter().take(windows).flat_map(|start| (0..3).map(move |at| (start + 10.0 * at as f64, start + 10.0 * at as f64 + 2.0))).collect::<Vec<_>>();
        assert!(spans(&half(3), &starts));
        assert!(!spans(&half(2), &starts));
    }

    /// The whole job against the live services for one release read through a claimed rex:
    /// Plex's provider searched, the top five downloaded and
    /// measured against the release (its embedded text tracks when `text_tracks` names any, else
    /// its audio through the FFmpeg on PATH). `REX_LIVE_TOKEN`/`REX_LIVE_MACHINE` are a claim's;
    /// `REX_LIVE_ITEM` is the release: `{url, size, file, duration, fps, codec, resolution,
    /// text_tracks, guid, year, imdb, hash}`, the url a Part's with its token.
    #[test]
    #[ignore]
    fn live_job_end_to_end() {
        let env = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name}"));
        let agent = Agent { token: env("REX_LIVE_TOKEN"), machine: env("REX_LIVE_MACHINE"), name: "rex".into(), version: "1.42.2.10156-f737b826c".into() };
        let item: Value = serde_json::from_str(&env("REX_LIVE_ITEM")).expect("REX_LIVE_ITEM");
        let field = |name: &str| item[name].as_str().unwrap_or_default().to_string();
        let part = PartInfo {
            id: "live".into(),
            url: field("url"),
            auth: None,
            size: item["size"].as_u64().unwrap_or_default(),
            file: field("file"),
            duration: item["duration"].as_i64().unwrap_or_default(),
            video_codec: field("codec"),
            resolution: field("resolution"),
            text_tracks: item["text_tracks"].as_array().into_iter().flatten().filter_map(Value::as_i64).collect(),
            hash: None,
            content_version: item.get("hash").and_then(Value::as_str).map(str::to_string),
            audio_index: None,
        };
        let hash = hash_of(&part);
        assert_eq!(hash.as_deref(), Some(field("hash").as_str()), "the hash the study read through rex");
        for language in ["en", "pt-BR"] {
            let search = Search {
                language: language.into(),
                agent: Some(agent.clone()),
                guid: Some(field("guid")),
                episode: false,
                year: field("year"),
                addon_sources: Vec::new(),
                external_ids: Vec::new(),
                numbering: None,
                part: part.clone(),
            };
            let found = search_all(&search, hash.as_deref()).unwrap_or_default();
            println!("{language}: {} from Plex's provider", found.len());
            assert!(!found.is_empty(), "the provider answers");
            {
                let label = if part.text_tracks.is_empty() { "audio" } else { "embedded track" };
                let windows = reference(&part, Some(Path::new("ffmpeg"))).expect("a reference");
                let mut texts = HashMap::new();
                let picked = pick(&part.file, &found, MEASURED, |at| {
                    let raw = download(&found[at], Some(&agent), &[])?;
                    let (text, garbled) = decode_text(&raw);
                    let reading = measure(&windows, &cues(&text));
                    println!("  {label}: {} [{}] {} ratio {} lag {:.2} z {} garbled {garbled} left {}", found[at].title, found[at].source, reading.verdict.name(), reading.ratio, reading.offset, reading.z, mojibake(&text));
                    texts.insert(at, text);
                    Some((reading, garbled))
                });
                let (at, fix) = picked.expect("a pick");
                println!("  {label} picks {} {:?}", found[at].title, fix);
                assert_eq!(mojibake(&texts[&at]), 0, "the kept text is clean UTF-8");
            }
        }
    }
}

const DIRECT_HEADER: &str = "[Script Info]\r\n; Script generated by FFmpeg/LavcLIBAVCODEC_VERSION\r\nScriptType: v4.00+\r\nPlayResX: 384\r\nPlayResY: 288\r\nScaledBorderAndShadow: yes\r\n\r\n[V4+ Styles]\r\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\r\nStyle: Default,Arial,16,&Hffffff,&Hffffff,&H0,&H0,0,0,0,0,100,100,0,0,1,1,0,2,10,10,10,0\r\n\r\n[Events]\r\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\n";

/// A direct-playing Web client still starts a separate subtitle conversion.
/// The decision belongs to this account and session. Select only this Part's
/// current external text track, never a caller-supplied path or stream id.
impl Runtime {
    pub(super) fn direct_subtitles(&self, query: &HashMap<String, String>, request: &Request) -> Response {
        let bad = || Response::error(400, "rex: bad request");
        if query.get("subtitles").map(String::as_str) != Some("sidecar") {
            return bad();
        }
        let Ok(key) = self.decision_target(query, request) else { return bad() };
        let session = self.playback_session(query, &request.headers);
        if !self.decided_sessions.contains(&(sessions::account_session_id(self.viewer.id, &session), key.clone())) {
            return bad();
        }
        let Some(row) = self.playback_row(&key, query, &request.headers).filter(|row| self.visible(row)) else { return bad() };
        let index = |name| query.get(name).map_or(Some(0), |value| value.parse::<usize>().ok());
        let Some(part) = index("mediaIndex").and_then(|i| row.get("Media")?.get(i))
            .and_then(|media| media.get("Part")?.get(index("partIndex")?)) else { return bad() };
        let streams = crate::catalog::part_streams(part);
        let Some(stream) = streams.iter().find(|stream| stream["streamType"] == 3 && stream.get("selected").is_some_and(truthy)
            && stream.get("userID").is_none_or(|user| string_value(user) == self.viewer.id.to_string()))
            else { return bad() };
        let Some(content) = stream.get("_content").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return bad() };
        if !matches!(stream["codec"].as_str(), Some("srt" | "ssa" | "ass" | "vtt")) { return bad() }
        let mut response = Response::bytes(200, "application/octet-stream");
        for (name, value) in [("Transfer-Encoding","chunked"), ("Accept-Ranges","none"), ("Cache-Control","no-cache")] {
            response.headers.push((name.into(), value.into()));
        }
        response.close = true;
        response.body = content.as_bytes().to_vec();
        response
    }
}

/// Convert the selected text outside the catalog lock. With copyts the clock
/// stays absolute even after seeking. See tests/fixtures/subtitles/plex_web_direct.json.
pub(super) fn direct_ass(input: &[u8]) -> Vec<u8> {
    let source = String::from_utf8_lossy(input);
    if source.trim_start_matches('\u{feff}').trim_start().starts_with("[Script Info]") {
        return input.to_vec();
    }
    let mut out = String::from(DIRECT_HEADER);
    let stamp = |time: f64| {
        let cs = (time * 100.0).round() as u64;
        format!("{}:{:02}:{:02}.{:02}", cs / 360000, cs / 6000 % 60, cs / 100 % 60, cs % 100)
    };
    for (start, end, text) in text_cues(&source) {
        let mut text = text.replace('\\', "\\\u{2060}").replace('{', "\\{").replace('}', "\\}").replace('\n', "\\N");
        for style in ["i","b","u","s"] {
            text = text.replace(&format!("<{style}>"), &format!("{{\\{style}1}}"))
                .replace(&format!("</{style}>"), &format!("{{\\{style}0}}"));
        }
        out.push_str(&format!("Dialogue: 0,{},{},Default,,0,0,0,,{}\r\n", stamp(start), stamp(end), text));
    }
    out.into_bytes()
}
