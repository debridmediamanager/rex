//! The universal video transcoder: `/video/:/transcode/universal/start.m3u8` and the HLS
//! session it opens, served by an FFmpeg child per session that reads the Part's bytes
//! straight from its source.
//!
//! On when rex finds an FFmpeg (`find_ffmpeg`: `REX_TRANSCODER`, jellyfin-ffmpeg's own
//! places, then PATH) -- jellyfin-ffmpeg is the one this was measured with: its full-GPU
//! VA-API pipeline and its own Intel driver. `REX_TRANSCODER=off`, as every suite sets, is
//! the encoder-less server the parity suites measure, and nothing here runs.
//!
//! The wire shapes are plexscratch 1.43.4's, recorded for Plex Web 4.160's exact request
//! (`tests/fixtures/transcode/`): the master playlist names `session/<session>/base/
//! index.m3u8`, the media playlist lists EVERY segment of the title up front with
//! `#EXTINF:<n>, nodesc` and `#EXT-X-ENDLIST`, segments are `%05d.ts` MPEG-TS, and
//! ping/stop are empty 200s that become 404s once the session is gone.
//!
//! What is ours rather than Plex's: segment lengths (4 s converted, 10 s remuxed, as
//! Plex remuxes), the encoder settings, the hardware ladder, and how a far seek is
//! served -- ffmpeg is restarted at the segment's time with timestamps counted from
//! there and the segmenter's `-initial_offset` putting them back on the title's clock.
//! Plex's own fork keeps absolute timestamps (`-copyts` + its `-segment_copyts`); on
//! upstream FFmpeg 8 that pair wrote ONE unreadable segment for a seeked remux
//! (measured on the test host, jellyfin-ffmpeg 8.1.3), where the offset cuts every
//! boundary.

use super::*;
use std::collections::{BTreeMap, HashSet};
use std::io::{BufRead, BufReader, Read, Seek};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// A converted segment's length. rex places a keyframe on every boundary, so it can be
/// short, and the first one is what a play start waits for: on the test host's iGPU a 2 s
/// segment is finished 1.3 s after FFmpeg starts, a 5 s one 2.4 s (measured, HEVC 1080p).
const TRANSCODE_SEGMENT: u32 = 2;
/// A remux cannot place keyframes, so its cut points are wherever the source's GOP
/// allows; Plex remuxes in 10 s segments for the same reason.
const COPY_SEGMENT: u32 = 10;
/// DASH's `SegmentTemplate duration` for a remux: the reference's 5 s. A remux cuts
/// only on the source's keyframes, so a segment shorter than its GOP would number
/// segments out of step with time; a conversion uses `TRANSCODE_SEGMENT`.
const DASH_COPY_SEGMENT: u32 = 5;
/// How far production may run ahead of the player before ffmpeg is paused
/// (`TranscoderThrottleBuffer`, whose default is 60 s), and where it resumes.
const THROTTLE_AHEAD: f64 = 90.0;
const RESUME_AHEAD: f64 = 45.0;
/// A session nobody has asked anything of for this long is killed.
const IDLE: Duration = Duration::from_secs(120);
/// A request this many segments beyond what has been produced is a seek, not a wait.
const SEEK_GAP: i64 = 4;
/// A live source's remux segment: a channel's HLS has short GOPs, and the first segment is
/// finished only when the second opens, so 10 s segments were a 10 s wait before a picture.
const LIVE_COPY_SEGMENT: u32 = 4;
/// How long a live source may send nothing before its run is started again from the live edge
/// (a Matroska stream ends instead): Digi Sport 4's HLS stopped and FFmpeg waited on it, so the
/// player's next segment waited 45 s and failed (rex-fun, 2026-10-27).
const LIVE_STALL: Duration = Duration::from_secs(20);
/// How much of a Matroska stream is held before its head goes out, or for how long
/// (`serve_stream`): FFmpeg fails on a header it cannot write within milliseconds of its first
/// bytes, and a slow start is not held longer than this.
const STREAM_HOLD: usize = 64 * 1024;
const STREAM_HOLD_TIME: Duration = Duration::from_secs(1);
/// How many live restarts in a row may produce nothing before the session fails.
const LIVE_RESTARTS: u32 = 4;
/// The segment a live DASH session's run starts at, and its players' first (`mpd`).
const LIVE_DASH_FIRST: i64 = 2;
/// How many finished segments a live media playlist lists behind the one being written.
const LIVE_WINDOW: i64 = 6;
/// Segments more than this far behind the player are deleted.
const KEEP_BEHIND: f64 = 120.0;
/// An embedded text subtitle is read one line at a time (`mkvsubs::Index::events`), always the
/// next unread line from where the player is, and a run converts only as far as its file knows
/// every line (`Cover`): past that it holds until the reader has moved on. Its first run waits
/// for the first minute. A dense anime track held 963 lines in its first 15 minutes, 290 s at
/// `SUBTITLE_RATE`, which converted ahead of the lines; and a seek past what was read finished
/// its run before the lines came, never to burn them (rex-fun, 2026-10-19).
const FIRST_SUBTITLES_MS: i64 = 60 * 1000;
/// How long the first run waits on that minute: a track dense from its start (an anime's opening
/// typesetting) is read for minutes at `SUBTITLE_RATE`, past a player's patience.
const FIRST_SUBTITLES_WAIT: Duration = Duration::from_secs(8);
/// A held run restarts once its reader knows this much more past the hold: little when the
/// player is waiting on it, more otherwise, since every restart costs the encoder's start.
const WAITING_ADVANCE_MS: i64 = 30 * 1000;
const AHEAD_ADVANCE_MS: i64 = 120 * 1000;
/// How long a waiting player is kept on a hold before the next `WAITING_ADVANCE_MS` of unread
/// lines are given up on. An opening song's karaoke and sign lines ran to ~12 a second of film:
/// read at `SUBTITLE_RATE` the player waited 51 s on one and its segment request timed out
/// (Laid-Back Camp on the zen rig, 2026-10-19). Those lines are lost for that run; dialogue
/// is read many times faster than it plays.
const HOLD_WAIT: Duration = Duration::from_secs(5);
/// Reads of one track: `SUBTITLE_BURST` at once, then `SUBTITLE_RATE` a second. Real-Debrid's
/// CDN resets the connection after a budget of reads of one link, which zurg answers with a
/// 500 and, after three, a 5-minute hold on the file: unpaced (~10 a second) the 219th read
/// failed, at 6 a second the 399th, at 4 a second 450 passed (zurg on fun, 2026-10-19). That
/// reads as a burst of ~130 refilled at ~4 a second; rex stays under both, on every source. The
/// budget is the file's, so it is shared by every session reading it: two sessions of one title
/// reading at once, each with its own burst, had the 2nd's 140th read reset, and FFmpeg's restarts
/// after it put the file in the hold (the test rig on zen, 2026-10-19). FFmpeg's own reads come
/// out of the same budget, hence the margin.
const SUBTITLE_BURST: f64 = 80.0;
const SUBTITLE_RATE: f64 = 3.0;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Accel {
    None,
    Vaapi(String),
    Cuda,
    /// Android's MediaCodec through the NDK (`h264_mediacodec -ndk_codec 1`), encode only: CPU
    /// frames go in as they are. A Pixel 6 encoded 1080p at 173 fps this way, and kept a forced
    /// keyframe exactly on every segment boundary (2026-11-09); its decoders are not used.
    MediaCodec,
}

impl Accel {
    fn name(&self) -> &'static str {
        match self {
            Accel::None => "none",
            Accel::Vaapi(_) => "vaapi",
            Accel::Cuda => "cuda",
            Accel::MediaCodec => "mediacodec",
        }
    }
}

/// What the probe found the device can do: decoders by `codec` / `codec10`, and whether
/// the H.264 encoder opened.
#[derive(Clone, Debug)]
pub(crate) struct Hardware {
    pub accel: Accel,
    pub decode: HashSet<String>,
    pub encode: bool,
    /// jellyfin-ffmpeg's Dolby Vision-aware CPU tone mapper. Upstream uses
    /// zscale/tonemap for HDR10/HLG; unsupported requested processing is refused.
    pub tonemapx: bool,
    /// The device tonemaps through OpenCL derived from VA-API (jellyfin-ffmpeg's
    /// `tonemap_opencl`, which applies a profile 5 RPU): HDR then stays on the GPU end to end.
    /// fun's J4105 converts 4K HDR10 and DV5 at 1.3-1.7x so, against 0.1-0.2x through the
    /// CPU's tonemapx (measured 2026-10-17).
    pub opencl_tonemap: bool,
    /// Ask the source for bounded ranges (`-request_size`). Windows only: jellyfin-ffmpeg
    /// 8.1.3's Windows build reads an abandoned open-ended range to its end, so a seek into
    /// a 74 MB file read 150 MB and took 78 s at 2 MB/s, against 2.2 MB on Linux, macOS and
    /// Gyan's Windows build (measured 2026-10-12). Bounded, it read 3.9 MB in 2 s.
    pub bounded_http: bool,
    /// A burned text subtitle is drawn on a transparent canvas at 10 frames a second and laid
    /// over the picture on the device (jellyfin-ffmpeg's `alphasrc` and the `subtitles` filter's
    /// `alpha`/`sub2video`, with `overlay_vaapi`), as Jellyfin does on Intel. Downloading every
    /// frame to draw on it and uploading it again ran a 4K HDR remux on fun's J4105 at 0.32x,
    /// against 1.94x without the subtitle; the overlay ran it at 1.53x (measured 2026-10-19).
    pub alpha_subtitles: bool,
    /// The HLS demuxer takes `-extension_picky 0`. FFmpeg 7.1+ refuses a whole playlist one of
    /// whose segments' format does not match its URL's extension: PenguPlay's proxied channels
    /// carry a WebVTT rendition at extensionless URLs, and jellyfin-ffmpeg 8.1.3 failed every run
    /// of them ("detected format webvtt ... mismatches allowed extensions", 2026-10-24).
    pub hls_lenient: bool,
    /// The HLS muxer takes `-hls_segment_options`, which fragmented-MP4 HLS needs for
    /// `frag_discont`: without it a run from 6 s wrote its first `tfdt` at 12 s with the offset
    /// and at 0 without (FFmpeg 4.4.2 lacks the option; 8.1.3 and 9.1 have it, 2026-12-22). Without
    /// it an `mp4` HLS target is answered in MPEG-TS, which Plezy follows with its own fallback.
    pub hls_fmp4: bool,
    /// FFmpeg takes `-readrate` (5.0 and later; 4.4 has only `-re`, the same pace) and
    /// `-readrate_initial_burst` (6.1 and later): a scheduled channel's tune makes its first
    /// segments at once rather than in real time from the first (`playout.rs`).
    pub readrate: bool,
    pub readrate_burst: bool,
    /// FFmpeg takes `MISSING_TIMESTAMPS`: `setts` with `NOPTS` (5.0) and `DURATION` (5.1), and
    /// `dts2pts` (6.0). One that lacks any (Ubuntu 22.04's 4.4) refuses the whole run.
    pub fills_timestamps: bool,
    pub filters: HashSet<String>,
    /// The GPU's own name, where its API tells it (NVENC's device list: `nvenc_gpu_name`).
    pub name: Option<String>,
}

impl Hardware {
    fn software() -> Self {
        Self { accel: Accel::None, decode: HashSet::new(), encode: false, tonemapx: false, opencl_tonemap: false, bounded_http: false, alpha_subtitles: false, hls_lenient: false, hls_fmp4: false, readrate: false, readrate_burst: false, fills_timestamps: false, filters: HashSet::new(), name: None }
    }

    /// `HardwareDevicePath`'s option for the device the probe found, listed after `:Auto` as the
    /// 1.42.2 reference lists its GPU (`:Auto|8086%3a1902%3a103c%3a8055@0000%3a00%3a02.0:Intel HD
    /// Graphics 510`, translations.json). Its id is a PCI address there; no NVIDIA or Windows PMS
    /// was measured, so rex's is the API's name as `REX_TRANSCODE_HW` takes it. A pick is kept and
    /// changes nothing: rex converts on what it found (card 614: "Auto" alone read as no GPU).
    pub fn device_option(&self) -> Option<String> {
        let name = match &self.accel {
            Accel::None => return None,
            Accel::Vaapi(device) => format!("VA-API ({device})"),
            Accel::Cuda => self.name.clone().unwrap_or_else(|| "NVIDIA NVENC".to_string()),
            Accel::MediaCodec => "Android MediaCodec".to_string(),
        };
        Some(format!("{}:{}", self.accel.name(), name.replace('|', " ")))
    }

    pub fn can_normalize_loudness(&self) -> bool { self.filters.contains("loudnorm") }
    pub fn can_boost_dialog(&self) -> bool { self.filters.contains("dialoguenhance") }
    pub fn supports_tone_mapping(&self) -> bool {
        self.tonemapx || ["zscale", "tonemap"].iter().all(|name| self.filters.contains(*name))
    }
}

#[derive(Clone, Debug)]
pub(crate) struct VideoPlan {
    pub index: i64,
    pub copy: bool,
    pub source_codec: String,
    pub bit_depth: i64,
    pub hdr: bool,
    pub width: i64,
    pub height: i64,
    pub bitrate: i64,
    pub frame_rate: f64,
    /// The source names a rate under 10 frames a second, which `frame_rate` may not say: it holds
    /// a usual one where the source's is out of range.
    pub slow: bool,
    /// The source's `profile` and `level`, for a copied stream's DASH `codecs`.
    pub source_profile: String,
    pub source_level: i64,
    /// The source is interlaced (`scanType`): a conversion deinterlaces it, as plexscratch's
    /// does with `yadif` (`interlaced_s1434.json`).
    pub interlaced: bool,
}

/// The client profiles whose browsers cannot decode field-coded (PAFF) H.264: Chrome 156 on macOS
/// and Windows and Edge 156 failed the real Eleven Sports 1 recording with PIPELINE_ERROR_DECODE,
/// where Firefox 153 and WebKit 26.4 played it (2026-10-27). Opera is Chromium too. A probe says
/// interlaced, not how, so every interlaced H.264 is converted for them.
const PAFF_BLIND_PROFILES: &[&str] = &["Chrome", "Microsoft Edge", "Opera"];

/// The deinterlacer a path runs on its device's frames, if it has one; `None` runs `yadif` on
/// CPU frames.
fn device_deinterlacer(path: Path, hardware: &Hardware) -> Option<&'static str> {
    match (&hardware.accel, path) {
        (Accel::Vaapi(_), Path::Full) => Some("deinterlace_vaapi"),
        (Accel::Cuda, Path::Full) => Some("yadif_cuda"),
        _ => None,
    }
}

#[derive(Clone, Debug)]
pub(crate) struct AudioPlan {
    pub index: i64,
    /// Which of the source's audio streams it is, counted from 0: a live source's map, since its
    /// stream indexes can move under a probe a day old.
    pub ordinal: i64,
    pub copy: bool,
    pub source_codec: String,
    pub codec: String,
    /// What a copied stream is converted to when the copy fails (`Session::force_next`).
    pub convert_to: String,
    pub channels: i64,
    pub bitrate: i64,
    pub sampling_rate: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Protocol {
    Hls,
    Dash,
    /// A download's one whole MP4 file, the profile's `static` target (offline downloads).
    File,
    /// One Matroska stream answered to `start` itself, chunked as FFmpeg writes it: Plex
    /// Desktop's and Plex HTPC's streaming target (`http_mkv_s1434.json`).
    Http,
}

impl Protocol {
    pub fn name(self) -> &'static str {
        match self {
            Protocol::Hls => "hls",
            Protocol::Dash => "dash",
            Protocol::File | Protocol::Http => "http",
        }
    }

    pub fn container(self) -> &'static str {
        match self {
            Protocol::Hls => "mpegts",
            Protocol::Dash | Protocol::File => "mp4",
            Protocol::Http => "mkv",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "hls" => Some(Protocol::Hls),
            "dash" => Some(Protocol::Dash),
            "static" => Some(Protocol::File),
            "http" => Some(Protocol::Http),
            _ => None,
        }
    }
}

/// One conversion, decided from the client's own request: what to copy, what to
/// convert to what, and where the bytes are.
#[derive(Clone, Debug)]
pub(crate) struct Plan {
    pub rating_key: String,
    /// The Part it converts: one of several on a Media of an episode in parts (`partIndex`).
    pub part_id: String,
    pub url: String,
    pub auth: Option<String>,
    pub duration_ms: i64,
    pub video: Option<VideoPlan>,
    pub audio: Option<AudioPlan>,
    /// The selected embedded image subtitle's ffprobe index, burned into the picture.
    pub subtitle: Option<i64>,
    /// HLS in Matroska segments behind an `EXT-X-MAP` header, for a target whose container is
    /// `mkv` (Plex for Android and iOS: `subtitles_s1422.json`), carrying `text_subtitle`.
    pub matroska: bool,
    /// HLS in fragmented-MP4 segments behind an `EXT-X-MAP` header (`ftyp`/`moov`), for a target
    /// whose container is `mp4` (Plezy's first: `plezy_fmp4_s1436.json`). Named `NNNNN.ts` and
    /// served as `video/MP2T` all the same, as the reference serves them.
    pub fmp4: bool,
    /// The selected embedded text subtitle's ffprobe index, copied into the Matroska segments.
    pub text_subtitle: Option<i64>,
    /// It is an MP4's timed text (`mov_text`), which Matroska cannot hold: converted to SRT.
    pub text_to_srt: bool,
    /// A selected subtitle uploaded to rex: copied into Matroska segments, burned otherwise.
    pub sidecar: Option<Sidecar>,
    /// A selected VobSub its source pushed beside the file: muxed into Matroska segments that
    /// list it, burned otherwise.
    pub vobsub: Option<VobSub>,
    /// A selected embedded text subtitle of a Matroska release, burned for a client that is
    /// not given Matroska: read out of the release before the run (`mkvsubs`).
    pub text_burn: Option<TextBurn>,
    /// A selected embedded SRT a client that asked `subtitles=auto` draws itself: converted to
    /// ASS beside the run (`subs-<run>.ass`) and streamed at `/video/:/transcode/universal/subtitles`,
    /// the reference's `segments-subs` (`tests/fixtures/transcode/web_soft_subtitles_s1436.json`).
    pub soft_subtitle: Option<i64>,
    pub incomplete_segments: bool,
    /// The client's `copyts=1`: a Matroska stream keeps the title's clock from its `offset`.
    pub copyts: bool,
    /// The session's segment length, kept when a forced conversion (`Session::plan_now`) would
    /// otherwise change it under the playlist the player already has.
    pub segment_length: Option<u32>,
    /// The live source has no audio now: a silent track of the plan's layout takes its place.
    pub silent_audio: bool,
    /// Ownership is internal; public conversion IDs remain opaque bearer handles.
    pub account: i64,
    /// The unmodified playback session (`X-Plex-Session-Identifier`).
    pub playback: String,
    pub protocol: Protocol,
    pub hardware_decode: bool,
    pub hardware_encode: bool,
    pub tone_mapping: Option<String>,
    pub boost_dialog: bool,
    pub normalize_loudness: bool,
    /// A channel played from the library (`playout.rs`): each run reads the clip its first
    /// segment airs in, converted to the plan's one picture and sound.
    pub playout: Option<Arc<super::playout::Playout>>,
}

/// A subtitle file uploaded to rex (`_content` on its Stream row), written beside the run's
/// segments as FFmpeg's second input.
#[derive(Clone, Debug)]
pub(crate) struct Sidecar {
    /// The Stream row's `id`, which the decision's row is matched by.
    pub id: String,
    pub format: String,
    pub content: String,
}

/// A source's VobSub sidecar: its `.idx` text, written beside the run's segments, and its `.sub`,
/// read from the source into the same folder before the first run (FFmpeg's vobsub demuxer opens
/// the `.sub` of its `.idx`'s name, through no option a remote read could carry the login on).
#[derive(Clone, Debug)]
pub(crate) struct VobSub {
    /// The Stream row's `id`, which the decision's row is matched by.
    pub id: String,
    pub idx: String,
    pub sub_url: String,
    /// Its listed language's ISO 639-2 code, which a real PMS tags the muxed track with.
    pub language: Option<String>,
    /// Muxed into the Matroska segments, else burned.
    pub copy: bool,
}

impl VobSub {
    /// Writes the pair beside the run's segments, the `.sub` read once a session.
    fn write(&self, dir: &std::path::Path, auth: Option<&str>) -> Result<(), String> {
        std::fs::write(dir.join("sidecar.idx"), &self.idx).map_err(|error| error.to_string())?;
        let sub = dir.join("sidecar.sub");
        if sub.exists() {
            return Ok(());
        }
        let mut headers = vec![("User-Agent", super::upstream::UPSTREAM_UA.to_string())];
        headers.extend(auth.map(|auth| ("Authorization", auth.to_string())));
        let mut response = super::upstream::open("GET", &self.sub_url, &headers, b"", Duration::from_secs(30))?;
        if !(200..300).contains(&response.status) {
            return Err(format!("the source answered {} for its .sub", response.status));
        }
        let body = response.read_body(super::subtitles::VOBSUB_SUB_CAP)?;
        let partial = dir.join("sidecar.sub.part");
        std::fs::write(&partial, body).and_then(|_| std::fs::rename(&partial, &sub)).map_err(|error| error.to_string())
    }
}

/// An embedded text subtitle to burn: its ffprobe index, and whether it is ASS/SSA.
#[derive(Clone, Debug)]
pub(crate) struct TextBurn {
    pub index: i64,
    pub ass: bool,
}

impl TextBurn {
    pub fn file_name(&self) -> &'static str {
        if self.ass { "embedded.ass" } else { "embedded.srt" }
    }
}

impl Sidecar {
    pub fn file_name(&self) -> String {
        format!("sidecar.{}", if self.format == "ssa" { "ass" } else { self.format.as_str() })
    }

    /// Whether this plan draws it into the picture rather than carrying it as a stream.
    fn burned(plan: &Plan) -> bool {
        plan.sidecar.is_some() && !plan.matroska
    }
}

/// Where a DASH chunk's media ends on the title's clock, from the `sidx` FFmpeg's MP4 muxer
/// writes ahead of its fragment (its earliest presentation time and duration), in the first bytes
/// of the chunk file.
fn chunk_end(head: &[u8]) -> Option<f64> {
    let int = |at: usize, len: usize| head.get(at..at + len).map(|bytes| bytes.iter().fold(0_u64, |value, byte| value << 8 | *byte as u64));
    let mut at = 0;
    loop {
        let size = int(at, 4)? as usize;
        if head.get(at + 4..at + 8)? == b"sidx" {
            let wide = int(at + 8, 1)? == 1;
            let scale = int(at + 16, 4)?;
            let time = int(at + 20, if wide { 8 } else { 4 })?;
            let refs = at + if wide { 36 } else { 28 };
            let duration = (0..int(refs + 2, 2)? as usize).map(|n| int(refs + 8 + 12 * n, 4)).sum::<Option<u64>>()?;
            return (scale > 0).then(|| (time + duration) as f64 / scale as f64);
        }
        if size < 8 {
            return None;
        }
        at += size;
    }
}

/// `2026-10-27T00:01:02Z`, a dynamic MPD's wall-clock times (UTC, whole seconds).
fn utc(seconds: f64) -> String {
    let seconds = seconds.max(0.0) as i64;
    let (days, rest) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    format!("{}T{:02}:{:02}:{:02}Z", super::edit::civil_from_days(days), rest / 3600, rest / 60 % 60, rest % 60)
}

/// `PT0H30M0.689941S`, as the reference writes a DASH duration.
fn dash_duration(milliseconds: i64) -> String {
    // Through a 32-bit float, as the reference's own `0.689941` for 1 800 690 ms shows.
    let seconds = (milliseconds.max(0) as f32 / 1000.0) as f64;
    let hours = (seconds / 3600.0).floor();
    let minutes = ((seconds - hours * 3600.0) / 60.0).floor();
    // Trailing zeros dropped: a 45 s track is plexav's `PT0H0M45S` (2026-10-31).
    let rest = format!("{:.6}", seconds - hours * 3600.0 - minutes * 60.0);
    let rest = if rest.contains('.') { rest.trim_end_matches('0').trim_end_matches('.') } else { rest.as_str() };
    format!("PT{}H{}M{rest}S", hours as i64, minutes as i64)
}

impl Plan {
    /// The image subtitle burned into the picture, as an FFmpeg stream: an embedded one, or a
    /// VobSub sidecar's first track (input 1), the one a real PMS burns and muxes whichever
    /// language it lists the `.idx` as (McBain's da of da, fi, no, sv: `vobsub_s1422.json`).
    fn burned_image(&self) -> Option<String> {
        self.subtitle.map(|index| format!("0:{index}")).or_else(|| self.vobsub.as_ref().filter(|vobsub| !vobsub.copy).map(|_| "1:0".to_string()))
    }

    pub(super) fn playback_summary(&self) -> Value {
        let burn = self.burned_image().is_some() || self.text_burn.is_some() || Sidecar::burned(self);
        let subs = if burn { "burn" } else if self.soft_subtitle.is_some() { "external" }
            else if self.text_to_srt { "convert to srt" }
            else if self.text_subtitle.is_some() || self.sidecar.is_some() || self.vobsub.is_some() { "mux" }
            else { "none in pipeline" };
        json!({
            "pipeline": if self.video.as_ref().is_some_and(|v| !v.copy) { "video transcode" }
                else if self.audio.as_ref().is_some_and(|a| !a.copy) { "audio conversion" }
                else { "remux" },
            "output": self.container(), "subtitles": subs,
            "videoIndex": self.video.as_ref().map(|v| v.index),
            "audioIndex": self.audio.as_ref().map(|a| a.index),
            "audioCopy": self.audio.as_ref().map(|a| a.copy)
        })
    }

    /// The output's container, as the decision and the session rows name it.
    pub fn container(&self) -> &'static str {
        if self.matroska {
            "mkv"
        } else if self.fmp4 {
            "mp4"
        } else if self.protocol == Protocol::Http {
            // Only a track's `container=mp3` target streams over http outside Matroska (Plezy's).
            "mp3"
        } else {
            self.protocol.container()
        }
    }

    /// The DASH representations in output order: the video's id 0, the audio's next.
    pub fn representations(&self) -> usize {
        self.video.is_some() as usize + self.audio.is_some() as usize
    }

    /// The video's `codecs`: H.264 High at the level its size and rate need, or the
    /// copied source's own profile and level.
    fn video_codecs(&self) -> String {
        let Some(video) = self.video.as_ref() else {
            return String::new();
        };
        if video.copy && video.source_codec == "hevc" {
            // ffprobe reports an HEVC level as the `codecs` string writes it (120 = 4.0).
            return format!("hvc1.{}.6.L{}.B0", if video.bit_depth > 8 { 2 } else { 1 }, video.source_level.max(30));
        }
        let (profile, level) = if video.copy {
            let profile = match video.source_profile.to_ascii_lowercase().as_str() {
                "baseline" | "constrained baseline" => "42",
                "main" => "4d",
                _ => "64",
            };
            (profile, video.source_level.clamp(10, 62))
        } else {
            let pixels = video.width * video.height;
            let fast = video.frame_rate > 31.0;
            let level = match () {
                _ if pixels > 2_228_224 => 51,
                _ if pixels > 921_600 && fast => 42,
                _ if pixels > 921_600 => 40,
                _ if fast => 32,
                _ => 31,
            };
            ("64", level)
        };
        format!("avc1.{profile}00{level:02x}")
    }

    fn audio_codecs(&self) -> &'static str {
        match self.audio.as_ref().map(|audio| audio.codec.as_str()) {
            Some("ac3") => "ac-3",
            Some("eac3") => "ec-3",
            Some("mp3") => "mp4a.40.34",
            Some("opus") => "opus",
            Some("flac") => "fLaC",
            _ => "mp4a.40.2",
        }
    }

    /// `start.mpd`, in the reference's own layout (`scratch_dash_copy.json`).
    pub fn mpd(&self, session: &str, started: f64) -> String {
        let length = self.segment_seconds();
        let duration = dash_duration(self.duration_ms);
        let template = format!(
            "\t\t\t<SegmentTemplate timescale=\"1\" duration=\"{length}\" initialization=\"session/{session}/$RepresentationID$/header\" media=\"session/{session}/$RepresentationID$/$Number$.m4s\" startNumber=\"0\">\n\t\t\t</SegmentTemplate>\n"
        );
        // A live source has no end: a static MPD said it was 0 s long, and players stopped after
        // the segment or two they had (Shaka 3.3.1, Plex Web's, and FFmpeg's DASH reader, rex-fun
        // 2026-10-27). A dynamic one starts its clock at the session's start; a segment asked for
        // before it is made waits for it (`segment`), so the player can start at segment 0.
        // ponytail: no measured PMS live DASH MPD (plexlab has no tuner); these are DASH-IF's live
        // attributes, checked against Shaka 3.3.1 (`probes/shaka_live_dash.py`).
        let (kind, timing, period) = if self.live() {
            (
                "dynamic",
                format!(
                    "\tavailabilityStartTime=\"{}\"\n\tpublishTime=\"{}\"\n\ttimeShiftBufferDepth=\"PT{}S\"\n\tsuggestedPresentationDelay=\"PT{}S\"\n",
                    // FFmpeg 8.1's DASH reader works these out unsigned (dashdec.c): its first
                    // segment is (now - start - delay) / duration, which wrapped to 858993457
                    // while negative, and its oldest is (now - start - depth) / duration, which
                    // wrapped to 4611686018427387891 under a 60 s depth for a session's first
                    // minute, so it took every segment for an old one and read the same one again,
                    // thousands of times a second (rex-fun, 2026-10-27). So the clock starts a
                    // window back and the depth is that window. Shaka 3.3.1 starts a segment
                    // and the max segment duration lower than FFmpeg's reader does: at
                    // `LIVE_DASH_FIRST`, where the run starts, with that many segments of margin
                    // above the window's oldest; FFmpeg's reader two segments on.
                    utc(started - f64::from(length) * (LIVE_DASH_FIRST + 4) as f64),
                    utc(now_seconds()),
                    length * (LIVE_DASH_FIRST as u32 + 4),
                    length * 2
                ),
                String::new(),
            )
        } else {
            ("static", format!("\tmediaPresentationDuration=\"{duration}\"\n"), format!(" duration=\"{duration}\""))
        };
        let mut out = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<MPD xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\"\n\txmlns=\"urn:mpeg:dash:schema:mpd:2011\"\n\txmlns:xlink=\"http://www.w3.org/1999/xlink\"\n\txsi:schemaLocation=\"urn:mpeg:dash:schema:mpd:2011 http://standards.iso.org/ittf/PubliclyAvailableStandards/MPEG-DASH_schema_files/DASH-MPD.xsd\"\n\tprofiles=\"urn:mpeg:dash:profile:isoff-live:2011\"\n\ttype=\"{kind}\"\n{timing}\tmaxSegmentDuration=\"PT{}S\"\n\tminBufferTime=\"PT{}S\">\n\t<Period start=\"PT0S\" id=\"0\"{period}>\n",
            // A live remux's segment is as long as its source's GOP allows, and players start
            // this far below the live edge: one segment, as close to FFmpeg's reader as it goes.
            if self.live() { length } else { length * 2 },
            // Ours, not the reference's 2x segment: Plex Web's Shaka player starts only
            // once max(minBufferTime, 2 s) is buffered, so PT10S held every start for
            // two 5 s segments (6.3 s to first frame on the test host, measured). A fitted
            // slot is longer than that and no reason to buffer more: at PT12S a seek into the
            // middle of a 12 s slot sat 4-8 s on 5.7 s of buffer until the next chunk closed
            // (Plex Web on the test rig, 2026-11-07); at PT5S it goes on from the chunk it has.
            length.min(DASH_COPY_SEGMENT)
        );
        let mut id = 0;
        if let Some(video) = self.video.as_ref() {
            out.push_str("\t\t<AdaptationSet segmentAlignment=\"true\">\n");
            out.push_str(&template);
            out.push_str(&format!(
                "\t\t\t<Representation id=\"{id}\" mimeType=\"video/mp4\" codecs=\"{}\" bandwidth=\"{}\" width=\"{}\" height=\"{}\">\n\t\t\t</Representation>\n\t\t</AdaptationSet>\n",
                self.video_codecs(),
                video.bitrate * 1000,
                video.width,
                video.height
            ));
            id += 1;
        }
        if let Some(audio) = self.audio.as_ref() {
            out.push_str("\t\t<AdaptationSet segmentAlignment=\"true\">\n");
            out.push_str(&template);
            out.push_str(&format!(
                "\t\t\t<Representation id=\"{id}\" mimeType=\"audio/mp4\" codecs=\"{}\" bandwidth=\"{}\" audioSamplingRate=\"{}\">\n\t\t\t\t<AudioChannelConfiguration schemeIdUri=\"urn:mpeg:dash:23003:3:audio_channel_configuration:2011\" value=\"{}\"/>\n\t\t\t</Representation>\n\t\t</AdaptationSet>\n",
                self.audio_codecs(),
                audio.bitrate * 1000,
                audio.sampling_rate,
                audio.channels
            ));
        }
        out.push_str("\t</Period>\n");
        // A live MPD's clock is rex's: a player whose own runs behind asks for a segment before the
        // session's first, which is never made. Windows Chrome 2.4 s behind the server played a
        // converted channel's 2 s segments not at all in Shaka 3.3.1, asking segment 1 of a session
        // starting at 2 (2026-12-15). Shaka and FFmpeg's DASH reader take the server's time from it.
        if self.live() {
            out.push_str(&format!("\t<UTCTiming schemeIdUri=\"urn:mpeg:dash:utc:direct:2014\" value=\"{}\"/>\n", utc(now_seconds())));
        }
        out.push_str("</MPD>\n");
        out
    }

    /// A source with no duration (a live channel's HLS): its conversion has no end, so its
    /// playlist grows as segments are made and a request past the newest waits instead of
    /// seeking (it cannot seek).
    pub fn live(&self) -> bool {
        self.duration_ms <= 0
    }

    pub fn segment_seconds(&self) -> u32 {
        if let Some(length) = self.segment_length {
            return length;
        }
        match (self.protocol, self.video.as_ref().is_none_or(|video| video.copy)) {
            (_, false) => TRANSCODE_SEGMENT,
            // A live DASH remux too: a 5 s cut waits for the keyframe after it, which a channel's
            // backlog of 2 s segments did not hold, and the first video chunk came 2.1 s after
            // start.mpd where audio's came at once (probes/shaka_live_dash.py, 2026-10-27).
            (_, true) if self.live() => LIVE_COPY_SEGMENT,
            (Protocol::Dash, true) => DASH_COPY_SEGMENT,
            (Protocol::Hls | Protocol::File | Protocol::Http, true) => COPY_SEGMENT,
        }
    }

    /// Fixed DASH slots must be at least as long as the source's largest keyframe gap.
    /// Otherwise two slots can collapse into one video chunk while audio keeps counting.
    fn fit_copy_segments(&mut self) -> Result<(), String> {
        if self.protocol != Protocol::Dash || self.live() { return Ok(()); }
        let Some(video) = self.video.as_ref().filter(|video| video.copy) else { return Ok(()) };
        let begun = Instant::now();
        let read = |offset, length| {
            let remaining = Duration::from_secs(5).checked_sub(begun.elapsed()).filter(|time| !time.is_zero()).ok_or("video index read budget exhausted")?;
            read_range_with_timeout(&self.url, self.auth.as_deref(), offset, length, remaining)
        };
        match super::mkvsubs::video_gap(&read, video.index, self.duration_ms) {
            Ok(gap) => self.fit_copy_gap(gap)?,
            // A source that ignores Range keeps the default slots, so a long keyframe gap still
            // converts the video there: said at INFO, since a debug line never reached anyone
            // (a `python3 -m http.server` source on the test rig, 2026-11-07). An MP4 or a file
            // with no index is the ordinary case and stays at debug.
            Err(error) if error.contains("answered 200 to a range") => info!("TRANSCODE video index unavailable: {error}; retaining default slots"),
            Err(error) => debug!("TRANSCODE video index unavailable: {error}; retaining default slots"),
        }
        debug!("TRANSCODE video index fitted in {:.3}s", begun.elapsed().as_secs_f64());
        Ok(())
    }

    /// A fitted slot above this keeps the default slots instead: the first segment waits for two
    /// slots of media, and a slot this long is an index that stops early (a cut-off Cues element, a
    /// video track much shorter than the container), not a keyframe gap a player could sit through.
    const FITTED_SLOT_CAP_MS: i64 = 120_000;

    fn fit_copy_gap(&mut self, gap_ms: i64) -> Result<(), String> {
        if gap_ms < 4500 { return Ok(()); }
        if gap_ms > Self::FITTED_SLOT_CAP_MS {
            info!("TRANSCODE video index: a {gap_ms} ms gap is past the {} s slot cap; retaining default slots", Self::FITTED_SLOT_CAP_MS / 1000);
            return Ok(());
        }
        let seconds = gap_ms.max(0).checked_add(1999).ok_or("rex: video gap overflow")? / 1000;
        self.segment_length = Some(u32::try_from(seconds.max(i64::from(DASH_COPY_SEGMENT))).map_err(|_| "rex: video gap overflow")?);
        Ok(())
    }

    pub fn segment_count(&self) -> i64 {
        if self.live() {
            return i64::MAX;
        }
        let length = self.segment_seconds() as i64 * 1000;
        ((self.duration_ms.max(1) + length - 1) / length).max(1)
    }

    /// The output's total bitrate in kbps, as the decision's `Media` reports it.
    pub fn bitrate(&self) -> i64 {
        self.video.as_ref().map_or(0, |video| video.bitrate)
            + self.audio.as_ref().map_or(0, |audio| audio.bitrate)
    }

    /// The master playlist (`start.m3u8`), byte for byte the reference's.
    pub fn master_playlist(&self, session: &str) -> String {
        let (width, height, rate) = self
            .video
            .as_ref()
            .map_or((0, 0, 0.0), |video| (video.width, video.height, video.frame_rate));
        let suffix = if self.incomplete_segments { "?X-Plex-Incomplete-Segments=1" } else { "" };
        // A track's names its bandwidth alone (plexav's music conversion, 2026-10-31).
        if self.video.is_none() {
            return format!("#EXTM3U\n#EXT-X-STREAM-INF:PROGRAM-ID=1,BANDWIDTH={}\nsession/{session}/base/index.m3u8{suffix}\n", self.bitrate() * 1000);
        }
        format!(
            "#EXTM3U\n#EXT-X-STREAM-INF:PROGRAM-ID=1,BANDWIDTH={},RESOLUTION={width}x{height},FRAME-RATE={rate:.6}\nsession/{session}/base/index.m3u8{suffix}\n",
            self.bitrate() * 1000
        )
    }

    /// The media playlist: every segment of the title, the last one the remainder.
    pub fn media_playlist(&self) -> String {
        let length = self.segment_seconds() as i64;
        let count = self.segment_count();
        // Matroska segments are headerless clusters; the header is its own URI.
        let map = if self.matroska || self.fmp4 { "#EXT-X-VERSION:7\n#EXT-X-MAP:URI=\"header\"\n" } else { "" };
        let mut out = format!(
            "#EXTM3U\n{map}#EXT-X-TARGETDURATION:{length}\n#EXT-X-ALLOW-CACHE:NO\n#EXT-X-MEDIA-SEQUENCE:0\n"
        );
        for index in 0..count {
            let remaining = (self.duration_ms - index * length * 1000).max(0);
            let seconds = if index + 1 == count {
                ((remaining + 999) / 1000).clamp(1, length)
            } else {
                length
            };
            out.push_str(&format!("#EXTINF:{seconds}, nodesc\n{index:05}.ts\n"));
        }
        out.push_str("#EXT-X-ENDLIST\n");
        out
    }

    /// A live session's media playlist: segments `first..=last` (the newest finished ones and
    /// the one being written, whose request waits for it), no `EXT-X-ENDLIST` until the source
    /// ended, so the player keeps reloading it as an HLS live stream.
    pub fn live_playlist(&self, first: i64, last: i64, ended: bool) -> String {
        let length = self.segment_seconds();
        let map = if self.matroska || self.fmp4 { "#EXT-X-VERSION:7\n#EXT-X-MAP:URI=\"header\"\n" } else { "" };
        let mut out = format!("#EXTM3U\n{map}#EXT-X-TARGETDURATION:{length}\n#EXT-X-ALLOW-CACHE:NO\n#EXT-X-MEDIA-SEQUENCE:{first}\n");
        for index in first..=last {
            out.push_str(&format!("#EXTINF:{length}, nodesc\n{index:05}.ts\n"));
        }
        if ended {
            out.push_str("#EXT-X-ENDLIST\n");
        }
        out
    }
}

/// HDR to SDR on the device: VA-API frames mapped into OpenCL, tonemapped there (a profile 5
/// RPU applied), and mapped back for the encoder -- Jellyfin's Intel pipeline.
const OPENCL_TONEMAP: &str = "hwmap=derive_device=opencl:mode=read,tonemap_opencl=format=nv12:p=bt709:t=bt709:m=bt709:tonemap=bt2390:peak=100:desat=0,hwmap=derive_device=vaapi:mode=write:reverse=1,format=vaapi";

/// The encoder ladder a session tries in order: the device for decode and encode, the
/// device for encode only, then the CPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Path {
    Full,
    EncodeOnly,
    DecodeOnly,
    Software,
}

/// A video Stream row that needs tonemapping: PQ or HLG, or any Dolby Vision layer --
/// profile 5 signals no transfer at all (`tests/fixtures/transcode/hdr_probes.json`).
pub(super) fn hdr_stream(stream: &Value) -> bool {
    let text = |name: &str| stream.get(name).and_then(Value::as_str).unwrap_or_default();
    // zurg before d730b399 pushed no color_transfer at all (go-ffprobe v2.2.0 had no field): 2,677
    // HDR10 rows on rex-fun read 10-bit bt2020nc with colorTrc null and converted grey (2026-10-17).
    let untagged_bt2020 = text("colorTrc").is_empty()
        && stream.get("bitDepth").and_then(Value::as_i64) == Some(10)
        && (text("colorSpace").starts_with("bt2020") || text("colorPrimaries") == "bt2020");
    matches!(text("colorTrc"), "smpte2084" | "arib-std-b67") || untagged_bt2020 || stream.get("DOVIPresent").is_some_and(truthy)
}

/// The decoder key the probe stores: `hevc10` for a 10-bit HEVC, `h264` for H.264.
fn decode_key(codec: &str, bit_depth: i64) -> String {
    let codec = match codec {
        "mpeg2video" | "mpeg2" => "mpeg2video",
        other => other,
    };
    if bit_depth > 8 {
        format!("{codec}10")
    } else {
        codec.to_string()
    }
}

/// The paths worth trying for this plan, best first.
pub(crate) fn ladder(plan: &Plan, hardware: &Hardware) -> Vec<Path> {
    let Some(video) = plan.video.as_ref().filter(|video| !video.copy) else {
        return vec![Path::Software];
    };
    let mut paths = Vec::new();
    // A scheduled channel reads a different file each run, which the plan's codec (its output's)
    // says nothing of: decoded on the CPU, so no run of a codec the device lacks falls down the
    // ladder and takes every later programme with it.
    if plan.playout.is_some() {
        if plan.hardware_encode && hardware.encode && hardware.accel != Accel::None {
            paths.push(Path::EncodeOnly);
        }
        paths.push(Path::Software);
        return paths;
    }
    if plan.hardware_decode && hardware.encode && hardware.accel != Accel::None {
        // HDR stays on the device only where the probe tonemapped a frame through OpenCL;
        // otherwise it is tonemapped on the CPU (`tonemapx`), since a wrong guess is a green
        // picture. Every algorithm the plan accepts runs there: on fun's J4105 all seven did
        // 0.92-1.19x against tonemapx's 0.07-0.17x, and hable, Plex's default, matched
        // tonemapx closest (findings, "OpenCL tonemapping for every algorithm").
        // A text subtitle is drawn on the scaled frame (downloaded, or on a device canvas).
        let tonemaps = !video.hdr || plan.tone_mapping.is_none()
            || (hardware.opencl_tonemap && matches!(hardware.accel, Accel::Vaapi(_)));
        // An interlaced picture stays on the device only where it has a deinterlacer there.
        let deinterlaces = !video.interlaced || !plan.hardware_encode
            || device_deinterlacer(Path::Full, hardware).is_some_and(|filter| hardware.filters.contains(filter));
        // A burned image subtitle stays on the device where it overlays with alpha there (the
        // probe's `alpha_subtitles`: VAAPI's `overlay_vaapi`); elsewhere the picture is decoded on
        // the CPU, where the bitmap is overlaid.
        let overlays = plan.burned_image().is_none() || (hardware.alpha_subtitles && matches!(hardware.accel, Accel::Vaapi(_)) && plan.hardware_encode);
        if (tonemaps || !plan.hardware_encode) && deinterlaces && overlays && hardware.decode.contains(&decode_key(&video.source_codec, video.bit_depth)) {
            paths.push(if plan.hardware_encode { Path::Full } else { Path::DecodeOnly });
        }
        if plan.hardware_encode { paths.push(Path::EncodeOnly); }
    }
    paths.push(Path::Software);
    paths
}

/// The FFmpeg encoder for a codec a client profile names. FFmpeg's own `opus` and `vorbis`
/// encoders are experimental and refused without `-strict -2`, and `pcm` names no encoder:
/// a target listing one of them first (Plex Desktop's `opus,vorbis,flac`) failed every
/// path of the ladder. The others are FFmpeg's names already (`mp3` is libmp3lame). The codec
/// is the client's word, so any other name is `None` and never reaches FFmpeg: Plezy's
/// undecoded `aac%2cac3%2ceac3%2cmp3` was "Unknown encoder" on every segment (rex#18).
fn audio_encoder(codec: &str) -> Option<&'static str> {
    Some(match codec {
        "opus" => "libopus",
        "vorbis" => "libvorbis",
        "pcm" => "pcm_s16le",
        "aac" => "aac",
        "ac3" => "ac3",
        "eac3" => "eac3",
        "mp3" => "mp3",
        "mp2" => "mp2",
        "flac" => "flac",
        "alac" => "alac",
        "wmav2" => "wmav2",
        _ => return None,
    })
}

/// The FFmpeg command line for one run of a session, starting at `start` (a segment).
pub(crate) fn ffmpeg_args(plan: &Plan, path: Path, hardware: &Hardware, start: i64, dir: &std::path::Path) -> Vec<String> {
    ffmpeg_run_args(plan, path, hardware, start, 0, dir)
}

/// `ffmpeg_args` for a session's run `run`, which names the run's own soft subtitle file.
pub(crate) fn ffmpeg_run_args(plan: &Plan, path: Path, hardware: &Hardware, start: i64, run: u64, dir: &std::path::Path) -> Vec<String> {
    let length = plan.segment_seconds() as i64;
    // A scheduled channel's run reads the clip its first segment airs in (`playout.rs`): the plan
    // as it is for that file -- its input, and its picture's HDR, scan and depth for the filters
    // -- converted to the plan's one output. Past the last clip the channel is a slate.
    // A Matroska stream's `start` is the client's offset in seconds, not a segment: its one run
    // starts on the session's first segment, the moment it was decided. It ends with its clip,
    // and the player asks `start` again, as it does when a live source's stream ends.
    // ponytail: that reconnect per programme is not measured on Plex Desktop or HTPC.
    let scheduled = plan.playout.as_ref().map(|playout| {
        let segment = if plan.protocol == Protocol::Http { playout.first_segment() } else { start };
        playout.run(segment, length, super::livetv::clock() as f64).unwrap_or(super::playout::Run {
            input: None, seek: 0.0, take: (length * 30) as f64, audio: false, hdr: false, interlaced: false, bit_depth: 8, burst: 0.0,
        })
    });
    let owned;
    let plan = match &scheduled {
        Some(scheduled) => {
            let mut copy = plan.clone();
            (copy.url, copy.auth) = scheduled.input.clone().unwrap_or_else(|| {
                (format!("color=c=black:s={}x{}:r={}", super::playout::WIDTH, super::playout::HEIGHT, super::playout::FRAME_RATE), None)
            });
            copy.silent_audio = copy.audio.is_some() && !(scheduled.audio && scheduled.input.is_some());
            if let Some(video) = copy.video.as_mut() {
                video.copy = false;
                video.hdr = scheduled.hdr;
                video.interlaced = scheduled.interlaced;
                video.bit_depth = scheduled.bit_depth;
            }
            if let Some(audio) = copy.audio.as_mut() {
                audio.copy = false;
            }
            owned = copy;
            &owned
        }
        None => plan,
    };
    // A Matroska stream starts where the client's `offset` (seconds) says, and its media is
    // FFmpeg's stdout, so it reports no progress there.
    let http = plan.protocol == Protocol::Http;
    let offset = if http { start } else { start * length };
    let mut args: Vec<String> = ["-hide_banner", "-nostdin", "-nostats", "-loglevel", "error", "-progress", "pipe:1"]
        .iter()
        .take(if http { 5 } else { 7 })
        .map(|arg| arg.to_string())
        .collect();
    let push = |args: &mut Vec<String>, items: &[&str]| args.extend(items.iter().map(|item| item.to_string()));
    let video = plan.video.as_ref();
    let converting = video.is_some_and(|video| !video.copy);
    let device = match (&hardware.accel, path) {
        (Accel::Vaapi(device), Path::Full | Path::EncodeOnly) => Some(device.clone()),
        _ => None,
    };
    let cuda = hardware.accel == Accel::Cuda && matches!(path, Path::Full | Path::EncodeOnly);
    let mediacodec = hardware.accel == Accel::MediaCodec && path == Path::EncodeOnly;
    if path == Path::DecodeOnly {
        match &hardware.accel {
            Accel::Vaapi(device) => push(&mut args, &["-init_hw_device", &format!("vaapi=va:{device}"), "-hwaccel", "vaapi", "-hwaccel_device", "va", "-hwaccel_output_format", "vaapi"]),
            Accel::Cuda => push(&mut args, &["-init_hw_device", "cuda=cu:0", "-hwaccel", "cuda", "-hwaccel_device", "cu", "-hwaccel_output_format", "cuda"]),
            Accel::MediaCodec | Accel::None => {}
        }
    }
    if converting {
        if let Some(device) = &device {
            push(&mut args, &["-init_hw_device", &format!("vaapi=va:{device}")]);
            if path == Path::Full && video.is_some_and(|video| video.hdr) && plan.tone_mapping.is_some() {
                push(&mut args, &["-init_hw_device", "opencl=ocl@va"]);
            }
            push(&mut args, &["-filter_hw_device", "va"]);
            if path == Path::Full {
                push(&mut args, &["-hwaccel", "vaapi", "-hwaccel_device", "va", "-hwaccel_output_format", "vaapi"]);
            }
        } else if cuda {
            push(&mut args, &["-init_hw_device", "cuda=cu:0", "-filter_hw_device", "cu"]);
            if path == Path::Full {
                push(&mut args, &["-hwaccel", "cuda", "-hwaccel_device", "cu", "-hwaccel_output_format", "cuda"]);
            }
        }
    }
    // A source's HLS is a `.m3u8` (the feed takes no other).
    let playlist = plan.url.split('?').next().is_some_and(|path| path.ends_with(".m3u8"));
    // The source is a remote Range-capable HTTP file: reconnect through a dropped read,
    // and keep the probe small -- the catalog already knows the streams, and every MB
    // probed is a MB waited for before the first segment.
    push(&mut args, &["-probesize", "4M", "-analyzeduration", "4M", "-fflags", "+genpts"]);
    if plan.url.starts_with("http://") || plan.url.starts_with("https://") {
        push(&mut args, &["-reconnect", "1", "-reconnect_on_network_error", "1", "-reconnect_delay_max", "4", "-rw_timeout", "15000000", "-protocol_whitelist", "http,https,tcp,tls,crypto"]);
        if hardware.bounded_http {
            push(&mut args, &["-initial_request_size", "1048576", "-request_size", "8388608"]);
        }
        if hardware.hls_lenient && playlist {
            push(&mut args, &["-extension_picky", "0"]);
        }
        if let Some(auth) = &plan.auth {
            push(&mut args, &["-headers", &format!("Authorization: {auth}\r\n")]);
        }
        push(&mut args, &["-user_agent", super::upstream::UPSTREAM_UA]);
    }
    if let Some(scheduled) = &scheduled {
        // Read at the clock's pace, or the run would make a programme's segments in a minute and
        // the playlist's live edge would run ahead of the guide; a tune's first few at once.
        push(&mut args, if hardware.readrate { &["-readrate", "1"] } else { &["-re"] });
        if hardware.readrate_burst && scheduled.burst > 0.0 {
            push(&mut args, &["-readrate_initial_burst", &format!("{:.3}", scheduled.burst)]);
        }
        if scheduled.input.is_none() {
            push(&mut args, &["-f", "lavfi"]);
        } else if scheduled.seek > 0.05 {
            push(&mut args, &["-ss", &format!("{:.3}", scheduled.seek)]);
        }
    }
    // A live source has no clock to seek on: a restart (after a dropped read) reads from its
    // live edge, and `-initial_offset` keeps the segments counting on.
    if offset > 0 && !plan.live() {
        push(&mut args, &["-ss", &offset.to_string()]);
        if !converting {
            push(&mut args, &["-noaccurate_seek"]);
        }
    }
    push(&mut args, &["-i", &plan.url]);
    let sidecar_file = plan.sidecar.as_ref().map(|sidecar| dir.join(sidecar.file_name()).to_string_lossy().into_owned());
    if let (Some(file), false) = (&sidecar_file, Sidecar::burned(plan)) {
        // Its own seek, so its events land on the run's clock as the source's packets do.
        if offset > 0 {
            push(&mut args, &["-ss", &offset.to_string()]);
        }
        push(&mut args, &["-i", file]);
    }
    if plan.vobsub.is_some() {
        if offset > 0 {
            push(&mut args, &["-ss", &offset.to_string()]);
        }
        push(&mut args, &["-f", "vobsub", "-i", &dir.join("sidecar.idx").to_string_lossy()]);
    }
    // Silence where a live source's audio is missing now (`Session::silenced`), in the layout the
    // plan promised, encoded as its audio is.
    let silence_input = plan.audio.as_ref().filter(|_| plan.silent_audio).map(|audio| {
        let layout = match audio.channels { 1 => "mono", 6 => "5.1", _ => "stereo" };
        push(&mut args, &["-f", "lavfi", "-i", &format!("anullsrc=channel_layout={layout}:sample_rate={}", audio.sampling_rate)]);
        if sidecar_file.is_some() && !Sidecar::burned(plan) || plan.vobsub.is_some() { 2 } else { 1 }
    });
    // The text drawn into the picture: an upload, or an embedded track once it has been read.
    let text_file = sidecar_file
        .clone()
        .filter(|_| Sidecar::burned(plan))
        .or_else(|| {
            let file = dir.join(plan.text_burn.as_ref()?.file_name());
            file.exists().then(|| file.to_string_lossy().into_owned())
        })
        .map(|file| filter_path(&file));
    // libass draws by the frame's time, which a seek restarts at 0: shift it to the title's clock.
    let shifted = |subtitles: String| {
        if offset > 0 {
            format!("setpts=PTS+{offset}/TB,{subtitles},setpts=PTS-{offset}/TB")
        } else {
            subtitles
        }
    };
    let burn_file = text_file.as_ref().map(|file| shifted(format!("subtitles=f='{file}'")));
    let canvas = text_file.as_ref().zip(video).filter(|_| path == Path::Full && device.is_some() && hardware.alpha_subtitles && converting).map(|(file, video)| {
        format!(
            "alphasrc=s={}x{}:r=10:start=0,format=yuva420p,{},hwupload",
            video.width,
            video.height,
            shifted(format!("subtitles=f='{file}':alpha=1:sub2video=1"))
        )
    });
    // On the device the text is drawn on the scaled frame: downloaded, drawn, uploaded.
    let drawn = |chain: String, upload: &str| match burn_file.as_ref().filter(|_| canvas.is_none()) {
        Some(subtitles) => format!("{chain},hwdownload,format=nv12,{subtitles},format=nv12,{upload}"),
        None => chain,
    };
    // A row without ffprobe's stream `index` maps the first stream of the kind.
    // A live source's streams are mapped by kind: its indexes can move under a probe a day old
    // (Movistar Deportes' stream 0 turned audio, and its "video" took an audio filter; rex-fun
    // 2026-10-27).
    let video_input = video.map(|video| if video.index >= 0 && !plan.live() { format!("0:{}", video.index) } else { "0:v:0".to_string() });
    let burn = plan.burned_image().filter(|_| converting);
    if let (Some(input), None, None) = (&video_input, &burn, &canvas) {
        push(&mut args, &["-map", input]);
    }
    // The media playlist lists every segment up to the Part's duration (`media_playlist`), the
    // container's, and a converted run ends where its video does. FraMeSToR's Monk S01E01 stops
    // its picture 1.6 s before its container's 2544.128 s: the run made segments to 1271 of 1273,
    // the 1272 the player asked for was a seek past the last frame that made nothing, and Plex Web
    // sat buffering at 42:22 and never reached the next Part (rex-fun, 2026-11-01). Any converted
    // file so made stalls there. The last frame is held to the duration and the run stops on it.
    let tail = (converting && !plan.live() && matches!(plan.protocol, Protocol::Hls | Protocol::Dash))
        .then(|| plan.duration_ms as f64 / 1000.0 - offset as f64)
        .filter(|seconds| *seconds > 0.0)
        // A scheduled run is held on its last frame to the segment boundary it ends on.
        .or(scheduled.as_ref().map(|scheduled| scheduled.take));
    let video_filter = video.filter(|video| !video.copy).map(|video| {
        let (w, h) = (video.width, video.height);
        // Deinterlaced first, on the frames' own side (`device_deinterlacer`; `ladder` keeps a path
        // only where it has one), one frame out per frame in, as plexscratch's `yadif` does.
        let on_device = device_deinterlacer(path, hardware).filter(|_| video.interlaced).map_or(String::new(), |filter| format!("{filter},"));
        match path {
            Path::Full if device.is_some() && video.hdr && plan.tone_mapping.is_some() => drawn(format!("{on_device}scale_vaapi=w={w}:h={h}:format=p010,{}", OPENCL_TONEMAP.replace("tonemap=bt2390", &format!("tonemap={}", plan.tone_mapping.as_deref().unwrap()))), "hwupload"),
            Path::Full if device.is_some() => drawn(format!("{on_device}scale_vaapi=w={w}:h={h}:format=nv12"), "hwupload"),
            Path::Full if cuda => drawn(format!("{on_device}scale_cuda=w={w}:h={h}:format=nv12"), "hwupload_cuda"),
            _ => {
                let mut chain = Vec::new();
                if path == Path::DecodeOnly {
                    chain.push(format!("hwdownload,format={}", if video.bit_depth > 8 { "p010le" } else { "nv12" }));
                }
                if video.interlaced {
                    chain.push("yadif".to_string());
                }
                if let Some(subtitles) = &burn_file {
                    chain.push(subtitles.clone());
                }
                if let Some(algorithm) = plan.tone_mapping.as_deref().filter(|_| video.hdr) {
                    if hardware.tonemapx {
                        chain.push(format!("tonemapx=tonemap={algorithm}:desat=0:peak=100:t=bt709:m=bt709:p=bt709:format=yuv420p"));
                    } else {
                        chain.push(format!("zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,tonemap=tonemap={algorithm}:desat=0:peak=100,zscale=t=bt709:m=bt709:r=tv,format=yuv420p"));
                    }
                }
                // A scheduled run's every file is fitted into the one picture, its own shape kept
                // and the rest black, at the one frame rate: the stream a player holds is the same
                // from one programme to the next.
                // Its first frame at 0, so `-t` ends it on the boundary: a seek into a 24 fps file
                // left the first at 0.043 s, and its last frame then overlapped the next run's first.
                if plan.playout.is_some() {
                    chain.push(format!("setpts=PTS-STARTPTS,scale={w}:{h}:force_original_aspect_ratio=decrease:flags=bicubic,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1,fps={}", super::playout::FRAME_RATE));
                }
                if device.is_some() {
                    chain.push("format=nv12".to_string());
                    chain.push("hwupload".to_string());
                    chain.push(format!("scale_vaapi=w={w}:h={h}:format=nv12"));
                } else if cuda {
                    chain.push("format=nv12".to_string());
                    chain.push("hwupload_cuda".to_string());
                    chain.push(format!("scale_cuda=w={w}:h={h}:format=nv12"));
                } else {
                    if plan.playout.is_none() {
                        chain.push(format!("scale={w}:{h}:flags=bicubic"));
                    }
                    chain.push("format=yuv420p".to_string());
                }
                chain.join(",")
            }
        }
    }).map(|filter| match tail {
        Some(seconds) => format!("{filter},tpad=stop_mode=clone:stop_duration={seconds:.3}"),
        None => filter,
    });
    if let (Some(input), Some(subtitle), Some(filter)) = (&video_input, &burn, &video_filter) {
        let graph = match video.filter(|_| path == Path::Full && device.is_some() && hardware.alpha_subtitles) {
            // The picture stays on the device; the bitmap is scaled to it on the CPU, where it
            // changes only per line, and laid over it there (`overlay_vaapi`). Overlaid on CPU
            // frames, a 4K HDR title's software decode and CPU tonemap ran at 0.25x on fun's J4105
            // where the device path runs at 1x (rex-fun, 2026-10-27: 10 s ready at 42.0 s, 10.6 s
            // without the subtitle).
            Some(video) => format!(
                "[{input}]{filter}[main];[{subtitle}]scale={}:{},format=yuva420p,hwupload[sub];[main][sub]overlay_vaapi=eof_action=pass[v]",
                video.width, video.height
            ),
            // The subtitle is drawn at the source's size, before the scale and any upload;
            // FFmpeg turns the bitmap stream into frames for `overlay` itself.
            None => format!("[{input}][{subtitle}]overlay=eof_action=pass,{filter}[v]"),
        };
        push(&mut args, &["-filter_complex", &graph, "-map", "[v]"]);
    }
    if let (Some(input), Some(canvas), Some(filter)) = (&video_input, &canvas, &video_filter) {
        let graph = format!("[{input}]{filter}[main];{canvas}[sub];[main][sub]overlay_vaapi=eof_action=pass:repeatlast=0[v]");
        push(&mut args, &["-filter_complex", &graph, "-map", "[v]"]);
    }
    if let Some(audio) = plan.audio.as_ref() {
        let map = match silence_input {
            Some(input) => format!("{input}:a:0"),
            None if audio.index >= 0 && !plan.live() => format!("0:{}", audio.index),
            None => format!("0:a:{}", audio.ordinal),
        };
        push(&mut args, &["-map", &map]);
    }
    let muxed_vobsub = plan.vobsub.as_ref().filter(|vobsub| vobsub.copy && plan.matroska);
    let text = plan.text_subtitle.filter(|_| plan.matroska).map(|index| format!("0:{index}"))
        .or_else(|| plan.sidecar.as_ref().filter(|_| plan.matroska).map(|_| "1:0".to_string()))
        .or_else(|| muxed_vobsub.map(|_| "1:0".to_string()));
    if let Some(input) = &text {
        push(&mut args, &["-map", input, "-c:s", if plan.text_to_srt && plan.text_subtitle.is_some() { "srt" } else { "copy" }]);
    }
    // Tagged as the language it is listed as, as the reference tags it (McBain's `swe`).
    if let Some(language) = muxed_vobsub.and_then(|vobsub| vobsub.language.as_deref()) {
        push(&mut args, &["-metadata:s:s:0", &format!("language={language}")]);
    }
    match video {
        Some(video) if video.copy => {
            push(&mut args, &["-c:v", "copy"]);
            // A YouTube HLS source (MPEG-TS) delivers the first P-frame after each keyframe with
            // no pts and no dts. A copied packet keeps that, and Matroska refuses it: "Can't write
            // packet with unknown timestamp", reported on whichever stream was being interleaved
            // (the re-encoded audio), ended every Chromecast cast ~9 s in (rex-fun, 2026-11-08;
            // items 151159, 151160, 151163). Only a packet without a time is given one, and only a
            // source's playlist is read so: a file goes past the filters.
            // Nor a `slow` one: the 64 frames read ahead are two seconds of a channel, half a minute of a slide show.
            if http && plan.matroska && playlist && video.source_codec == "h264" && !video.slow && hardware.fills_timestamps {
                push(&mut args, &["-bsf:v", MISSING_TIMESTAMPS]);
            }
        }
        Some(video) => {
            if burn.is_none() && canvas.is_none() {
                push(&mut args, &["-vf", video_filter.as_deref().unwrap_or_default()]);
            }
            let rate = format!("{}k", video.bitrate);
            let buffer = format!("{}k", video.bitrate * 2);
            let gop = ((video.frame_rate.max(1.0)) * length as f64).round() as i64;
            if device.is_some() && path != Path::Software {
                push(&mut args, &["-c:v", "h264_vaapi", "-rc_mode", "VBR", "-b:v", &rate, "-maxrate", &rate, "-bufsize", &buffer, "-profile:v", "high"]);
            } else if mediacodec {
                // No maxrate or bufsize: the encoder takes a mode and a rate and nothing else.
                push(&mut args, &["-c:v", "h264_mediacodec", "-ndk_codec", "1", "-bitrate_mode", "vbr", "-b:v", &rate, "-profile:v", "high"]);
            } else if cuda && path != Path::Software {
                push(&mut args, &["-c:v", "h264_nvenc", "-preset", "p4", "-tune", "ll", "-rc", "vbr", "-b:v", &rate, "-maxrate", &rate, "-bufsize", &buffer, "-profile:v", "high"]);
            } else {
                push(&mut args, &["-c:v", "libx264", "-preset", "veryfast", "-crf", "23", "-maxrate", &rate, "-bufsize", &buffer, "-profile:v", "high", "-sc_threshold", "0"]);
            }
            // A keyframe opens every segment; `t` counts from the run's own start.
            push(&mut args, &["-g", &gop.to_string(), "-force_key_frames", &format!("expr:gte(t,n_forced*{length})")]);
            // A scheduled channel's runs meet on segment boundaries. B-frames delay a run's first
            // picture by their reorder depth where it starts at 0 (the session's first run, with no
            // `-initial_offset` to absorb it): its last frame then ran 43 ms into the next run's
            // first (x264, 2026-12-15). Without them every run starts on its boundary.
            if plan.playout.is_some() {
                push(&mut args, &["-bf", "0"]);
            }
        }
        None => {}
    }
    if let Some(audio) = plan.audio.as_ref() {
        if audio.copy {
            push(&mut args, &["-c:a", "copy"]);
        } else {
            push(&mut args, &[
                // ponytail: `transcode_plan` refuses converting to a codec with no encoder; only a copy
                // `plan_now` demoted can still name its list's head (dca), and aac stands in for it.
                "-c:a", audio_encoder(&audio.codec).unwrap_or("aac"), "-ac", &audio.channels.to_string(), "-b:a", &format!("{}k", audio.bitrate),
                "-ar", &audio.sampling_rate.to_string(),
                "-af", &if plan.playout.is_some() { format!("asetpts=PTS-STARTPTS,{},apad", audio_filter(plan)) } else { audio_filter(plan) },
            ]);
        }
    }
    // A converted run's seek decodes from the keyframe before it and drops frames up to it,
    // but a copied audio stream keeps every packet from that keyframe: with x265's ~10 s GOP
    // a restart at 26 s started its AC3 5.3 s early on the title's clock (measured, FFmpeg 8).
    // An output `-ss 0` drops the copied packets before the seek too.
    if converting && offset > 0 && (plan.audio.as_ref().is_some_and(|audio| audio.copy) || text.is_some()) {
        push(&mut args, &["-ss", "0"]);
    }
    if text.is_none() {
        push(&mut args, &["-sn"]);
    }
    // A copy keeps its input's codec tag, and MPEG-TS's (0x1b h264, 0x0f aac: YouTube's HLS)
    // is no MP4 tag: FFmpeg refused every DASH run with "Tag [27][0][0][0] incompatible"
    // (rex-fun, 2026-10-22). These are the MP4 muxer's own defaults, so other inputs are unchanged.
    if matches!(plan.protocol, Protocol::Dash | Protocol::File) {
        if video.is_some_and(|video| video.copy && video.source_codec == "h264") {
            push(&mut args, &["-tag:v", "avc1"]);
        }
        if plan.audio.as_ref().is_some_and(|audio| audio.copy && audio.source_codec == "aac") {
            push(&mut args, &["-tag:a", "mp4a"]);
        }
    }
    // A remux's pre-roll from the keyframe before the seek keeps its negative time, so
    // with the offset every packet lands on its true time on the title's clock.
    push(&mut args, &["-dn", "-map_metadata", "-1", "-map_chapters", "-1", "-avoid_negative_ts", "disabled"]);
    if let Some(seconds) = tail {
        push(&mut args, &["-t", &format!("{seconds:.3}")]);
    }
    if http {
        // Measured on plexlab (`http_mkv_s1434.json`): `copyts=1` with `offset=4` starts the
        // stream at 4.0 s, the title's clock; `copyts=0` (Plex Desktop's for live TV) at 0.
        if plan.copyts && offset > 0 {
            push(&mut args, &["-output_ts_offset", &offset.to_string()]);
        }
        push(&mut args, &["-f", if plan.matroska { "matroska" } else { "mp3" }, "pipe:1"]);
        return args;
    }
    if plan.protocol == Protocol::File {
        push(&mut args, &["-movflags", "+faststart", "-f", "mp4", "-y", &dir.join("media.mp4").to_string_lossy()]);
        return args;
    }
    if plan.protocol == Protocol::Dash {
        // One fragmented MP4 per representation, `init-<rep>.m4s` and `chunk-<rep>-<n>.m4s`
        // numbered from 1 in the run's own directory. The MP4 muxer rebases every
        // fragment to zero unless told the fragments are discontinuous; with
        // `frag_discont` and the offset, `tfdt` is the title's clock (measured on the
        // 1.42.2 reference: a run from 600 s writes tfdt 14 400 000 at timescale 24 000).
        if offset > 0 {
            push(&mut args, &["-output_ts_offset", &offset.to_string()]);
        }
        // AAC's priming (and a copied stream's B-frame dts) starts a title below zero, and
        // `frag_discont` writes that as a wrapped 64-bit `tfdt` (measured: 4.2e14 s on the
        // first audio fragment). Shift a run that would go negative up to zero instead.
        let position = args.iter().rposition(|arg| arg == "-avoid_negative_ts").map(|at| at + 1);
        if let Some(position) = position {
            args[position] = "make_non_negative".to_string();
        }
        let sets = match (plan.video.is_some(), plan.audio.is_some()) {
            (true, true) => "id=0,streams=v id=1,streams=a",
            (true, false) => "id=0,streams=v",
            _ => "id=0,streams=a",
        };
        // FFmpeg's DASH muxer finds the manifest's folder by its last '/', so with a
        // Windows path it wrote every segment into the working directory instead and each
        // segment request failed (measured with FFmpeg 9.0.2 on Windows 11). Windows takes
        // '/' as a separator, so hand it one.
        let manifest = dir.join(format!("r{start}")).join("manifest.mpd").to_string_lossy().into_owned();
        let manifest = if cfg!(windows) { manifest.replace('\\', "/") } else { manifest };
        push(&mut args, &[
            "-f", "dash", "-format_options", "movflags=+frag_discont", "-seg_duration", &length.to_string(),
            // No timeline: with one FFmpeg 8.1 cuts each segment its length after the last cut, not
            // on the template's slots, so plain.ts's 2 s keyframes made 6 s chunks and its remux was
            // converted at its fifth (`chunk_end` reads where a chunk really ends).
            "-use_template", "1", "-use_timeline", "0", "-single_file", "0", "-window_size", "0",
            "-remove_at_exit", "0", "-dash_segment_type", "mp4", "-adaptation_sets", sets,
            "-init_seg_name", "init-$RepresentationID$.m4s",
            "-media_seg_name", "chunk-$RepresentationID$-$Number%05d$.m4s",
            &manifest,
        ]);
        soft_subtitle_output(&mut args, plan, run, offset, dir);
        return args;
    }
    if plan.fmp4 {
        // FFmpeg's HLS muxer in fragmented MP4: `init-0.m4s` (`ftyp`/`moov`, the `EXT-X-MAP`
        // header) beside `%05d.ts` segments of `styp`/`sidx`/`moof`/`mdat`, which the segment
        // muxer cannot split from a shared header. As DASH's runs, `frag_discont` and the
        // offset keep `tfdt` on the title's clock, and a run that would go negative is shifted up.
        if offset > 0 {
            push(&mut args, &["-output_ts_offset", &offset.to_string()]);
        }
        let position = args.iter().rposition(|arg| arg == "-avoid_negative_ts").map(|at| at + 1);
        if let Some(position) = position {
            args[position] = "make_non_negative".to_string();
        }
        // The muxer puts the init beside its playlist, found by the playlist's last '/'.
        let slash = |path: std::path::PathBuf| {
            let path = path.to_string_lossy().into_owned();
            if cfg!(windows) { path.replace('\\', "/") } else { path }
        };
        push(&mut args, &[
            "-f", "hls", "-hls_segment_type", "fmp4", "-hls_fmp4_init_filename", "init-0.m4s",
            "-hls_time", &length.to_string(), "-hls_list_size", "0", "-start_number", &start.to_string(),
            "-hls_segment_options", "movflags=+frag_discont",
            "-hls_segment_filename", &slash(dir.join("%05d.ts")), &slash(dir.join(format!("fmp4-{run}.m3u8"))),
        ]);
        soft_subtitle_output(&mut args, plan, run, offset, dir);
        return args;
    }
    if plan.matroska {
        // One header for every run: a restart's differs only in its random segment and track
        // UIDs, and clusters name tracks by number (measured, FFmpeg 8.1).
        let header = dir.join("init-0.m4s").to_string_lossy().into_owned();
        push(&mut args, &["-f", "segment", "-segment_format", "matroska", "-segment_header_filename", &header]);
    } else {
        push(&mut args, &["-max_delay", "5000000", "-f", "segment", "-segment_format", "mpegts"]);
    }
    push(&mut args, &["-segment_start_number", &start.to_string(), "-segment_time", &length.to_string()]);
    if offset > 0 {
        push(&mut args, &["-initial_offset", &offset.to_string()]);
    }
    // No `-segment_list`: FFmpeg buffers it and writes it only as the run ends, so it
    // cannot say which segment is finished. The next file opening says it (`watch`).
    push(&mut args, &[
        "-segment_time_delta", "0.0625", "-individual_header_trailer", "0",
        &dir.join("%05d.ts").to_string_lossy(),
    ]);
    soft_subtitle_output(&mut args, plan, run, offset, dir);
    args
}

/// A soft subtitle's own output (`Plan::soft_subtitle`): the SRT as ASS, flushed line by line
/// so the subtitles answer can send each as the run reaches it, on the title's clock.
fn soft_subtitle_output(args: &mut Vec<String>, plan: &Plan, run: u64, offset: i64, dir: &std::path::Path) {
    let Some(index) = plan.soft_subtitle else { return };
    args.extend(["-map".to_string(), format!("0:{index}"), "-c:s".to_string(), "ass".to_string(), "-flush_packets".to_string(), "1".to_string()]);
    if offset > 0 {
        args.extend(["-output_ts_offset".to_string(), offset.to_string()]);
    }
    args.extend(["-f".to_string(), "ass".to_string(), dir.join(soft_subtitle_file(run)).to_string_lossy().into_owned()]);
}

/// The ASS run `run` writes its soft subtitle to: its own, never one an earlier run wrote. A
/// file named by the run's first segment was truncated and rewritten by a retry from the same
/// segment, and a reader that had counted the new run before that FFmpeg opened it took the
/// old file's length for the new one's, missing a cue rewritten at the same length.
pub(crate) fn soft_subtitle_file(run: u64) -> String {
    format!("subs-{run:08}.ass")
}

/// Bitstream filters for a copied H.264 stream: give a packet without a dts or pts its own, and
/// leave every packet that has them as it is (`ffmpeg_args`). A missing dts is a frame past the one
/// the previous packet LEFT with (`PREV_OUTDTS`; `PREV_INDTS`, the one it arrived with, is missing
/// too in a run of them: measured, FFmpeg 8.1). A missing pts depends on how many B-frames are
/// shown before the frame, which only the stream itself says. `dts2pts` reads that but rewrites
/// every pts, earlier by the stream's reorder delay, so the first `setts` keeps each packet's own
/// pts - dts beside its duration (in ten millions; a hundred million of them, 18 minutes, marks a
/// packet with none) and the last puts it back. All of it on MPEG-TS's 90 kHz clock: an fMP4 may
/// keep a finer one, whose numbers would run into each other. The marked packet takes `dts2pts`'s
/// answer and the delay its predecessor shows, at most 18 frames (sixteen B-frames in a pyramid).
/// Exact on nine frame orders (FFmpeg 9.1, 2026-12-25), but for the last 64 frames of a stream that
/// ends: `dts2pts` reads that far ahead, and a repaired frame there can come out a group late.
const MISSING_TIMESTAMPS: &str = concat!(
    "setts=time_base=1/90000:pts=PTS:dts=DTS,",
    r"setts=dts=if(eq(DTS\,NOPTS)*not(eq(PREV_OUTDTS\,NOPTS))\,PREV_OUTDTS+DURATION\,DTS)",
    r":duration=DURATION+10000000*if(eq(PTS\,NOPTS)\,100000000\,PTS-if(eq(DTS\,NOPTS)*not(eq(PREV_OUTDTS\,NOPTS))\,PREV_OUTDTS+DURATION\,DTS))",
    ",dts2pts,",
    r"setts=duration=mod(DURATION\,10000000)",
    r":pts=if(eq(DTS\,NOPTS)\,PTS\,if(gte(DURATION\,1000000000000000)",
    r"\,clip(PTS+if(eq(PREV_OUTPTS\,NOPTS)\,0\,PREV_OUTPTS-PREV_INPTS)\,DTS\,DTS+18*mod(DURATION\,10000000))",
    r"\,DTS+floor(DURATION/10000000)))",
);

fn audio_filter(plan: &Plan) -> String {
    let mut filters = Vec::new();
    if plan.boost_dialog {
        filters.push("aformat=channel_layouts=stereo,dialoguenhance=enhance=2");
    }
    if plan.normalize_loudness {
        filters.push("loudnorm=I=-16:TP=-1.5:LRA=11");
    }
    filters.push("aresample=async=1");
    filters.join(",")
}

#[derive(Debug, Default)]
struct Progress {
    /// Finished segments: index -> (start, end) seconds on the title's clock, and the
    /// run (its first segment) whose files hold it.
    done: BTreeMap<i64, (f64, f64, i64)>,
    speed: f64,
    out_seconds: f64,
    paused: bool,
    exited: Option<i32>,
    finished: bool,
    /// The run's first segment, and the path it is on.
    run_start: i64,
    path: Option<Path>,
    error: bool,
    last_request: Option<i64>,
    /// Counts segment requests; only the newest may move FFmpeg (`segment`).
    requests: u64,
    /// The request whose seek claimed the latest restart.
    seek: u64,
    /// Input failures (the source answering 5xx, a dropped connection) retried so far.
    input_retries: u32,
    /// Whether anything of the current run (a segment or a header) has gone to a player.
    served: bool,
    /// A live run's restarts since its last new segment (`LIVE_RESTARTS`).
    live_restarts: u32,
    touched: Option<Instant>,
    /// Paused at the end of what its subtitle file knows (`Cover`).
    held: bool,
}

/// How far a burned embedded subtitle has been read.
#[derive(Debug, Default)]
struct Cover {
    /// The start (ms) of every line not yet in the file, counted; `None` until the track's
    /// index has been read. Empty once it is all read, or given up on.
    unread: Option<BTreeMap<i64, usize>>,
    /// The title time before which the current run's file held every line, from its start.
    run_limit: Option<i64>,
}

impl Cover {
    /// The first line from `from` the file does not have yet, if any.
    fn limit(&self, from: i64) -> Option<i64> {
        match &self.unread {
            None => Some(from),
            Some(unread) => unread.range(from..).next().map(|(start, _)| *start),
        }
    }

    /// Give up on the unread lines starting in `from..to`: the run goes on without them.
    fn skip(&mut self, from: i64, to: i64) -> usize {
        let Some(unread) = self.unread.as_mut() else { return 0 };
        let starts = unread.range(from..to).map(|(start, _)| *start).collect::<Vec<_>>();
        starts.iter().map(|start| unread.remove(start).unwrap_or(0)).sum()
    }

    fn read(&mut self, start: i64) {
        if let Some(count) = self.unread.as_mut().and_then(|unread| unread.get_mut(&start)) {
            *count -= 1;
            if *count == 0 {
                self.unread.as_mut().map(|unread| unread.remove(&start));
            }
        }
    }
}

pub(crate) struct Session {
    pub id: String,
    pub plan: Plan,
    dir: PathBuf,
    state: Mutex<Progress>,
    child: Mutex<Option<Child>>,
    /// Held across a seek's launch, so two seeks' launches cannot cross (`segment`).
    launching: Mutex<()>,
    run: std::sync::atomic::AtomicU64,
    stopped: AtomicBool,
    pub started: f64,
    /// Registered for cancellation, but its indexed DASH timing is not ready to serve.
    preparing: bool,
    cover: Mutex<Cover>,
    /// Copied streams converted since a copy failed: audio, video (`force_next`).
    forced: Mutex<(bool, bool)>,
    /// The live source has no audio now: silence stands in for it until a restart (`silenced`).
    silent: AtomicBool,
}

impl Session {
    fn new(id: &str, plan: Plan, dir: PathBuf, preparing: bool) -> Arc<Self> {
        let plan_burns = plan.text_burn.is_some();
        Arc::new(Self {
            id: id.to_string(),
            plan,
            dir,
            state: Mutex::new(Progress { touched: Some(Instant::now()), ..Progress::default() }),
            child: Mutex::new(None),
            launching: Mutex::new(()),
            run: std::sync::atomic::AtomicU64::new(0),
            stopped: AtomicBool::new(false),
            started: now_seconds(),
            preparing,
            cover: Mutex::new(Cover { unread: if plan_burns { None } else { Some(BTreeMap::new()) }, run_limit: None }),
            forced: Mutex::new((false, false)),
            silent: AtomicBool::new(false),
        })
    }

    /// The plan a run goes by: the session's, with each copied stream a failed copy has turned
    /// into a conversion, on the segment length the player already has.
    pub fn plan_now(&self) -> Plan {
        let mut plan = self.plan.clone();
        let (audio, video) = self.forced.lock().map(|forced| *forced).unwrap_or_default();
        plan.segment_length = Some(self.plan.segment_seconds());
        plan.silent_audio = self.silent.load(Ordering::SeqCst) && plan.audio.is_some();
        if let Some(stream) = plan.audio.as_mut().filter(|stream| (audio || plan.silent_audio) && stream.copy) {
            stream.copy = false;
            stream.codec = stream.convert_to.clone();
            stream.channels = stream.channels.clamp(1, 6);
            stream.bitrate = if stream.channels > 2 { 384 } else { 192 };
        }
        if let Some(stream) = plan.video.as_mut().filter(|stream| video && stream.copy) {
            stream.copy = false;
            if stream.bitrate <= 0 {
                stream.bitrate = match stream.height { h if h > 1100 => 20000, h if h > 730 => 8000, h if h > 500 => 4000, _ => 2000 };
            }
        }
        plan
    }

    /// Whether a failed run's error is a live source with no audio stream now, which no conversion
    /// changes: Sport 5 Gold carried none for a moment at open, and every path and every forced
    /// conversion failed on `-map 0:a:0` (rex-fun, 2026-10-27). Silence stands in for it, keeping
    /// the streams every muxer and the player were told of; a restart reads the source again.
    fn silenced(&self, errors: &str) -> bool {
        let missing = self.plan.live() && self.plan.audio.is_some()
            && errors.contains("matches no streams") && errors.contains("'0:a:");
        missing && !self.silent.swap(true, Ordering::SeqCst)
    }

    /// After every path failed with nothing out: convert the next copied stream, audio first, and
    /// say which, or `None` when nothing is left to convert. A live source's codec can change under
    /// its probe: Sport 5 Gold's MP2 became AAC, which no Matroska header takes copied (rex-fun,
    /// 2026-10-27), and the run failed on every path.
    fn force_next(&self) -> Option<&'static str> {
        let plan = self.plan_now();
        let mut forced = self.forced.lock().ok()?;
        if plan.audio.as_ref().is_some_and(|stream| stream.copy) {
            forced.0 = true;
            return Some("audio");
        }
        if plan.video.as_ref().is_some_and(|stream| stream.copy) {
            forced.1 = true;
            return Some("video");
        }
        None
    }

    /// A live session's playlist window: the newest finished segments of the current run, the
    /// one being written, and whether the source ended. `None` for a title with a duration.
    fn live_window(&self) -> Option<(i64, i64, bool)> {
        if !self.plan.live() {
            return None;
        }
        let state = self.state.lock().ok()?;
        let next = state.done.range(state.run_start..).next_back().map_or(state.run_start, |(key, _)| key + 1);
        let last = if state.finished { next - 1 } else { next };
        // A scheduled channel's runs follow one another on the same clock, each programme's
        // segments as good as the last's: a player a few segments behind keeps them listed
        // across the change, where a restarted live source's older run is not trusted.
        let floor = match self.plan.playout {
            Some(_) => state.done.keys().next().copied().unwrap_or(state.run_start).min(state.run_start),
            None => state.run_start,
        };
        Some(((next - LIVE_WINDOW).max(floor), last.max(state.run_start), state.finished))
    }

    fn touch(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.touched = Some(Instant::now());
        }
    }

    fn kill_child(&self) {
        if let Ok(mut child) = self.child.lock() {
            if let Some(mut process) = child.take() {
                // A paused process ignores SIGKILL until it is continued on some kernels'
                // job control; continue it first.
                crate::platform::resume(process.id());
                let _ = process.kill();
                let _ = process.wait();
            }
        }
    }

    /// Pause (`true`) or resume the FFmpeg, through `platform`: SIGSTOP and SIGCONT on
    /// Unix, a whole-process suspend and resume on Windows.
    fn set_paused(&self, paused: bool) {
        if let Ok(child) = self.child.lock() {
            if let Some(process) = child.as_ref() {
                if paused {
                    crate::platform::pause(process.id());
                } else {
                    crate::platform::resume(process.id());
                }
            }
        }
    }

    pub fn throttled(&self) -> bool {
        self.state.lock().map(|state| state.paused).unwrap_or(false)
    }

    pub fn errored(&self) -> bool {
        self.state.lock().map(|state| state.error).unwrap_or(false)
    }

    /// `maxOffsetAvailable`/`minOffsetAvailable`: the produced window in seconds.
    pub fn window(&self) -> (f64, f64) {
        self.state
            .lock()
            .map(|state| {
                let min = state.done.values().next().map_or(0.0, |range| range.0);
                let max = state.done.values().next_back().map_or(0.0, |range| range.1);
                (min.max(0.0), max.max(0.0))
            })
            .unwrap_or((0.0, 0.0))
    }

    pub fn speed(&self) -> f64 {
        self.state.lock().map(|state| state.speed).unwrap_or(0.0)
    }

    pub fn finished(&self) -> bool {
        self.state.lock().map(|state| state.finished).unwrap_or(false)
    }

    pub fn path(&self) -> Option<Path> {
        self.state.lock().ok().and_then(|state| state.path)
    }

    /// Where a run writes: HLS's flat `%05d.ts`, DASH's `r<run>/` directory.
    fn run_dir(&self, run: i64) -> PathBuf {
        match self.plan.protocol {
            Protocol::Hls | Protocol::File | Protocol::Http => self.dir.clone(),
            Protocol::Dash => self.dir.join(format!("r{run}")),
        }
    }

    /// The file holding segment `index` of representation `rep` as run `run` wrote it.
    fn segment_file(&self, index: i64, rep: usize, run: i64) -> PathBuf {
        match self.plan.protocol {
            Protocol::Hls | Protocol::File | Protocol::Http => self.dir.join(format!("{index:05}.ts")),
            Protocol::Dash => self.run_dir(run).join(format!("chunk-{rep}-{:05}.m4s", index - run + 1)),
        }
    }

    fn init_file(&self, rep: usize, run: i64) -> PathBuf {
        self.run_dir(run).join(format!("init-{rep}.m4s"))
    }

    /// Whether every representation of segment `index` has been opened by run `run`.
    fn opened(&self, index: i64, run: i64) -> bool {
        (0..self.plan.representations().max(1)).all(|rep| self.segment_file(index, rep, run).exists())
    }

    fn remove_segment(&self, index: i64, run: i64) {
        for rep in 0..self.plan.representations().max(1) {
            let _ = std::fs::remove_file(self.segment_file(index, rep, run));
        }
    }
}

pub(crate) struct Transcoder {
    ffmpeg: PathBuf,
    root: PathBuf,
    hardware: Mutex<Hardware>,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    /// Each source file's subtitle read budget (`SUBTITLE_BURST`): tokens and when counted.
    budgets: Mutex<HashMap<String, Arc<Mutex<(f64, Instant)>>>>,
    /// Numbers each start's directory: a session started again on its id never shares the
    /// directory the FFmpeg it replaces may still write into while it is killed.
    starts: std::sync::atomic::AtomicU64,
    /// The fontconfig file every FFmpeg is started with (`provide_fonts`): the host's fonts and
    /// rex's own, so text drawn into the picture has a font on a host that has none.
    fonts: Option<PathBuf>,
}

impl std::fmt::Debug for Transcoder {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Transcoder").field("ffmpeg", &self.ffmpeg).finish()
    }
}

/// A soft subtitle's stream the router accepted, served outside the runtime lock.
pub(crate) struct SubtitleStream {
    pub transcoder: Arc<Transcoder>,
    /// The client's `session`: the conversion whose subtitle is read, once it runs.
    pub id: String,
    /// The account that asked; another account's session of the same id is not read.
    pub account: i64,
    /// The playback and Part the answer is for: a start of the same id for another title or
    /// client is not read.
    pub expect: (String, String),
    /// The session found when the request came, if any. `None`, or one still `preparing`
    /// (its DASH timing being read off the source), and the answer waits for the start.
    pub session: Option<Arc<Session>>,
}

/// How long a subtitles answer asked for before its conversion starts waits for the start.
/// Plex Web asks as its decision lands, beside (often before) `start.mpd`
/// (`web_soft_subtitles_early_s1436.json`); its XHR has no deadline of its own.
const SUBTITLE_START_WAIT: Duration = Duration::from_secs(30);

impl SubtitleStream {
    /// The running session of this id the answer reads: started, not stopped, this account's,
    /// for the expected playback and Part, and not `previous`. Once the answer has known a
    /// session (`anchor`, its directory), only the one that took that directory over
    /// (`DashStart::start` hands a preparing session's on): a stop and a later start of the same
    /// id is another playback, which this answer does not carry on into.
    fn running(&self, previous: Option<&Arc<Session>>, anchor: Option<&std::path::Path>) -> Option<Arc<Session>> {
        self.transcoder.session(&self.id).filter(|session| {
            !session.preparing
                && !session.stopped.load(Ordering::SeqCst)
                && session.plan.account == self.account
                && session.plan.playback == self.expect.0
                && session.plan.part_id == self.expect.1
                && previous.is_none_or(|previous| !Arc::ptr_eq(previous, session))
                && anchor.is_none_or(|anchor| session.dir == anchor)
        })
    }

    /// Whether the session the answer is anchored to is still preparing, so its start may yet
    /// come.
    fn still_preparing(&self, anchor: &std::path::Path) -> bool {
        self.transcoder
            .session(&self.id)
            .is_some_and(|session| session.preparing && !session.stopped.load(Ordering::SeqCst) && session.dir == anchor)
    }
}

/// Send a session's soft subtitle as its runs write it, as the reference answers Plex Web's
/// `/video/:/transcode/universal/subtitles` (`web_soft_subtitles_s1436.json`): one ASS header,
/// then each `Dialogue` line once, chunked as the conversion reaches it, the answer held open
/// while the session lives. A seek's run writes its own file from its own start; the lines it
/// shares with an earlier run's are sent once. Ends with the session or the client.
///
/// Asked for before the conversion runs -- after the decision but before `start.mpd`, or while
/// a DASH start is still reading its timing (`preparing`) -- the answer waits for the start,
/// as the reference's does (`web_soft_subtitles_early_s1436.json`), and follows the session
/// that replaces a preparing one. It used to answer 400 before the start, and to end at once,
/// with no line, when the preparing session it had found was swapped for the started one:
/// a 2xx that Plex Web's loader takes as the whole subtitle, so none ever showed (rex#23).
pub(crate) fn serve_subtitles<S: Write>(stream: &mut S, response: &Response, plan: SubtitleStream, envelope: &super::wire::Wire, socket: Option<(std::net::TcpStream, bool)>) -> Result<u64, String> {
    // The directory of the session the request found, preparing or running: only what takes it
    // over is read. None: the request came before any start, and the start is waited for.
    let mut anchor = plan.session.as_ref().map(|session| session.dir.clone());
    let mut session = plan.session.clone().filter(|session| !session.preparing && !session.stopped.load(Ordering::SeqCst));
    let waiting_until = Instant::now() + SUBTITLE_START_WAIT;
    super::wire::write_enveloped_head(stream, response, envelope, false, None)?;
    let hung_up = Arc::new(AtomicBool::new(false));
    let streaming = Arc::new(AtomicBool::new(true));
    if let Some((socket, tls)) = socket {
        let (hung_up, streaming) = (Arc::clone(&hung_up), Arc::clone(&streaming));
        thread::spawn(move || {
            let _ = socket.set_read_timeout(Some(Duration::from_millis(500)));
            let mut byte = [0_u8; 1];
            while streaming.load(Ordering::SeqCst) {
                let closed = match socket.peek(&mut byte) {
                    Ok(0) => true,
                    Ok(_) => tls,
                    Err(error) => !matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted),
                };
                if closed {
                    hung_up.store(true, Ordering::SeqCst);
                    return;
                }
                if matches!(socket.peek(&mut byte), Ok(1..)) {
                    thread::sleep(Duration::from_millis(500));
                }
            }
        });
    }
    let send = |stream: &mut S, bytes: &[u8]| -> bool {
        let mut chunk = format!("{:x}\r\n", bytes.len()).into_bytes();
        chunk.extend_from_slice(bytes);
        chunk.extend_from_slice(b"\r\n");
        stream.write_all(&chunk).and_then(|_| stream.flush()).is_ok()
    };
    let mut written = 0_u64;
    let mut reader = SubtitleReader::default();
    let mut client_gone = false;
    let mut dir = session.as_ref().map(|session| session.dir.clone());
    while !hung_up.load(Ordering::SeqCst) {
        if session.as_ref().is_none_or(|session| session.stopped.load(Ordering::SeqCst)) {
            match plan.running(session.as_ref(), anchor.as_deref()) {
                // The start this answer waited for, or the started session that replaced the
                // preparing one (`DashStart::start`, same directory).
                Some(next) if next.plan.soft_subtitle.is_some() => {
                    if dir.as_ref() != Some(&next.dir) {
                        reader.moved();
                        dir = Some(next.dir.clone());
                    }
                    anchor = Some(next.dir.clone());
                    session = Some(next);
                }
                // Started burning, or with no subtitle: nothing to send.
                Some(_) => break,
                // A running session ended, and nothing took its place.
                None if session.is_some() => break,
                None => {
                    // Before the start: wait for it, or for the preparing session to be started;
                    // a preparing session stopped or replaced by another playback ends the answer.
                    let waiting = anchor.as_deref().is_none_or(|anchor| plan.still_preparing(anchor));
                    if !waiting || Instant::now() >= waiting_until {
                        break;
                    }
                    thread::sleep(Duration::from_millis(250));
                    continue;
                }
            }
        }
        let Some(current) = session.as_ref() else { break };
        // Each run writes a file of its own, so the run alone says which file grows.
        let out = reader.poll(&current.dir, current.run.load(Ordering::SeqCst));
        if !out.is_empty() {
            if !send(stream, &out) {
                client_gone = true;
                break;
            }
            written += out.len() as u64;
        }
        if current.stopped.load(Ordering::SeqCst) {
            // Read what it wrote last above; look once for what replaced it.
            continue;
        }
        thread::sleep(Duration::from_millis(250));
    }
    streaming.store(false, Ordering::SeqCst);
    if !client_gone && !hung_up.load(Ordering::SeqCst) {
        let _ = stream.write_all(b"0\r\n\r\n").and_then(|_| stream.flush());
    }
    Ok(written)
}

/// The most of one unfinished line kept between reads; FFmpeg flushes whole lines
/// (`-flush_packets 1`), so only a run killed mid-line leaves a longer one.
const SUBTITLE_LINE_LIMIT: usize = 1 << 20;

/// What one client's subtitles answer has read of a session's `subs-<run>.ass` files.
///
/// Each poll reads only what a file gained since the last one, from where the last read
/// stopped: the answer used to reopen and read every run's whole file four times a second for
/// as long as it was held open, and to keep every line it sent as a string. A line is taken
/// once it ends, so a run caught mid-line, or mid-character, sends it on a later poll. The
/// current run's file is read on every poll; a file another run wrote is read once more after
/// the run changes, for what it flushed as it was killed, and then left: looked at again only
/// by its length, one or two files a poll, since a run replaced before its FFmpeg was killed
/// can still write to it.
/// No file is ever truncated or rewritten: a run started again from the same segment (a failed
/// source read, the next path down the ladder) writes a file of its own, as a seek's does.
/// The lines sent are remembered by a 64-bit hash, not by their text: one header, and each
/// distinct `Dialogue` line once, whichever run's file it was read in.
#[derive(Default)]
pub(crate) struct SubtitleReader {
    header_sent: bool,
    files: BTreeMap<String, SubtitleFile>,
    sent: HashSet<u64>,
    /// The run the files were last read under; `None` before the first poll.
    run: Option<u64>,
    /// The run whose left file the last poll looked at in turn (`poll`'s recheck).
    recheck: u64,
    /// Bytes read from the files, for the tests that hold the reader to reading each once.
    pub bytes_read: u64,
    /// Files looked at (a `stat` each), for the tests that hold a poll's work to a bound.
    pub files_checked: u64,
}

#[derive(Default)]
struct SubtitleFile {
    /// Bytes of the file taken so far: up to the end of its last whole line.
    offset: u64,
    /// The length the file had when last read; a poll that finds it unchanged reads nothing.
    seen: u64,
    /// Read past the header (`[Events]`' `Format:` line).
    body: bool,
    events: bool,
    /// The header as read so far, while no header has been sent.
    header: Vec<u8>,
    /// Whether this file is still read on each poll (the current run's, or not yet drained).
    live: bool,
}

impl SubtitleReader {
    /// The answer now reads another session's directory: its files are new to it, while the
    /// header and the lines already sent stay sent.
    pub(crate) fn moved(&mut self) {
        self.files.clear();
        self.run = None;
        self.recheck = 0;
    }

    /// Read what the session's subtitle files gained, under run `run`, and answer the bytes
    /// to send: the header once, then the new lines.
    pub(crate) fn poll(&mut self, dir: &std::path::Path, run: u64) -> Vec<u8> {
        let current = soft_subtitle_file(run);
        if self.run != Some(run) {
            // A new run (or the first poll): every file is read once more, then left, and the
            // directory is listed for the files of runs this reader never saw (written before
            // the answer began, or by a run that ended between two polls).
            for file in self.files.values_mut() {
                file.live = true;
            }
            for name in std::fs::read_dir(dir)
                .map(|entries| entries.filter_map(Result::ok).map(|entry| entry.file_name().to_string_lossy().into_owned()).collect::<Vec<_>>())
                .unwrap_or_default()
            {
                if name.starts_with("subs-") && name.ends_with(".ass") {
                    self.files.entry(name).or_default().live = true;
                }
            }
            self.run = Some(run);
        }
        self.files.entry(current.clone()).or_insert_with(|| SubtitleFile { live: true, ..SubtitleFile::default() }).live = true;
        let mut out = Vec::new();
        let names = self.files.iter().filter(|(_, file)| file.live).map(|(name, _)| name.clone()).collect::<Vec<_>>();
        for name in names {
            let path = dir.join(&name);
            let drained = self.read_file(&path, &name, &mut out);
            if name != current && drained {
                if let Some(file) = self.files.get_mut(&name) {
                    file.live = false;
                }
            }
        }
        // A left file can still grow: a run the watch thread starts (a failed read, the ladder)
        // takes no `launching` lock, so a seek can count its run while the run it replaces is
        // still writing, until one of the two launches stores its child and kills the other.
        // What that run flushes after its file was drained -- a cue, or the end of a line -- is
        // found here: each poll looks at the newest left file and one more in turn, by its
        // length alone, so a poll's work does not grow with the seeks and an idle one reads none.
        // Files are named by run, so a run counted and replaced between two polls, whose
        // FFmpeg had not yet opened its file when the directory was listed, is looked at too.
        let newest = run.checked_sub(1).filter(|newest| *newest > 0);
        let turn = run.checked_sub(2).filter(|older| *older > 0).map(|older| {
            self.recheck = if self.recheck >= older { 1 } else { self.recheck + 1 };
            self.recheck
        });
        for name in newest.into_iter().chain(turn).map(soft_subtitle_file) {
            if self.files.get(&name).is_some_and(|file| file.live) {
                continue;
            }
            self.files.entry(name.clone()).or_default();
            self.read_file(&dir.join(&name), &name, &mut out);
        }
        out
    }

    /// Read what `name` gained since the last read into `out`; whether the read finished
    /// (the file was there and read to its end, or is gone).
    fn read_file(&mut self, path: &std::path::Path, name: &str, out: &mut Vec<u8>) -> bool {
        self.files_checked += 1;
        let Ok(len) = std::fs::metadata(path).map(|meta| meta.len()) else { return true };
        let Some(file) = self.files.get_mut(name) else { return true };
        if len < file.offset {
            // Nothing rex runs truncates one; should anything, it is read again from its start.
            *file = SubtitleFile { live: true, ..SubtitleFile::default() };
        }
        if len == file.seen {
            return true;
        }
        let Ok(mut handle) = std::fs::File::open(path) else { return false };
        if handle.seek(std::io::SeekFrom::Start(file.offset)).is_err() {
            return false;
        }
        let mut fresh = Vec::new();
        if handle.take(len - file.offset).read_to_end(&mut fresh).is_err() {
            return false;
        }
        self.bytes_read += fresh.len() as u64;
        let file = self.files.get_mut(name).expect("read above");
        file.seen = file.offset + fresh.len() as u64;
        // Whole lines only: the run may be mid-line, or mid-character.
        let whole = fresh.iter().rposition(|byte| *byte == b'\n').map_or(0, |end| end + 1);
        if whole == 0 && fresh.len() > SUBTITLE_LINE_LIMIT {
            // No line ends in this much: nothing FFmpeg's ASS muxer writes. Skip past it.
            file.offset = file.seen;
            return true;
        }
        file.offset += whole as u64;
        for line in fresh[..whole].split_inclusive(|byte| *byte == b'\n') {
            self.take_line(name, line, out);
        }
        true
    }

    fn take_line(&mut self, name: &str, line: &[u8], out: &mut Vec<u8>) {
        let file = self.files.get_mut(name).expect("a file being read");
        let text = String::from_utf8_lossy(line);
        let bare = text.trim_end_matches(['\r', '\n']).trim_start_matches('\u{feff}');
        if !file.body {
            // Everything up to the `Format:` line under `[Events]`, once, from the first file
            // read to the end of its header; every run's file starts with the same one.
            if !self.header_sent {
                file.header.extend_from_slice(line);
            }
            if bare == "[Events]" {
                file.events = true;
            } else if file.events && bare.starts_with("Format:") {
                file.body = true;
                let header = std::mem::take(&mut file.header);
                if !self.header_sent {
                    out.extend_from_slice(&header);
                    self.header_sent = true;
                }
            }
            return;
        }
        if !bare.starts_with("Dialogue:") || !self.header_sent {
            return;
        }
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        bare.hash(&mut hasher);
        if self.sent.insert(hasher.finish()) {
            // As FFmpeg wrote it (CRLF), as the reference sends it.
            out.extend_from_slice(line);
        }
    }
}

/// A Matroska stream (`Protocol::Http`) the router accepted, served outside the runtime lock.
pub(crate) struct StreamPlan {
    pub session: Arc<Session>,
    /// Where the stream starts on the title, in seconds (the client's `offset`).
    pub offset: i64,
    pub transcoder: Arc<Transcoder>,
}

/// Run `plan`'s FFmpeg and write its Matroska to the client as chunks, as plexlab's answers
/// (`http_mkv_s1434.json`): no length, no ranges, the connection closed after. The head goes
/// out with the first bytes, so a path that fails before any is followed by the next one down
/// the ladder; the client's own pace holds FFmpeg back through the pipe. Disconnecting, or a
/// `stop`, ends its FFmpeg.
pub(crate) fn serve_stream<S: Write>(stream: &mut S, response: &Response, plan: StreamPlan, envelope: &super::wire::Wire, socket: Option<(std::net::TcpStream, bool)>) -> Result<u64, String> {
    let StreamPlan { session, offset, transcoder } = plan;
    let hardware = transcoder.hardware();
    let mut written = 0_u64;
    let mut head = false;
    let mut client_gone = false;
    // A hang-up is otherwise seen only by the next write, and a source that stopped sending left
    // FFmpeg running until the idle reaper (120 s). The client sends nothing after its request,
    // so its socket turning readable is the hang-up: EOF or a reset, or over TLS its close_notify.
    let hung_up = Arc::new(AtomicBool::new(false));
    let streaming = Arc::new(AtomicBool::new(true));
    if let Some((socket, tls)) = socket {
        let (hung_up, streaming, watched) = (Arc::clone(&hung_up), Arc::clone(&streaming), Arc::clone(&session));
        thread::spawn(move || {
            let _ = socket.set_read_timeout(Some(Duration::from_millis(500)));
            let mut byte = [0_u8; 1];
            while streaming.load(Ordering::SeqCst) {
                let closed = match socket.peek(&mut byte) {
                    Ok(0) => true,
                    Ok(_) => tls,
                    Err(error) => !matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted),
                };
                if closed && streaming.load(Ordering::SeqCst) {
                    hung_up.store(true, Ordering::SeqCst);
                    watched.kill_child();
                    return;
                }
                if !closed && matches!(socket.peek(&mut byte), Ok(1..)) {
                    thread::sleep(Duration::from_millis(500));
                }
            }
        });
    }
    // A live source that stops sending ends the stream (`LIVE_STALL`): a run started again would
    // write a second Matroska header into this body, which FFmpeg's demuxer (mpv's, Plex
    // Desktop's) reads as no part of the stream; ended, the player asks `start` again, at the
    // live edge.
    let last_bytes = Arc::new(Mutex::new(Instant::now()));
    let stalled = Arc::new(AtomicBool::new(false));
    if session.plan.live() {
        let (last_bytes, stalled, streaming, watched) = (Arc::clone(&last_bytes), Arc::clone(&stalled), Arc::clone(&streaming), Arc::clone(&session));
        thread::spawn(move || {
            while streaming.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(500));
                if last_bytes.lock().map(|last| last.elapsed() > LIVE_STALL).unwrap_or(false) && streaming.load(Ordering::SeqCst) {
                    stalled.store(true, Ordering::SeqCst);
                    watched.kill_child();
                    return;
                }
            }
        });
    }
    let mut failure = "no conversion path".to_string();
    let mut ended = String::new();
    let mut plan = session.plan_now();
    let mut paths: std::collections::VecDeque<Path> = ladder(&plan, &hardware).into();
    while let Some(path) = paths.pop_front() {
        if session.stopped.load(Ordering::SeqCst) || hung_up.load(Ordering::SeqCst) {
            break;
        }
        if let Some(sidecar) = &session.plan.sidecar {
            let _ = std::fs::write(session.dir.join(sidecar.file_name()), &sidecar.content);
        }
        if let Some(Err(error)) = session.plan.vobsub.as_ref().map(|vobsub| vobsub.write(&session.dir, session.plan.auth.as_deref())) {
            failure = format!("cannot read its VobSub: {error}");
            break;
        }
        if let Ok(mut last) = last_bytes.lock() {
            *last = Instant::now();
        }
        let mut command = transcoder.command();
        command.args(ffmpeg_args(&plan, path, &hardware, offset, &session.dir)).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = match spawn_tied(command) {
            Ok(child) => child,
            Err(error) => {
                failure = format!("cannot start transcoder: {error}");
                break;
            }
        };
        info!("TRANSCODE {} stream from {offset}s on {path:?} ({})", session.id, hardware.accel.name());
        let (Some(mut out), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            break;
        };
        let errors = thread::spawn(move || {
            let mut text = String::new();
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if text.len() < 4000 {
                    text.push_str(&line);
                    text.push('\n');
                }
            }
            text
        });
        if let Ok(mut slot) = session.child.lock() {
            *slot = Some(child);
        }
        if let Ok(mut state) = session.state.lock() {
            state.path = Some(path);
        }
        let mut buffer = vec![0_u8; 64 * 1024];
        // The first bytes are held until there are `STREAM_HOLD` of them: FFmpeg writes a
        // Matroska header's first 282 bytes before it fails on a track it cannot take (a stale
        // probe's copied AAC), and once the head has gone out no other path can answer.
        let mut held: Vec<u8> = Vec::new();
        let send = |stream: &mut S, bytes: &[u8], head: &mut bool| -> Result<bool, String> {
            if !*head {
                super::wire::write_enveloped_head(stream, response, envelope, false, None)?;
                *head = true;
            }
            let mut chunk = format!("{:x}\r\n", bytes.len()).into_bytes();
            chunk.extend_from_slice(bytes);
            chunk.extend_from_slice(b"\r\n");
            // A seek or a stop closes the socket mid-stream. Normal.
            Ok(stream.write_all(&chunk).and_then(|_| stream.flush()).is_ok())
        };
        // FFmpeg's bytes come through a thread, so a hold can end on time as well as on size.
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(4);
        let pump = thread::spawn(move || {
            while let Ok(count) = out.read(&mut buffer) {
                if count == 0 || tx.send(buffer[..count].to_vec()).is_err() {
                    break;
                }
            }
        });
        let mut first_held: Option<Instant> = None;
        loop {
            let bytes = match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(bytes) => bytes,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    // Held long enough that FFmpeg did not fail on its header: send them.
                    if !head && first_held.is_some_and(|first| first.elapsed() >= STREAM_HOLD_TIME) {
                        if !send(stream, &held, &mut head)? {
                            client_gone = true;
                            break;
                        }
                        written += held.len() as u64;
                        held.clear();
                    }
                    continue;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            };
            session.touch();
            if let Ok(mut last) = last_bytes.lock() {
                *last = Instant::now();
            }
            let chunk = if head {
                &bytes[..]
            } else {
                first_held.get_or_insert_with(Instant::now);
                held.extend_from_slice(&bytes);
                if held.len() < STREAM_HOLD && first_held.is_some_and(|first| first.elapsed() < STREAM_HOLD_TIME) {
                    continue;
                }
                &held[..]
            };
            if !send(stream, chunk, &mut head)? {
                client_gone = true;
                break;
            }
            written += chunk.len() as u64;
            held.clear();
        }
        drop(rx);
        let status = session.child.lock().ok().and_then(|mut slot| slot.take()).map(|mut child| {
            if client_gone {
                let _ = child.kill();
            }
            child.wait()
        });
        let _ = pump.join();
        let errors = errors.join().unwrap_or_default();
        // A run that ended well short of the hold still sends what it made.
        if !head && !held.is_empty() && status.as_ref().is_some_and(|status| status.as_ref().is_ok_and(|status| status.success())) {
            if send(stream, &held, &mut head)? {
                written += held.len() as u64;
            } else {
                client_gone = true;
            }
        }
        ended = format!("FFmpeg exited {}{}", status.as_ref().map_or("killed".to_string(), |status| format!("{status:?}")),
            if errors.trim().is_empty() { String::new() } else { format!(": {}", errors.trim().replace(&session.plan.url, "<source>")) });
        client_gone |= hung_up.load(Ordering::SeqCst);
        if head || client_gone || session.stopped.load(Ordering::SeqCst) || stalled.load(Ordering::SeqCst) {
            break;
        }
        failure = format!("{path:?} exited {}: {}", status.map_or("killed".to_string(), |status| format!("{status:?}")), errors.trim());
        warning!("TRANSCODE {} stream: {failure}", session.id);
        if session.silenced(&errors) {
            warning!("TRANSCODE {} stream: the live source has no audio now; silence stands in for it", session.id);
            plan = session.plan_now();
            paths.push_front(path);
            continue;
        }
        if paths.is_empty() {
            if let Some(converted) = session.force_next() {
                warning!("TRANSCODE {} stream failed on every path copying its {converted}: converting it, in case the source's codec changed", session.id);
                plan = session.plan_now();
                paths = ladder(&plan, &hardware).into();
            }
        }
    }
    if stalled.load(Ordering::SeqCst) {
        info!("TRANSCODE {} stream: the live source sent nothing for {} s, so the stream ends here", session.id, LIVE_STALL.as_secs());
    } else if head && !client_gone && !session.stopped.load(Ordering::SeqCst) {
        info!("TRANSCODE {} stream ended: {ended}", session.id);
    }
    streaming.store(false, Ordering::SeqCst);
    if head {
        // plexlab keeps an ended stream's session, listed `complete` and answering ping, until
        // its stop (`http_mkv_s1434.json`); the reaper ends it like any idle one.
        if let Ok(mut state) = session.state.lock() {
            state.finished = true;
        }
        if !client_gone {
            let _ = stream.write_all(b"0\r\n\r\n").and_then(|_| stream.flush());
        }
        info!("TRANSCODE {} stream ended after {written} bytes{}", session.id, if client_gone { ", the client gone" } else { "" });
        return Ok(written);
    }
    transcoder.stop_session(&session);
    if client_gone {
        info!("TRANSCODE {} stream ended before its first bytes, the client gone", session.id);
        return Ok(0);
    }
    error!("TRANSCODE {} stream failed on every path: {failure}", session.id);
    super::wire::write_enveloped(stream, &Response::error(500, "rex: transcode failed"), envelope, false)?;
    Ok(0)
}

/// The segment a request asked for, served once it exists, outside the runtime lock.
pub(crate) struct SegmentPlan {
    pub session: Arc<Session>,
    pub index: i64,
    /// The DASH representation; 0 for HLS.
    pub rep: usize,
    /// A DASH `header` rather than a numbered segment.
    pub header: bool,
    pub transcoder: Arc<Transcoder>,
}

/// Registered before index I/O so a stop or newer start invalidates this request.
pub(crate) struct DashStart {
    pub session: Arc<Session>,
    pub plan: Plan,
    pub transcoder: Arc<Transcoder>,
}

impl DashStart {
    /// Release only this request's session; a newer start may already own its id.
    pub fn cancel(&self, runtime: &mut Runtime) {
        if self.transcoder.stop_session(&self.session) {
            runtime.release_stream_admission(self.plan.account, &self.plan.playback);
        }
    }

    /// Read the source index outside the runtime lock before publishing its timing.
    pub fn fit(&mut self) -> Result<(), String> {
        self.plan.fit_copy_segments()
    }

    /// Called with the runtime lock held again, before another route can stop the launch.
    pub fn start(&mut self) -> Response {
        let pending = &self.session;
        let session = Session::new(&pending.id, self.plan.clone(), pending.dir.clone(), false);
        let mut sessions = self.transcoder.sessions.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !sessions.get(&pending.id).is_some_and(|held| Arc::ptr_eq(held, pending)) {
            return Response::error(404, "rex: session stopped or replaced");
        }
        // No child or segments exist yet; transfer the directory without deleting it.
        pending.stopped.store(true, Ordering::SeqCst);
        sessions.insert(session.id.clone(), Arc::clone(&session));
        drop(sessions);
        self.session = Arc::clone(&session);
        let manifest = session.plan.mpd(&session.id, session.started);
        self.transcoder.start_registered(&session);
        let mut response = Response::bytes(200, "application/dash+xml");
        response.body = manifest.into_bytes();
        response.headers.push(("Cache-Control".to_string(), "no-cache".to_string()));
        response
    }
}

impl Transcoder {
    /// The FFmpeg `REX_TRANSCODER` names; subtitle measuring reads audio with it too.
    pub(super) fn ffmpeg(&self) -> &std::path::Path {
        &self.ffmpeg
    }

    /// An FFmpeg command with rex's fontconfig file (`provide_fonts`), for every run that may
    /// draw text into the picture.
    pub(super) fn command(&self) -> Command {
        let mut command = Command::new(&self.ffmpeg);
        if let Some(fonts) = &self.fonts {
            command.env("FONTCONFIG_FILE", fonts);
        }
        command
    }

    /// `REX_TRANSCODER` (an FFmpeg binary, `off`, or unset to look for one: `find_ffmpeg`), `REX_TRANSCODE_DIR` (default: the system temp
    /// directory's `rex-transcode-<port>`, one per server, since a start clears it),
    /// `REX_TRANSCODE_HW` (`auto`, `vaapi`, `cuda`, `mediacodec`, `none`) and `REX_TRANSCODE_DEVICE`
    /// (default `/dev/dri/renderD128`).
    pub fn from_env(port: u16) -> Option<Arc<Self>> {
        let configured = std::env::var("REX_TRANSCODER").ok().filter(|path| !path.is_empty());
        let Some(ffmpeg) = find_ffmpeg(configured.as_deref(), &ffmpeg_places(), std::env::var_os("PATH")) else {
            if configured.is_some_and(|value| value.eq_ignore_ascii_case("off")) {
                info!("transcoder off: REX_TRANSCODER=off");
            } else {
                info!("transcoder off: no FFmpeg found; install jellyfin-ffmpeg (docs/setup.md, Transcoding) or set REX_TRANSCODER");
            }
            return None;
        };
        if configured.is_none() {
            info!("transcoder: found {} (REX_TRANSCODER picks another, REX_TRANSCODER=off turns conversion off)", ffmpeg.display());
        }
        let root = std::env::var("REX_TRANSCODE_DIR")
            .ok()
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join(format!("rex-transcode-{port}")));
        // Sessions do not survive a restart; neither do their segments or their FFmpegs.
        kill_leftovers(&root);
        let _ = std::fs::remove_dir_all(&root);
        if let Err(error) = std::fs::create_dir_all(&root) {
            error!("transcoder off: cannot create {}: {error}", root.display());
            return None;
        }
        let fonts = provide_fonts(&root);
        let transcoder = Arc::new(Self {
            ffmpeg,
            fonts,
            root,
            hardware: Mutex::new(Hardware::software()),
            sessions: Mutex::new(HashMap::new()),
            budgets: Mutex::new(HashMap::new()),
            starts: std::sync::atomic::AtomicU64::new(0),
        });
        let probing = Arc::clone(&transcoder);
        thread::spawn(move || {
            let found = probing.probe();
            info!(
                "transcoder: {} ({}), hardware {} encode={} tonemapx={} opencl_tonemap={} bounded_http={} alpha_subtitles={} hls_lenient={} hls_fmp4={} fills_timestamps={} decode=[{}]",
                probing.ffmpeg.display(),
                probing.root.display(),
                found.accel.name(),
                found.encode,
                found.tonemapx,
                found.opencl_tonemap,
                found.bounded_http,
                found.alpha_subtitles,
                found.hls_lenient,
                found.hls_fmp4,
                found.fills_timestamps,
                {
                    let mut names = found.decode.iter().cloned().collect::<Vec<_>>();
                    names.sort();
                    names.join(",")
                }
            );
            if !found.tonemapx {
                warning!(
                    "transcoder: {} is not jellyfin-ffmpeg: Dolby Vision profile 5 is not converted{}; jellyfin-ffmpeg does both",
                    probing.ffmpeg.display(),
                    if found.supports_tone_mapping() { "" } else { ", and no HDR is (no zscale)" }
                );
            }
            if let Some(major) = probing.version().filter(|major| *major < 5) {
                warning!("transcoder: FFmpeg {major} starts a far seek a segment early; use jellyfin-ffmpeg 8 or FFmpeg 5 and later");
            }
            if let Ok(mut hardware) = probing.hardware.lock() {
                *hardware = found;
            }
        });
        let reaping = Arc::clone(&transcoder);
        thread::spawn(move || loop {
            thread::sleep(Duration::from_secs(5));
            reaping.reap();
        });
        Some(transcoder)
    }

    pub fn hardware(&self) -> Hardware {
        self.hardware.lock().map(|hardware| hardware.clone()).unwrap_or_else(|_| Hardware::software())
    }

    pub(super) fn with_hardware<T>(&self, read: impl FnOnce(&Hardware) -> T) -> T {
        match self.hardware.lock() {
            Ok(hardware) => read(&hardware),
            Err(_) => read(&Hardware::software()),
        }
    }

    fn quiet(&self, args: &[String]) -> bool {
        let Ok(mut child) = self.command().args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else { return false };
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return status.success(),
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
                _ => { let _ = child.kill(); let _ = child.wait(); return false; }
            }
        }
    }

    /// Which device answers, and what it decodes: a frame encoded on it, and for each
    /// codec a clip encoded on the CPU decoded on it into device memory -- a decoder the
    /// device lacks makes FFmpeg fall back to software, and `hwdownload` then refuses
    /// the software frame, so a pass is a real hardware decode.
    /// The major version `-version` names (`ffmpeg version 4.4.2-0ubuntu0.22.04.1`, `n7.0`,
    /// `8.1.2-Jellyfin`); a git build (`N-127900-...`) names none.
    fn version(&self) -> Option<u32> {
        let output = Command::new(&self.ffmpeg).arg("-version").stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
        major_version(&String::from_utf8_lossy(&output.stdout))
    }

    fn probe(&self) -> Hardware {
        let mut found = self.probe_device();
        let filters = Command::new(&self.ffmpeg).args(["-hide_banner", "-filters"]).stdin(Stdio::null()).stderr(Stdio::null()).output();
        let filters = filters.map(|output| String::from_utf8_lossy(&output.stdout).to_string()).unwrap_or_default();
        found.tonemapx = filters.contains(" tonemapx ");
        found.filters = filters.lines().filter_map(|line| line.split_whitespace().nth(1).map(str::to_string)).collect();
        for (name, filter) in [("loudnorm", "loudnorm=I=-16:TP=-1.5:LRA=11"), ("dialoguenhance", "aformat=channel_layouts=stereo,dialoguenhance=enhance=2")] {
            if found.filters.contains(name) && !self.quiet(&["-v", "error", "-f", "lavfi", "-i", "sine=frequency=440:duration=0.2", "-af", filter, "-f", "null", "-"].map(str::to_string)) {
                found.filters.remove(name);
            }
        }
        // A frame tagged PQ tonemapped through OpenCL derived from the device: an OpenCL
        // runtime missing or refusing the device fails here, not in a viewer's session.
        if let (Accel::Vaapi(device), true) = (&found.accel, filters.contains(" tonemap_opencl ")) {
            let chain = format!("setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc,format=p010,hwupload,{OPENCL_TONEMAP}");
            found.opencl_tonemap = self.quiet(&[
                "-v", "error", "-init_hw_device", &format!("vaapi=va:{device}"), "-init_hw_device", "opencl=ocl@va",
                "-filter_hw_device", "va", "-f", "lavfi", "-i", "testsrc2=s=320x240:r=10", "-frames:v", "5",
                "-vf", &chain, "-c:v", "h264_vaapi", "-f", "null", "-",
            ].map(str::to_string));
        }
        // A subtitle drawn on a canvas and laid over a frame on the device, end to end.
        if let (Accel::Vaapi(device), true) = (&found.accel, filters.contains(" alphasrc ") && filters.contains(" overlay_vaapi ")) {
            let srt = self.root.join("probe.srt");
            if std::fs::write(&srt, "1\n00:00:00,000 --> 00:00:01,000\nrex\n").is_ok() {
                let graph = format!(
                    "[0:v]format=nv12,hwupload[main];alphasrc=s=320x240:r=10:start=0,format=yuva420p,subtitles=f='{}':alpha=1:sub2video=1,hwupload[sub];[main][sub]overlay_vaapi[v]",
                    filter_path(&srt.to_string_lossy())
                );
                found.alpha_subtitles = self.quiet(&[
                    "-v", "error", "-init_hw_device", &format!("vaapi=va:{device}"), "-filter_hw_device", "va",
                    "-f", "lavfi", "-i", "testsrc2=s=320x240:r=10", "-frames:v", "5", "-filter_complex", &graph,
                    "-map", "[v]", "-c:v", "h264_vaapi", "-f", "null", "-",
                ].map(str::to_string));
                let _ = std::fs::remove_file(&srt);
            }
        }
        // An FFmpeg too old for the option refuses to start with it, so ask first.
        found.hls_lenient = {
            let help = Command::new(&self.ffmpeg).args(["-hide_banner", "-h", "demuxer=hls"]).stdin(Stdio::null()).stderr(Stdio::null()).output();
            help.is_ok_and(|output| String::from_utf8_lossy(&output.stdout).contains("-extension_picky"))
        };
        found.hls_fmp4 = {
            let help = Command::new(&self.ffmpeg).args(["-hide_banner", "-h", "muxer=hls"]).stdin(Stdio::null()).stderr(Stdio::null()).output();
            help.is_ok_and(|output| String::from_utf8_lossy(&output.stdout).contains("-hls_segment_options"))
        };
        let options = Command::new(&self.ffmpeg).args(["-hide_banner", "-h", "long"]).stdin(Stdio::null()).stderr(Stdio::null()).output();
        let options = options.map(|output| String::from_utf8_lossy(&output.stdout).to_string()).unwrap_or_default();
        found.readrate = options.contains("-readrate ");
        found.readrate_burst = options.contains("-readrate_initial_burst");
        found.fills_timestamps = {
            let known = Command::new(&self.ffmpeg).args(["-hide_banner", "-bsfs"]).stdin(Stdio::null()).stderr(Stdio::null()).output();
            // `dts2pts` takes H.264 alone, which this FFmpeg may not encode: the rest is tried on audio.
            let setts = MISSING_TIMESTAMPS.replace(",dts2pts,", ",");
            known.is_ok_and(|output| String::from_utf8_lossy(&output.stdout).lines().any(|line| line.trim() == "dts2pts"))
                && self.quiet(&["-v", "error", "-f", "lavfi", "-i", "sine=duration=0.1", "-c:a", "pcm_s16le", "-bsf:a", &setts, "-f", "null", "-"].map(str::to_string))
        };
        found.bounded_http = cfg!(windows) && {
            let help = Command::new(&self.ffmpeg).args(["-hide_banner", "-h", "protocol=http"]).stdin(Stdio::null()).stderr(Stdio::null()).output();
            help.is_ok_and(|output| String::from_utf8_lossy(&output.stdout).contains("-request_size"))
        };
        found
    }

    fn probe_device(&self) -> Hardware {
        let wanted = std::env::var("REX_TRANSCODE_HW").unwrap_or_else(|_| "auto".to_string());
        let device = std::env::var("REX_TRANSCODE_DEVICE").unwrap_or_else(|_| "/dev/dri/renderD128".to_string());
        let strings = |items: &[&str]| items.iter().map(|item| item.to_string()).collect::<Vec<_>>();
        let mut candidates = Vec::new();
        if matches!(wanted.as_str(), "auto" | "vaapi") {
            candidates.push(Accel::Vaapi(device.clone()));
        }
        if matches!(wanted.as_str(), "auto" | "cuda" | "nvenc") {
            candidates.push(Accel::Cuda);
        }
        // An FFmpeg built without it refuses the encoder name at once, so asking costs nothing
        // where there is no MediaCodec.
        if matches!(wanted.as_str(), "auto" | "mediacodec") && self.quiet(&strings(&[
            "-v", "error", "-f", "lavfi", "-i", "testsrc2=s=320x240:r=10", "-frames:v", "5", "-vf", "format=yuv420p",
            "-c:v", "h264_mediacodec", "-ndk_codec", "1", "-f", "null", "-",
        ])) {
            candidates.push(Accel::MediaCodec);
        }
        for accel in candidates {
            if accel == Accel::MediaCodec {
                return Hardware { accel, decode: HashSet::new(), encode: true, ..Hardware::software() };
            }
            let (init, upload, encoder, hwaccel, out_format) = match &accel {
                Accel::Vaapi(device) => (format!("vaapi=hw:{device}"), "format=nv12,hwupload", "h264_vaapi", "vaapi", "vaapi"),
                Accel::Cuda => ("cuda=hw:0".to_string(), "format=nv12,hwupload_cuda", "h264_nvenc", "cuda", "cuda"),
                Accel::MediaCodec | Accel::None => continue,
            };
            let mut encode = strings(&["-v", "error", "-init_hw_device"]);
            encode.push(init.clone());
            encode.extend(strings(&["-filter_hw_device", "hw", "-f", "lavfi", "-i", "testsrc2=s=320x240:r=10", "-frames:v", "5", "-vf", upload, "-c:v", encoder, "-f", "null", "-"]));
            if !self.quiet(&encode) {
                continue;
            }
            let mut decode = HashSet::new();
            let samples: [(&str, &[&str]); 7] = [
                ("h264", &["-c:v", "libx264", "-pix_fmt", "yuv420p"]),
                ("h26410", &["-c:v", "libx264", "-pix_fmt", "yuv420p10le", "-profile:v", "high10"]),
                ("hevc", &["-c:v", "libx265", "-pix_fmt", "yuv420p", "-x265-params", "log-level=none"]),
                ("hevc10", &["-c:v", "libx265", "-pix_fmt", "yuv420p10le", "-x265-params", "log-level=none"]),
                ("vp9", &["-c:v", "libvpx-vp9", "-pix_fmt", "yuv420p", "-deadline", "realtime"]),
                ("av1", &["-c:v", "libsvtav1", "-pix_fmt", "yuv420p10le"]),
                ("mpeg2video", &["-c:v", "mpeg2video", "-pix_fmt", "yuv420p"]),
            ];
            for (key, codec) in samples {
                let sample = self.root.join(format!("probe-{key}.mkv"));
                let mut make = strings(&["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=320x240:r=10", "-frames:v", "10"]);
                make.extend(strings(codec));
                make.push(sample.to_string_lossy().to_string());
                if !self.quiet(&make) {
                    continue;
                }
                let download = if key.ends_with("10") || key == "av1" { "hwdownload,format=p010le" } else { "hwdownload,format=nv12" };
                let mut read = strings(&["-v", "error", "-init_hw_device"]);
                read.push(init.clone());
                read.extend(strings(&["-hwaccel", hwaccel, "-hwaccel_device", "hw", "-hwaccel_output_format", out_format, "-i"]));
                read.push(sample.to_string_lossy().to_string());
                read.extend(strings(&["-vf", download, "-f", "null", "-"]));
                if self.quiet(&read) {
                    // An AV1 sample is 10-bit; a device that decodes it decodes 8-bit too.
                    decode.insert(key.to_string());
                    if key == "av1" {
                        decode.insert("av110".to_string());
                    }
                }
                let _ = std::fs::remove_file(&sample);
            }
            let name = if accel == Accel::Cuda { self.nvenc_name() } else { None };
            return Hardware { accel, decode, encode: true, name, ..Hardware::software() };
        }
        Hardware::software()
    }

    /// NVENC names its GPUs only when it opens one itself (no `-init_hw_device`, CPU frames), and
    /// `-gpu list` prints them at the default level and stops (nvenc.c's `nvenc_check_device`,
    /// upstream and jellyfin-ffmpeg alike), so the exit is never a success.
    /// Bounded as `quiet` is: it opens the GPU, and a driver that hangs must not hold the probe.
    /// The log goes to a file beside the probe's samples, so a full pipe cannot stall it either.
    fn nvenc_name(&self) -> Option<String> {
        let log = self.root.join("probe-nvenc-gpus.log");
        let file = std::fs::File::create(&log).ok()?;
        let mut child = self.command()
            .args(["-hide_banner", "-f", "lavfi", "-i", "testsrc2=s=320x240:r=10", "-frames:v", "1", "-c:v", "h264_nvenc", "-gpu", "list", "-f", "null", "-"])
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(file).spawn().ok()?;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
                _ => { let _ = child.kill(); let _ = child.wait(); break; }
            }
        }
        let text = std::fs::read_to_string(&log).ok();
        let _ = std::fs::remove_file(&log);
        nvenc_gpu_name(&text?)
    }

    pub fn session(&self, id: &str) -> Option<Arc<Session>> {
        self.sessions.lock().ok()?.get(id).cloned()
    }

    pub fn sessions(&self) -> Vec<Arc<Session>> {
        let mut sessions = self
            .sessions
            .lock()
            .map(|sessions| sessions.values().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        sessions.sort_by(|a, b| a.started.total_cmp(&b.started));
        sessions
    }

    /// The live conversion a playback session is watching, if any.
    pub fn for_playback(&self, account: i64, playback: &str) -> Option<Arc<Session>> {
        self.sessions()
            .into_iter()
            .rev()
            .find(|session| session.plan.account == account && session.plan.playback == playback && !session.stopped.load(Ordering::SeqCst))
    }

    /// `start.m3u8`: a fresh session under the client's `session` id (a previous one of
    /// the same id is replaced), already running from segment 0.
    pub fn start(self: &Arc<Self>, id: &str, plan: Plan) -> Result<Arc<Session>, String> {
        let session = self.register(id, plan, false)?;
        self.start_registered(&session);
        Ok(session)
    }

    fn start_registered(self: &Arc<Self>, session: &Arc<Session>) {
        let first = if session.plan.protocol == Protocol::Dash && session.plan.live() { LIVE_DASH_FIRST } else { 0 };
        match session.plan.text_burn.clone() {
            Some(text) => {
                let transcoder = Arc::clone(self);
                let reading = Arc::clone(session);
                thread::spawn(move || transcoder.read_text(&reading, &text));
            }
            None => self.launch(session, first, None),
        }
    }

    /// A session under the client's `session` id, replacing an earlier one of that id, with
    /// nothing running yet: listed, pinged and stopped as any other.
    fn register(&self, id: &str, plan: Plan, preparing: bool) -> Result<Arc<Session>, String> {
        self.stop(id);
        // `.` is no character `sanitize` keeps, so no session's directory is a download's
        // (`download-<id>`).
        let dir = self.root.join(format!("{}.{}", sanitize(id), self.starts.fetch_add(1, Ordering::SeqCst)));
        std::fs::create_dir_all(&dir).map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
        let session = Session::new(id, plan, dir, preparing);
        self.sessions
            .lock()
            .map_err(|_| "transcoder lock poisoned".to_string())?
            .insert(id.to_string(), Arc::clone(&session));
        Ok(session)
    }

    /// `start` with `protocol=http`: the session `serve_stream` runs FFmpeg for, once the
    /// runtime lock is released.
    pub fn open_stream(self: &Arc<Self>, id: &str, plan: Plan, offset: i64) -> Result<StreamPlan, String> {
        Ok(StreamPlan { session: self.register(id, plan, false)?, offset, transcoder: Arc::clone(self) })
    }

    /// Convert beside the persistent destination, then publish with an atomic rename.
    pub fn convert_file(&self, output: &std::path::Path, plan: &Plan, cancel: &AtomicBool, progress: impl Fn(f64, u64, f64)) -> Result<PathBuf, String> {
        let parent = output.parent().ok_or("download output has no parent")?;
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        let dir = parent.join(format!(".rex-download-{}-{}", std::process::id(), self.starts.fetch_add(1, Ordering::SeqCst)));
        std::fs::create_dir(&dir).map_err(|error| error.to_string())?;
        let result = (|| {
            let hardware = self.hardware();
            let mut failure = "no conversion path".to_string();
            for path in ladder(plan, &hardware) {
                if cancel.load(Ordering::SeqCst) { return Err("cancelled".into()); }
                if let Some(sidecar) = &plan.sidecar {
                    std::fs::write(dir.join(sidecar.file_name()), &sidecar.content).map_err(|error| error.to_string())?;
                }
                if let Some(vobsub) = &plan.vobsub {
                    vobsub.write(&dir, plan.auth.as_deref())?;
                }
                let mut command = self.command();
                command.args(ffmpeg_args(plan, path, &hardware, 0, &dir)).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
                let mut child = spawn_tied(command).map_err(|error| format!("cannot start transcoder: {error}"))?;
                let (tx, rx) = std::sync::mpsc::channel();
                let stdout = child.stdout.take().ok_or("transcoder progress pipe unavailable")?;
                let reader = thread::spawn(move || {
                    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                        if tx.send(line).is_err() { break; }
                    }
                });
                let deadline = Instant::now() + Duration::from_secs(24 * 60 * 60);
                let (mut seconds, mut bytes, mut speed) = (0.0, 0, 0.0);
                loop {
                    if cancel.load(Ordering::SeqCst) || Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = reader.join();
                        return Err(if cancel.load(Ordering::SeqCst) { "cancelled" } else { "conversion deadline exceeded" }.into());
                    }
                    match rx.recv_timeout(Duration::from_millis(100)) {
                        Ok(line) => {
                            if let Some(value) = line.strip_prefix("out_time_us=") { seconds = value.parse::<f64>().map_or(seconds, |value| value / 1_000_000.0); }
                            else if let Some(value) = line.strip_prefix("total_size=") { bytes = value.parse().unwrap_or(bytes); }
                            else if let Some(value) = line.strip_prefix("speed=") { speed = value.trim_end_matches('x').parse().unwrap_or(speed); }
                            else if line.starts_with("progress=") { progress(seconds, bytes, speed); }
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
                let _ = reader.join();
                let status = child.wait().map_err(|error| error.to_string())?;
                if status.success() {
                    let partial = dir.join("media.mp4");
                    std::fs::File::open(&partial).and_then(|file| file.sync_all()).map_err(|error| error.to_string())?;
                    std::fs::rename(&partial, output).map_err(|error| error.to_string())?;
                    return Ok(output.to_path_buf());
                }
                failure = format!("{path:?} exited {status}");
            }
            Err(failure)
        })();
        let _ = std::fs::remove_dir_all(&dir);
        result
    }

    /// `stop` / `DELETE /transcode/sessions/{id}`: whether there was such a session.
    pub fn stop(&self, id: &str) -> bool {
        let removed = self.sessions.lock().ok().and_then(|mut sessions| sessions.remove(id));
        match removed {
            Some(session) => {
                Self::end(session);
                info!("TRANSCODE {id} stopped");
                true
            }
            None => false,
        }
    }

    /// Every conversion stopped and its FFmpeg reaped before the server exits: only Linux ties
    /// a child to its parent (`spawn_tied`), and on macOS and Windows a stopped rex left each
    /// FFmpeg reading its source into a deleted directory to the end of its title.
    pub fn stop_all(&self) {
        let sessions = self.sessions.lock().map(|mut sessions| sessions.drain().map(|(_, session)| session).collect::<Vec<_>>());
        for session in sessions.unwrap_or_default() {
            session.stopped.store(true, Ordering::SeqCst);
            session.kill_child();
        }
    }

    /// Stop `session` itself, not whatever holds its id now: the reaper found it idle, and a
    /// client resuming meanwhile may have started a new session on the same id.
    fn stop_session(&self, session: &Arc<Session>) -> bool {
        let removed = self.sessions.lock().ok().and_then(|mut sessions| {
            sessions.get(&session.id).is_some_and(|held| Arc::ptr_eq(held, session)).then(|| sessions.remove(&session.id)).flatten()
        });
        removed.map(Self::end).is_some()
    }

    /// The FFmpeg killed, reaped and its segments deleted off the caller's thread: a stop is
    /// answered inside the runtime lock, and a kill and a directory of minutes of segments
    /// held every other request behind it.
    fn end(session: Arc<Session>) {
        session.stopped.store(true, Ordering::SeqCst);
        let _ = thread::Builder::new().name("transcode-stop".to_string()).spawn(move || {
            session.kill_child();
            let _ = std::fs::remove_dir_all(&session.dir);
        });
    }

    pub fn stop_playback(&self, account: i64, playback: &str) {
        for session in self.sessions() {
            if session.plan.account == account && session.plan.playback == playback {
                self.stop(&session.id);
            }
        }
    }

    pub fn ping(&self, id: &str) -> bool {
        self.session(id).map(|session| session.touch()).is_some()
    }

    fn reap(&self) {
        for session in self.sessions() {
            let idle = session
                .state
                .lock()
                .ok()
                .and_then(|state| state.touched)
                .is_none_or(|touched| touched.elapsed() > IDLE);
            if idle && self.stop_session(&session) {
                info!("TRANSCODE {} idle, killed", session.id);
            }
        }
    }

    /// Read the burned embedded subtitle out of its release beside the run's segments, always
    /// the next unread line from the player's position, rewriting the file after each. The first
    /// run starts once the first minute from there is known; a run held at the end of what its
    /// file knows (`watch`) restarts once more is. A track already read this start is reused.
    /// One that cannot be read (no Cues for it, a source refusing ranges) lifts every hold and
    /// leaves the rest of the conversion without it.
    fn read_text(self: &Arc<Self>, session: &Arc<Session>, text: &TextBurn) {
        let file = session.dir.join(text.file_name());
        let digest = sha1::Sha1::digest(format!("{}#{}", session.plan.url, text.index).as_bytes());
        let cached = self.root.join("subtitles").join(format!("{}.{}", digest.iter().map(|byte| format!("{byte:02x}")).collect::<String>(), if text.ass { "ass" } else { "srt" }));
        let release = |session: &Arc<Session>| {
            if let Ok(mut cover) = session.cover.lock() {
                cover.unread = Some(BTreeMap::new());
            }
            self.relaunch(session, None);
        };
        if std::fs::copy(&cached, &file).is_ok() {
            release(session);
            return;
        }
        let plan = &session.plan;
        let Some(bucket) = self.budgets.lock().ok().map(|mut budgets| {
            Arc::clone(budgets.entry(plan.url.clone()).or_insert_with(|| Arc::new(Mutex::new((SUBTITLE_BURST, Instant::now())))))
        }) else {
            return;
        };
        let read = |offset: u64, length: usize| {
            loop {
                if session.stopped.load(Ordering::SeqCst) {
                    return Err("the session stopped".to_string());
                }
                let wait = {
                    let mut bucket = bucket.lock().unwrap_or_else(|poison| poison.into_inner());
                    bucket.0 = (bucket.0 + bucket.1.elapsed().as_secs_f64() * SUBTITLE_RATE).min(SUBTITLE_BURST);
                    bucket.1 = Instant::now();
                    if bucket.0 >= 1.0 {
                        bucket.0 -= 1.0;
                        break;
                    }
                    (1.0 - bucket.0) / SUBTITLE_RATE
                };
                thread::sleep(Duration::from_secs_f64(wait));
            }
            read_range(&plan.url, plan.auth.as_deref(), offset, length)
        };
        let begun = Instant::now();
        info!("TRANSCODE {} subtitle stream {}: reading it before the first run", session.id, text.index);
        let index = match super::mkvsubs::index(&read, text.index) {
            Ok(index) => index,
            Err(error) => {
                warning!("TRANSCODE {} cannot read subtitle stream {}, converting without it: {error}", session.id, text.index);
                release(session);
                return;
            }
        };
        if let Ok(mut cover) = session.cover.lock() {
            let mut unread = BTreeMap::new();
            for cue in &index.cues {
                *unread.entry(cue.start).or_insert(0) += 1;
            }
            cover.unread = Some(unread);
        }
        let length = plan.segment_seconds() as i64 * 1000;
        let mut pending: Vec<usize> = (0..index.cues.len()).collect();
        let (mut events, mut failed) = (Vec::new(), 0);
        while !pending.is_empty() {
            // Where the run is converting, and the lines a held run gave up on last.
            let Ok(position) = session.state.lock().map(|state| state.done.range(state.run_start..).next_back().map_or(state.run_start, |(key, _)| key + 1) * length) else { return };
            let wanted = session.cover.lock().map(|cover| cover.unread.clone()).unwrap_or_default();
            let unread = |cue: usize| wanted.as_ref().is_none_or(|unread| unread.contains_key(&index.cues[cue].start));
            let pick = pending
                .iter()
                .position(|&cue| index.cues[cue].start >= position && unread(cue))
                .or_else(|| pending.iter().position(|&cue| unread(cue)))
                .unwrap_or(0);
            let cue = &index.cues[pending.remove(pick)];
            let (more, more_failed, refused) = index.events(&read, std::slice::from_ref(cue));
            if session.stopped.load(Ordering::SeqCst) {
                return;
            }
            events.extend(more);
            events.sort_by_key(|event| event.start);
            failed += more_failed;
            if let Err(error) = std::fs::write(&file, index.render(&events)) {
                warning!("TRANSCODE {} cannot write its subtitle: {error}", session.id);
            }
            if refused {
                warning!("TRANSCODE {} subtitle stream {}: the source refused a read, carrying on with {} lines", session.id, text.index, events.len());
                // Not straight back at the source: each refused read counts toward zurg's hold.
                thread::sleep(Duration::from_secs(10));
                release(session);
                return;
            }
            let Ok(known) = session.cover.lock().map(|mut cover| {
                cover.read(cue.start);
                cover.limit(position)
            }) else {
                return;
            };
            // A held run is restarted by its own `watch`; the reader starts only the first: once it
            // knows the first minute, or after `FIRST_SUBTITLES_WAIT`, and the run holds where the
            // lines run out as later runs do. Round Two Time's ASS opening, read 3 lines a second,
            // held the first run past the player's 45 s with nothing logged (rex-fun, 2026-10-27).
            let enough = known.is_none_or(|limit| limit >= position + FIRST_SUBTITLES_MS) || begun.elapsed() >= FIRST_SUBTITLES_WAIT;
            if session.run.load(Ordering::SeqCst) == 0 && enough {
                info!("TRANSCODE {} subtitle stream {}: {} of {} cues from {}s read in {:.1}s", session.id, text.index, events.len(), index.cues.len(), position / 1000, begun.elapsed().as_secs_f64());
                self.relaunch(session, None);
            }
        }
        if let Ok(mut cover) = session.cover.lock() {
            cover.unread = Some(BTreeMap::new());
        }
        if failed == 0 && std::fs::create_dir_all(self.root.join("subtitles")).is_ok() {
            let _ = std::fs::write(&cached, index.render(&events));
        }
        info!("TRANSCODE {} subtitle stream {}: {} cues read, {failed} unreadable, in {:.1}s", session.id, text.index, events.len(), begun.elapsed().as_secs_f64());
        if session.run.load(Ordering::SeqCst) == 0 {
            self.relaunch(session, None);
        }
    }

    /// Restart the run from the first segment it has not finished, on its own path, so it
    /// reads the subtitle file as it now is; with no run yet, the first one.
    fn relaunch(self: &Arc<Self>, session: &Arc<Session>, run: Option<u64>) {
        if session.stopped.load(Ordering::SeqCst) {
            return;
        }
        let _launching = session.launching.lock();
        // A held run restarting itself yields to a seek that has started another meanwhile.
        if run.is_some_and(|run| session.run.load(Ordering::SeqCst) != run) {
            return;
        }
        let Ok((resume, path, finished)) = session.state.lock().map(|state| {
            let resume = state.done.range(state.run_start..).next_back().map_or(state.run_start, |(key, _)| key + 1);
            (resume, state.path, state.finished)
        }) else {
            return;
        };
        match path {
            None => self.launch(session, resume, None),
            Some(_) if finished => {}
            Some(path) => self.launch_on(session, resume, path),
        }
    }

    /// Start (or restart) ffmpeg at `start`, on the best path not yet failed.
    fn launch(self: &Arc<Self>, session: &Arc<Session>, start: i64, after: Option<Path>) {
        self.launch_with(session, start, after, None);
    }

    /// Restart on the same path, after the source failed the read.
    fn launch_on(self: &Arc<Self>, session: &Arc<Session>, start: i64, path: Path) {
        self.launch_with(session, start, None, Some(path));
    }

    fn launch_with(self: &Arc<Self>, session: &Arc<Session>, start: i64, after: Option<Path>, same: Option<Path>) {
        session.kill_child();
        let hardware = self.hardware();
        let plan = session.plan_now();
        let paths = ladder(&plan, &hardware);
        let path = match (same, after) {
            (Some(path), _) => path,
            (None, after) => match after {
            None => paths[0],
            Some(failed) => match paths.iter().position(|path| *path == failed) {
                Some(position) if position + 1 < paths.len() => paths[position + 1],
                _ => {
                    if let Some(stream) = session.force_next() {
                        warning!("TRANSCODE {} failed on every path copying its {stream}: converting it, in case the source's codec changed", session.id);
                        return self.launch_with(session, start, None, None);
                    }
                    if let Ok(mut state) = session.state.lock() {
                        state.error = true;
                    }
                    error!("TRANSCODE {} failed on every path", session.id);
                    return;
                }
            },
            },
        };
        // Before the arguments look for the subtitle file: the reader writes a line to the file
        // before it counts it read, so what this limit counts is in the file FFmpeg opens.
        if let Ok(mut cover) = session.cover.lock() {
            cover.run_limit = cover.limit(start * session.plan.segment_seconds() as i64 * 1000);
        }
        if let Some(sidecar) = &session.plan.sidecar {
            if let Err(err) = std::fs::write(session.dir.join(sidecar.file_name()), &sidecar.content) {
                warning!("TRANSCODE {} cannot write its subtitle: {err}", session.id);
            }
        }
        if let Some(Err(err)) = session.plan.vobsub.as_ref().map(|vobsub| vobsub.write(&session.dir, session.plan.auth.as_deref())) {
            warning!("TRANSCODE {} cannot read its VobSub: {err}", session.id);
        }
        let run = session.run.fetch_add(1, Ordering::SeqCst) + 1;
        // The run names its soft subtitle file (`soft_subtitle_file`), so it is counted first.
        let args = ffmpeg_run_args(&plan, path, &hardware, start, run, &session.dir);
        debug!(
            "TRANSCODE {} run {run}: {}",
            session.id,
            args.iter()
                .map(|arg| if arg.starts_with("Authorization:") { "Authorization: <redacted>".to_string() } else if arg == &session.plan.url { "<source>".into() } else { arg.clone() })
                .collect::<Vec<_>>()
                .join(" ")
        );
        if let Ok(mut state) = session.state.lock() {
            state.run_start = start;
            state.served = false;
            state.path = Some(path);
            state.paused = false;
            state.held = false;
            state.finished = false;
            state.exited = None;
            state.error = false;
            state.speed = 0.0;
            // A restart's segments replace whatever the earlier run left from `start` on,
            // and the segment a killed run was still writing is not a segment.
            state.done.retain(|index, _| *index < start);
            match session.plan.protocol {
                Protocol::Hls | Protocol::File | Protocol::Http => {
                    if let Ok(entries) = std::fs::read_dir(&session.dir) {
                        for entry in entries.flatten() {
                            let name = entry.file_name().to_string_lossy().to_string();
                            let index = name.strip_suffix(".ts").and_then(|stem| stem.parse::<i64>().ok());
                            if index.is_some_and(|index| !state.done.contains_key(&index)) {
                                let _ = std::fs::remove_file(entry.path());
                            }
                        }
                    }
                }
                Protocol::Dash => {
                    let fresh = session.run_dir(start);
                    let _ = std::fs::remove_dir_all(&fresh);
                    let _ = std::fs::create_dir_all(&fresh);
                }
            }
        }
        let mut command = self.command();
        command.args(&args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = match spawn_tied(command) {
            Ok(child) => child,
            Err(error) => {
                error!("TRANSCODE {} cannot start {}: {error}", session.id, self.ffmpeg.display());
                if let Ok(mut state) = session.state.lock() {
                    state.error = true;
                }
                return;
            }
        };
        info!(
            "TRANSCODE {} run {run} from segment {start} on {:?} ({})",
            session.id,
            path,
            hardware.accel.name()
        );
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        if let Ok(mut slot) = session.child.lock() {
            // Two restarts racing each kill the old child and then store their own; the
            // one stored first must not be left running unowned.
            if let Some(mut older) = slot.replace(child) {
                crate::platform::resume(older.id());
                let _ = older.kill();
                let _ = older.wait();
            }
        }
        if let Some(stdout) = stdout {
            let watched = Arc::clone(session);
            thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if watched.run.load(Ordering::SeqCst) != run {
                        break;
                    }
                    if let Some(speed) = line.strip_prefix("speed=") {
                        if let Ok(speed) = speed.trim().trim_end_matches('x').parse::<f64>() {
                            if let Ok(mut state) = watched.state.lock() {
                                state.speed = speed;
                            }
                        }
                    } else if let Some(time) = line.strip_prefix("out_time_us=") {
                        if let Ok(micros) = time.trim().parse::<i64>() {
                            if let Ok(mut state) = watched.state.lock() {
                                state.out_seconds = micros as f64 / 1_000_000.0;
                            }
                        }
                    }
                }
            });
        }
        let (send, errors) = std::sync::mpsc::channel();
        if let Some(stderr) = stderr {
            thread::spawn(move || {
                let mut text = String::new();
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    if text.len() < 4000 {
                        text.push_str(&line);
                        text.push('\n');
                    }
                }
                let _ = send.send(text);
            });
        }
        let transcoder = Arc::clone(self);
        let watched = Arc::clone(session);
        thread::spawn(move || transcoder.watch(watched, run, start, path, errors));
    }

    /// One run's monitor: notes each segment as the next one opens, throttles, and on an
    /// early failure moves the session down the ladder.
    fn watch(self: Arc<Self>, session: Arc<Session>, run: u64, start: i64, path: Path, errors: std::sync::mpsc::Receiver<String>) {
        let length = session.plan.segment_seconds() as f64;
        let duration = session.plan.duration_ms as f64 / 1000.0;
        let end = if session.plan.live() { f64::INFINITY } else { duration.max(length) };
        let span = |index: i64| (index as f64 * length, ((index + 1) as f64 * length).min(end), start);
        // The segment FFmpeg is writing: finished once the one after it opens. FFmpeg's DASH muxer
        // writes each into `.tmp` and renames it when it is done, so there a segment's own file
        // says so: waiting on the next one's held every live DASH segment one segment's length
        // (chunk 1 renamed 0.25 s after start.mpd, served at 4.1 s; probes/shaka_live_dash.py).
        let done_at = |index: i64| if session.plan.protocol == Protocol::Dash { index } else { index + 1 };
        let mut next = start;
        let mut progressed = Instant::now();
        // A slot fitted to the index (`fit_copy_gap`, the only way a DASH copy gets a
        // `segment_length`) already holds every keyframe gap, so its chunks need no late check
        // and are served as they close: the check held each one back until the next had
        // closed too, a whole slot of media before the first frame (24 s on the test rig's
        // 61 s slots, where the chunk itself was done at 14 s; 2026-11-07).
        let copied_dash = session.plan.protocol == Protocol::Dash && session.plan.segment_length.is_none()
            && session.plan_now().video.is_some_and(|video| video.copy);
        // Since when the player has been waiting on this run's subtitle hold.
        let mut waited: Option<Instant> = None;
        loop {
            thread::sleep(Duration::from_millis(30));
            if session.stopped.load(Ordering::SeqCst) || session.run.load(Ordering::SeqCst) != run {
                return;
            }
            // Before the segments: a run that has exited has written every chunk it will.
            let exited = session
                .child
                .lock()
                .ok()
                .and_then(|mut child| child.as_mut().and_then(|process| process.try_wait().ok().flatten()))
                .map(|status| status.code().unwrap_or(-1));
            // A recorded file's copied chunk is served once the one after it is checked too: a
            // player has the first segment before a remux read from a debrid source cuts the
            // second, and an 8 s gap shows only there. CI's gop8.mkv was converted from segment 1
            // after its copied segment 0 had gone to FFmpeg's DASH reader, which kept the copy's
            // header and read 24 s of 30 (2026-10-27). A live chunk is served at once.
            let ahead = i64::from(copied_dash && !session.plan.live() && exited.is_none());
            while session.opened(done_at(next) + ahead, start) {
                // A copied video's chunk is checked before it is served (a remux runs far ahead of
                // the player): one that runs past the next slot's end leaves the one after it a slot
                // late, so the conversion starts at this one, and a file's first long gap is known
                // before any of it is served.
                let late = (next..=next + ahead).filter(|_| copied_dash).find(|&chunk| {
                    let mut head = Vec::new();
                    let _ = std::fs::File::open(session.segment_file(chunk, 0, start)).and_then(|file| file.take(1024).read_to_end(&mut head));
                    chunk_end(&head).is_some_and(|end| end >= (chunk + 2) as f64 * length - 0.05)
                });
                if let Some(late) = late {
                    if let Ok(mut forced) = session.forced.lock() {
                        forced.1 = true;
                    }
                    // Nothing of this run played yet (a file's opening, as a remux runs ahead):
                    // the conversion takes the run from its start, so no player gets a copied
                    // segment and a converted one, each with its own header.
                    // Decided under the lock a request takes to find a segment, and this run's
                    // segments dropped there, so none is read as its files go.
                    let from = session.state.lock().map(|mut state| if state.served { next } else {
                        state.done.retain(|index, _| *index < start);
                        start
                    }).unwrap_or(next);
                    warning!(
                        "TRANSCODE {} run {run}: the copied video cuts only on keyframes further apart than the {} s segments (its chunk for segment {late} runs a segment past its own); converting it from segment {from}",
                        session.id, length
                    );
                    if session.run.load(Ordering::SeqCst) == run && !session.stopped.load(Ordering::SeqCst) {
                        self.launch(&session, from, None);
                    }
                    return;
                }
                if let Ok(mut state) = session.state.lock() {
                    state.done.insert(next, span(next));
                    state.input_retries = 0;
                    state.live_restarts = 0;
                }
                next += 1;
                progressed = Instant::now();
            }
            // A DASH remux numbers its segments on a fixed template, and copied video cuts only on
            // the source's keyframes: one gap wider than a segment merges two template slots into
            // one chunk and numbers every later chunk a segment early. Digi Sport 4's keyframes are
            // 10 s apart (live, 1/14.m4s a 500 at +87 s), and 12 of 33 files sampled on rex-fun
            // have a gap over 5 s (2026-10-27): the check is in the loop above, as each chunk is
            // done.
            // A live source that stops sending holds FFmpeg on its playlist with nothing out, and
            // one that ends or errors ends the run: either way the channel goes on, so the run is
            // started again at the live edge, numbered on from the segment it was writing.
            let paused = session.state.lock().map(|state| state.paused || state.held).unwrap_or(false);
            let live_stalled = session.plan.live() && !paused && progressed.elapsed() > LIVE_STALL;
            // A process exit can precede its last stderr read. The live DASH
            // missing-audio case then tried converting both streams instead of
            // adding silence. Bound the wait if a wrapper keeps the pipe open.
            let detail = if exited.is_some_and(|code| code != 0 || session.plan.live()) {
                let text = errors.recv_timeout(Duration::from_secs(2)).unwrap_or_default();
                if session.stopped.load(Ordering::SeqCst) || session.run.load(Ordering::SeqCst) != run {
                    return;
                }
                let mut text = text.trim().replace(&session.plan.url, "<source>");
                if let Some(auth) = &session.plan.auth { text = text.replace(auth, "<redacted>"); }
                text
            } else {
                String::new()
            };
            // A scheduled channel's run ends on the segment boundary after its clip (`-t`): its
            // last segment is whole, so it is kept, and the next clip's run starts after it. The
            // live restart below would make that segment again from the same clip, for ever.
            // One rule for every end, since each programme is a run's end: a one-segment run (a few
            // seconds of filler) confirms none of its segments before it exits, and a DASH run has
            // counted its last chunk already, so `next` is whichever comes after what was made.
            if let (Some(playout), Some(code)) = (session.plan.playout.as_ref(), exited) {
                let whole = session.opened(next, start) && (code == 0 || session.plan.protocol == Protocol::Dash);
                let made = next > start || whole;
                let input = ["Error opening input", "Server returned", "Connection reset", "Invalid data", "No such file", "Connection refused"]
                    .iter().any(|sign| detail.contains(sign));
                if code != 0 && !made && !input && path != Path::Software {
                    // The encoder, not the file: the ladder's.
                    warning!("TRANSCODE {} run {run} on {path:?} exited {code}: {detail}", session.id);
                    self.launch(&session, start, Some(path));
                    return;
                }
                let from = match (code, whole) {
                    (0, true) => next + 1,
                    (0, false) if made => next,
                    // Nothing read, or the file failed: the rest of its time is black.
                    _ => {
                        playout.fail(next, length as i64);
                        warning!("TRANSCODE {} run {run}: its file could not be read ({}); black until the next programme",
                                 session.id, if code == 0 { "nothing came out".to_string() } else { format!("FFmpeg exited {code}: {detail}") });
                        next
                    }
                };
                let again = session.state.lock().map(|mut state| {
                    if whole {
                        state.done.insert(next, span(next));
                    }
                    state.live_restarts = if code == 0 && made { 0 } else { state.live_restarts + 1 };
                    state.live_restarts <= LIVE_RESTARTS
                }).unwrap_or(false);
                if !again {
                    if let Ok(mut state) = session.state.lock() {
                        state.error = true;
                    }
                    error!("TRANSCODE {} run {run}: {LIVE_RESTARTS} runs in a row made nothing; giving up", session.id);
                    return;
                }
                info!("TRANSCODE {} run {run}: its programme ends at segment {next}; the next from {from}", session.id);
                if session.run.load(Ordering::SeqCst) == run && !session.stopped.load(Ordering::SeqCst) {
                    self.launch_on(&session, from, path);
                }
                return;
            }
            // A run that fails before any segment is not the channel going on: that is the
            // ladder's, and a stale copy's (`force_next`).
            if session.plan.live() && ((exited.is_some() && next > start) || (exited.is_none() && live_stalled)) {
                let why = match exited {
                    Some(code) => {
                        format!("FFmpeg exited {code}{}", if detail.is_empty() { String::new() } else { format!(": {detail}") })
                    }
                    None => format!("the source sent nothing for {} s", LIVE_STALL.as_secs()),
                };
                let again = session.state.lock().map(|mut state| {
                    state.live_restarts += 1;
                    state.live_restarts <= LIVE_RESTARTS
                }).unwrap_or(false);
                if !again {
                    if let Ok(mut state) = session.state.lock() {
                        state.error = true;
                    }
                    error!("TRANSCODE {} run {run} on {path:?}: {why}, {LIVE_RESTARTS} restarts brought nothing new; giving up", session.id);
                    return;
                }
                // A DASH player asks by the clock its MPD set (`mpd`), not by what was made: after a
                // source's stops a run numbered on from `next` made each segment long after it was
                // asked for, and the player jumped ahead to segments it waited 20-30 s on (Star
                // Sports Select 2, rex-fun 2026-10-27). So a live DASH run starts again where the
                // clock is; HLS players read the playlist and are taken on from `next`.
                let edge = if session.plan.protocol == Protocol::Dash {
                    LIVE_DASH_FIRST + ((now_seconds() - session.started) / length).floor() as i64
                } else {
                    next
                };
                let from = next.max(edge);
                warning!("TRANSCODE {} run {run} on {path:?}: {why}; starting again at the live edge from segment {from}", session.id);
                // The source's own audio again, if it has it back.
                session.silent.store(false, Ordering::SeqCst);
                if session.run.load(Ordering::SeqCst) == run && !session.stopped.load(Ordering::SeqCst) {
                    self.launch_on(&session, from, path);
                }
                return;
            }
            if let Some(code) = exited {
                if code == 0 {
                    if let Ok(mut state) = session.state.lock() {
                        if session.opened(next, start) {
                            state.done.insert(next, span(next));
                        }
                        state.exited = Some(0);
                        state.finished = true;
                    }
                    info!("TRANSCODE {} run {run} finished at segment {next}", session.id);
                    return;
                }
                let produced = next > start;
                error!("TRANSCODE {} run {run} on {path:?} exited {code}: {detail}", session.id);
                if let Ok(mut state) = session.state.lock() {
                    state.exited = Some(code);
                }
                if session.silenced(&detail) {
                    warning!("TRANSCODE {} run {run}: the live source has no audio now; silence stands in for it until a restart", session.id);
                    if session.run.load(Ordering::SeqCst) == run && !session.stopped.load(Ordering::SeqCst) {
                        self.launch_on(&session, start, path);
                    }
                    return;
                }
                // The source refusing or dropping the read says nothing about the encoder:
                // retry the same path after a pause instead of falling down the ladder.
                let input = detail.contains("Error opening input") || detail.contains("Server returned") || detail.contains("Connection reset");
                let retry = input
                    && session.state.lock().map(|mut state| {
                        state.input_retries += 1;
                        state.input_retries <= 3
                    }).unwrap_or(false);
                if retry {
                    thread::sleep(Duration::from_secs(1));
                    if session.run.load(Ordering::SeqCst) == run && !session.stopped.load(Ordering::SeqCst) {
                        let resume = session.state.lock().map(|state| state.done.range(start..).next_back().map_or(start, |(key, _)| key + 1)).unwrap_or(start);
                        self.launch_on(&session, resume, path);
                    }
                } else if !produced {
                    // Nothing came out of this path; the next one down may do better.
                    self.launch(&session, start, Some(path));
                } else if let Ok(mut state) = session.state.lock() {
                    state.error = true;
                }
                return;
            }
            // A run burning a subtitle stops where its file stops knowing the lines, and restarts
            // there once the reader knows enough more: a little when the player waits on it.
            let at = (next as f64 * length * 1000.0) as i64;
            let (limit, known) = session.cover.lock().map(|cover| (cover.run_limit, cover.limit(at))).unwrap_or((None, None));
            if let Some(limit) = limit.filter(|limit| ((next + 1) as f64 * length * 1000.0) as i64 > *limit) {
                let (waiting, request, first) = match session.state.lock() {
                    // A seek has claimed the session for a run of its own.
                    Ok(state) if state.run_start != start => return,
                    Ok(mut state) => {
                        let first = !state.held;
                        state.held = true;
                        // Waiting: within the short advance of the hold, so about to stall on it.
                        let near = (WAITING_ADVANCE_MS as f64 / 1000.0 / length) as i64;
                        (state.last_request.is_some_and(|request| request + near >= next), state.last_request, first)
                    }
                    Err(_) => continue,
                };
                if first {
                    // Stopped, not paused: a paused FFmpeg's read of the source was closed under it
                    // while it waited ("File ended prematurely" 33 s into a hold on rex-fun), and its
                    // death read as the path failing, which moved the session to the CPU.
                    session.kill_child();
                    info!("TRANSCODE {} run {run} held at segment {next}: its subtitle file knows the lines to {}s", session.id, limit / 1000);
                }
                let advance = if waiting { WAITING_ADVANCE_MS } else { AHEAD_ADVANCE_MS };
                let since = *waited.get_or_insert_with(Instant::now);
                if !waiting {
                    waited = None;
                } else if since.elapsed() >= HOLD_WAIT && known.is_some_and(|known| known < at + advance) {
                    let skipped = session.cover.lock().map(|mut cover| cover.skip(at, at + advance)).unwrap_or(0);
                    warning!("TRANSCODE {} run {run} gives up {skipped} unread lines at segment {next}: the player waited {:.0}s", session.id, since.elapsed().as_secs_f64());
                    self.relaunch(&session, Some(run));
                    return;
                }
                if known.is_none_or(|known| known >= at + advance) {
                    info!(
                        "TRANSCODE {} run {run} resumes at segment {next}: lines known to {}, the player at {request:?}",
                        session.id,
                        known.map_or("the end".to_string(), |known| format!("{}s", known / 1000))
                    );
                    self.relaunch(&session, Some(run));
                    return;
                }
                continue;
            }
            // Throttle on how far production runs ahead of the player.
            let (ahead, paused) = match session.state.lock() {
                Ok(state) => {
                    let player = state.last_request.unwrap_or(start) as f64 * length;
                    let produced = state.done.values().next_back().map_or(start as f64 * length, |range| range.1);
                    (produced - player, state.paused)
                }
                Err(_) => continue,
            };
            if !paused && ahead > THROTTLE_AHEAD {
                session.set_paused(true);
                if let Ok(mut state) = session.state.lock() {
                    state.paused = true;
                }
            } else if paused && ahead < RESUME_AHEAD {
                session.set_paused(false);
                if let Ok(mut state) = session.state.lock() {
                    state.paused = false;
                }
            }
        }
    }

    /// The bytes of segment `index` (of DASH representation `rep`), waiting for ffmpeg to
    /// finish it; a request far from what is being produced restarts ffmpeg there. A DASH
    /// segment is served as the reference serves it: its run's init, then the fragment.
    pub fn segment(self: &Arc<Self>, session: &Arc<Session>, index: i64, rep: usize) -> Result<(Vec<u8>, std::fs::File), u16> {
        if index < 0 || index >= session.plan.segment_count() || rep >= session.plan.representations().max(1) {
            return Err(404);
        }
        session.touch();
        let length = session.plan.segment_seconds() as f64;
        let deadline = Instant::now() + Duration::from_secs(45);
        let ticket = match session.state.lock() {
            Ok(mut state) => {
                state.requests += 1;
                state.last_request = Some(index);
                state.requests
            }
            Err(_) => return Err(500),
        };
        let mut restarted = false;
        loop {
            let mut restart = false;
            let (ready, error) = match session.state.lock() {
                Ok(mut state) => {
                    // Old segments behind the player go, so a long play keeps a bounded
                    // footprint on disk.
                    let floor = (index as f64 - KEEP_BEHIND / length).floor() as i64;
                    let stale = state.done.range(..floor).map(|(key, range)| (*key, range.2)).collect::<Vec<_>>();
                    for (key, run) in stale {
                        state.done.remove(&key);
                        session.remove_segment(key, run);
                    }
                    let ready = state.done.get(&index).map(|range| range.2);
                    // Under the lock that finds it: a switch deciding on `served` meanwhile would
                    // delete the file this request is about to read (a 500 for gop8.mkv's segment 0).
                    state.served |= ready == Some(state.run_start);
                    if ready.is_none() && !state.error && !session.stopped.load(Ordering::SeqCst) {
                        // How far THIS run has got; earlier runs' leftovers say nothing.
                        let highest = state.done.range(state.run_start..).next_back().map_or(state.run_start - 1, |(key, _)| *key);
                        if session.plan.live() {
                            // Behind the run (deleted) or after the channel ended: gone. Ahead:
                            // it is made when the broadcast gets there, so wait for it.
                            if index < state.run_start || state.finished {
                                return Err(404);
                            }
                        } else if index < state.run_start || index > highest + SEEK_GAP || state.finished {
                            // Only the newest request moves FFmpeg, and only once. A request
                            // the player has since left behind (it seeked elsewhere) gives up:
                            // two of them restarting in turn at their own positions was a
                            // loop (3 531 restarts in seconds on the test host, until zurg
                            // 5xx'd).
                            if state.requests != ticket || restarted {
                                if state.requests != ticket {
                                    return Err(404);
                                }
                            } else {
                                info!("TRANSCODE {} seek to segment {index} (run from {}, produced to {highest})", session.id, state.run_start);
                                // Claimed under the lock, so the other representation's request
                                // for the same segment waits for this restart.
                                state.run_start = index;
                                state.seek = ticket;
                                state.finished = false;
                                state.input_retries = 0;
                                restart = true;
                            }
                        }
                    }
                    (ready, state.error)
                }
                Err(_) => return Err(500),
            };
            if let Some(run) = ready {
                // Open before cleanup can unlink the run, without loading its media.
                let fragment = std::fs::File::open(session.segment_file(index, rep, run)).map_err(|_| 500u16)?;
                let init = if session.plan.protocol == Protocol::Dash {
                    std::fs::read(session.init_file(rep, run)).map_err(|_| 500u16)?
                } else { Vec::new() };
                return Ok((init, fragment));
            }
            if session.stopped.load(Ordering::SeqCst) {
                return Err(404);
            }
            if error {
                return Err(500);
            }
            if restart {
                restarted = true;
                // The claim above is made under the lock, the launch after it. On the Windows
                // runner killing the old FFmpeg took long enough that a newer seek claimed and
                // launched in between, and this older launch then replaced it: the newest
                // request waited on a run that was gone (CI 2026-10-18). Launches go one at a
                // time, and one a newer seek has overtaken is dropped.
                let _launching = session.launching.lock();
                if session.state.lock().is_ok_and(|state| state.seek == ticket) {
                    self.launch(session, index, None);
                }
            } else if session.throttled() {
                if let Ok(mut state) = session.state.lock() {
                    if !state.held {
                        session.set_paused(false);
                        state.paused = false;
                    }
                }
            }
            if Instant::now() > deadline {
                // Say why the player is let down: a run never started was silent (rex-fun,
                // 2026-10-27: an ASS track's opening read for minutes before the first run).
                let why = match session.run.load(Ordering::SeqCst) {
                    0 if session.plan.text_burn.is_some() => "no run has started: its subtitle stream is still being read".to_string(),
                    0 => "no run has started".to_string(),
                    run => format!("run {run} has not made it"),
                };
                warning!("TRANSCODE {} segment {index} waited 45 s and failed: {why}", session.id);
                return Err(500);
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    /// A DASH representation's `header`: the init the current run wrote.
    pub fn header(&self, session: &Arc<Session>, rep: usize) -> Result<Vec<u8>, u16> {
        if rep >= session.plan.representations().max(1) {
            return Err(404);
        }
        session.touch();
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            // The init is complete once its run has finished a segment -- not once that
            // run's FIRST fragment exists: the player re-fetches the header on every seek,
            // long after the first fragments were pruned behind it (that hung the seek). Done, not
            // merely written: a copied video's chunk is done once `watch` has checked it, and a run
            // that fails that is replaced by a conversion whose header differs. Counted served
            // under that lock, as a segment is.
            let (run, ready) = session
                .state
                .lock()
                .map(|mut state| {
                    let ready = state.done.values().any(|range| range.2 == state.run_start);
                    state.served |= ready;
                    (state.run_start, ready)
                })
                .map_err(|_| 500u16)?;
            let path = session.init_file(rep, run);
            if path.exists() && ready {
                return std::fs::read(path).map_err(|_| 500);
            }
            if session.stopped.load(Ordering::SeqCst) {
                return Err(404);
            }
            if session.errored() || Instant::now() > deadline {
                return Err(500);
            }
            thread::sleep(Duration::from_millis(25));
        }
    }
}

/// A file path as a filter option takes it: quoted, so only `:` needs escaping.
fn filter_path(path: &str) -> String {
    path.replace('\\', "/").replace(':', "\\:").replace('\'', "")
}

/// `length` bytes of a source's file from `offset`, as `mkvsubs` reads a subtitle track.
pub(super) fn read_range(url: &str, auth: Option<&str>, offset: u64, length: usize) -> Result<Vec<u8>, String> {
    read_range_with_timeout(url, auth, offset, length, Duration::from_secs(30))
}

fn read_range_with_timeout(url: &str, auth: Option<&str>, offset: u64, length: usize, timeout: Duration) -> Result<Vec<u8>, String> {
    let deadline = Instant::now() + timeout;
    let mut headers = vec![
        ("User-Agent", super::upstream::UPSTREAM_UA.to_string()),
        ("Range", format!("bytes={offset}-{}", offset + length.max(1) as u64 - 1)),
    ];
    if let Some(auth) = auth {
        headers.push(("Authorization", auth.to_string()));
    }
    let mut response = super::upstream::open("GET", url, &headers, b"", timeout)?;
    // A source that ignores Range would answer the whole release.
    if response.status != 206 {
        return Err(format!("the source answered {} to a range", response.status));
    }
    response.read_body_until(length + 1024, deadline)
}

/// Spawn FFmpeg so it dies with rex. On Linux the child asks for SIGKILL when its parent
/// goes (`PR_SET_PDEATHSIG`), which fires when the spawning THREAD exits -- so every
/// child is spawned from one thread that lives as long as the process, never from the
/// request thread that asked for it (measured: a killed rex left a conversion running an
/// hour, reading from zurg into a deleted directory).
pub(super) fn spawn_tied(command: Command) -> std::io::Result<Child> {
    use std::sync::mpsc;
    type Job = (Command, mpsc::Sender<std::io::Result<Child>>);
    static SPAWNER: OnceLock<Mutex<mpsc::Sender<Job>>> = OnceLock::new();
    let sender = SPAWNER.get_or_init(|| {
        let (sender, receiver) = mpsc::channel::<Job>();
        thread::spawn(move || {
            for (mut command, reply) in receiver {
                // Android's Bionic has the same prctl: an app's rex killed by the system must
                // not leave its conversions running.
                #[cfg(any(target_os = "linux", target_os = "android"))]
                unsafe {
                    use std::os::unix::process::CommandExt;
                    command.pre_exec(|| {
                        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                        Ok(())
                    });
                }
                let _ = reply.send(command.spawn());
            }
        });
        Mutex::new(sender)
    });
    let (reply, answer) = mpsc::channel();
    sender
        .lock()
        .map_err(|_| std::io::Error::other("spawner lock poisoned"))?
        .send((command, reply))
        .map_err(|_| std::io::Error::other("spawner gone"))?;
    answer.recv().map_err(|_| std::io::Error::other("spawner gone"))?
}

/// FFmpeg processes a previous rex left running in `root` (killed before the tie above
/// existed, or by a signal that skipped it): every process of ours whose command line
/// names the transcode directory.
fn major_version(text: &str) -> Option<u32> {
    let word = text.split_whitespace().skip_while(|word| *word != "version").nth(1)?;
    word.trim_start_matches('n').split(['.', '-']).next()?.parse().ok()
}

/// GPU #0's name in NVENC's device list, the device `cuda=hw:0` opens:
/// `[h264_nvenc @ 0x...] [ GPU #0 - < NVIDIA GeForce RTX 3090 > has Compute SM 8.6 ]`.
fn nvenc_gpu_name(log: &str) -> Option<String> {
    let name = log.split_once("[ GPU #0 - < ")?.1.split_once(" > has Compute")?.0.trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// Where an FFmpeg is looked for when `REX_TRANSCODER` names none, best first: jellyfin-ffmpeg's
/// Linux package, a portable build unpacked into rex's folder as `ffmpeg/`, and Jellyfin's own
/// server installs on Windows and macOS. `find_ffmpeg` then tries PATH's.
fn ffmpeg_places() -> Vec<PathBuf> {
    let name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    let mut places = vec![PathBuf::from("/usr/lib/jellyfin-ffmpeg/ffmpeg")];
    if let Some(folder) = std::env::current_exe().ok().and_then(|exe| crate::catalog_tool::install_folder(&exe)) {
        places.push(folder.join("ffmpeg").join(name));
    }
    places.push(PathBuf::from(r"C:\Program Files\Jellyfin\Server\ffmpeg.exe"));
    places.push(PathBuf::from("/Applications/Jellyfin.app/Contents/MacOS/ffmpeg"));
    places
}

/// `REX_TRANSCODER` when it names one (`off` is none at all), else the first of `places` that
/// exists, else `ffmpeg` on `path`.
fn find_ffmpeg(configured: Option<&str>, places: &[PathBuf], path: Option<std::ffi::OsString>) -> Option<PathBuf> {
    if let Some(configured) = configured {
        return (!configured.eq_ignore_ascii_case("off")).then(|| PathBuf::from(configured));
    }
    let name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    places.iter().find(|place| place.is_file()).cloned()
        .or_else(|| std::env::split_paths(&path?).map(|dir| dir.join(name)).find(|candidate| candidate.is_file()))
}

/// The font rex carries, DejaVu Sans (`data/DejaVuSans.ttf`, its licence beside it).
const FONT: &str = "DejaVuSans.ttf";

/// Give FFmpeg's `subtitles` filter a font wherever rex runs (rex#23). libass finds fonts
/// through fontconfig, and a host with none -- a minimal Debian or Ubuntu, an LXC template, with
/// the portable jellyfin-ffmpeg docs/setup.md gives "any other Linux" -- burns every subtitle as
/// nothing at all: FFmpeg says "Failed to load fontconfig fonts!" and "fontselect: failed to
/// find any fallback", and the picture plays on without a line (measured on Debian 12 with
/// jellyfin-ffmpeg 8.1.3's portable build, findings "Subtitles burned with no font"). A real
/// PMS carries its own fonts for the same reason (`Resources/Fonts`, Noto). rex writes its font
/// and a fontconfig file that keeps the host's own configuration and fonts first, and starts
/// FFmpeg with `FONTCONFIG_FILE` naming it; one the person set is left alone. Linux only:
/// Windows and macOS always have fonts, and a file of ours would hide theirs from the portable
/// builds there.
fn provide_fonts(root: &std::path::Path) -> Option<PathBuf> {
    if !cfg!(target_os = "linux") || std::env::var_os("FONTCONFIG_FILE").is_some() {
        return None;
    }
    let dir = root.join("fonts");
    let written = (|| {
        std::fs::create_dir_all(&dir).ok()?;
        // Absolute: fontconfig looks a relative FONTCONFIG_FILE up on its own search path
        // (a relative `REX_TRANSCODE_DIR`).
        let dir = std::fs::canonicalize(&dir).ok()?;
        std::fs::write(dir.join(FONT), super::sidecar_bytes(FONT)?).ok()?;
        let conf = dir.join("fonts.conf");
        std::fs::write(&conf, fontconfig_file(&dir, true)).ok()?;
        Some(conf)
    })();
    if written.is_none() {
        warning!("transcoder: cannot write its font to {}: a host with no fonts burns subtitles as nothing", dir.display());
    }
    written
}

/// rex's fontconfig file: the host's configuration when it has one (its directories, rules and
/// cache), the usual font directories when it has none, and rex's own font after them. `host`
/// false leaves the host out: a fontless host, for the tests.
fn fontconfig_file(dir: &std::path::Path, host: bool) -> String {
    let escape = |path: &std::path::Path| path.to_string_lossy().replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let host = if host {
        "  <include ignore_missing=\"yes\">/etc/fonts/fonts.conf</include>\n  <dir>/usr/share/fonts</dir>\n  <dir>/usr/local/share/fonts</dir>\n"
    } else {
        ""
    };
    format!(
        "<?xml version=\"1.0\"?>\n<!DOCTYPE fontconfig SYSTEM \"urn:fontconfig:fonts.dtd\">\n<fontconfig>\n{host}  <dir>{}</dir>\n  <cachedir>{}</cachedir>\n</fontconfig>\n",
        escape(dir),
        escape(&dir.join("cache")),
    )
}

fn kill_leftovers(root: &std::path::Path) {
    let needle = root.to_string_lossy().to_string();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return;
    };
    let me = std::process::id();
    for entry in entries.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|name| name.parse::<u32>().ok()) else {
            continue;
        };
        if pid == me {
            continue;
        }
        let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        let cmdline = String::from_utf8_lossy(&cmdline).replace('\0', " ");
        if cmdline.contains("ffmpeg") && cmdline.contains(&needle) {
            warning!("transcoder: killing a leftover FFmpeg (pid {pid}) from an earlier run");
            crate::platform::kill(pid);
        }
    }
}

fn sanitize(id: &str) -> String {
    id.chars()
        .map(|ch| if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' { ch } else { '_' })
        .collect()
}

impl std::fmt::Debug for DashStart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DashStart").field("session", &self.session.id).finish()
    }
}

/// `TranscodeSession`, in the reference's field order. `key` is the bare id on
/// `/transcode/sessions` and `/transcode/sessions/<id>` inside a session or timeline.
impl std::fmt::Debug for SegmentPlan {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("SegmentPlan").field("session", &self.session.id).field("index", &self.index).finish()
    }
}

impl std::fmt::Debug for SubtitleStream {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("SubtitleStream").field("session", &self.id).field("started", &self.session.is_some()).finish()
    }
}

impl std::fmt::Debug for StreamPlan {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("StreamPlan").field("session", &self.session.id).field("offset", &self.offset).finish()
    }
}

pub(crate) fn transcode_session_row(session: &Session, hardware: &Hardware, nested: bool) -> Value {
    let plan = &session.plan;
    let (min, max) = session.window();
    let duration = plan.duration_ms;
    let finished = session.finished();
    let speed = session.speed();
    let progress = if duration > 0 { (max * 1000.0 / duration as f64 * 100.0).min(100.0) } else { 0.0 };
    let remaining = if speed > 0.0 { (((duration as f64 / 1000.0) - max).max(0.0) / speed).round() as i64 } else { 0 };
    let video = plan.video.as_ref();
    let audio = plan.audio.as_ref();
    let mut row = Map::new();
    row.insert(
        "key".to_string(),
        json!(if nested { format!("/transcode/sessions/{}", session.id) } else { session.id.clone() }),
    );
    row.insert("throttled".to_string(), json!(session.throttled()));
    row.insert("complete".to_string(), json!(finished));
    row.insert("progress".to_string(), json!((progress * 10.0).round() / 10.0));
    row.insert("size".to_string(), json!(-1));
    row.insert("speed".to_string(), json!((speed * 10.0).round() / 10.0));
    row.insert("error".to_string(), json!(session.errored()));
    row.insert("duration".to_string(), json!(duration));
    row.insert("remaining".to_string(), json!(remaining));
    row.insert("context".to_string(), json!("streaming"));
    if let Some(video) = video {
        row.insert("sourceVideoCodec".to_string(), json!(video.source_codec));
    }
    if let Some(audio) = audio {
        row.insert("sourceAudioCodec".to_string(), json!(audio.source_codec));
    }
    if let Some(video) = video {
        row.insert("videoDecision".to_string(), json!(if video.copy { "copy" } else { "transcode" }));
    }
    if let Some(audio) = audio {
        row.insert("audioDecision".to_string(), json!(if audio.copy { "copy" } else { "transcode" }));
    }
    row.insert("protocol".to_string(), json!(plan.protocol.name()));
    row.insert("container".to_string(), json!(plan.container()));
    if let Some(video) = video {
        row.insert("videoCodec".to_string(), json!(if video.copy { video.source_codec.clone() } else { "h264".to_string() }));
    }
    if let Some(audio) = audio {
        row.insert("audioCodec".to_string(), json!(audio.codec));
        row.insert("audioChannels".to_string(), json!(audio.channels));
    }
    if let Some(video) = video {
        row.insert("width".to_string(), json!(video.width));
        row.insert("height".to_string(), json!(video.height));
    }
    let path = session.path();
    let device = video.is_some_and(|video| !video.copy) && hardware.accel != Accel::None && matches!(path, Some(Path::Full | Path::EncodeOnly | Path::DecodeOnly));
    row.insert("transcodeHwRequested".to_string(), json!(device));
    // Unmeasured: no reference here has a device. The names are the ones PMS's binary
    // holds for these fields; Plex Web prints "(hw)" when `transcodeHwEncoding` is set.
    if device {
        let name = hardware.accel.name();
        if matches!(path, Some(Path::Full | Path::DecodeOnly)) {
            row.insert("transcodeHwDecoding".to_string(), json!(name));
        }
        if matches!(path, Some(Path::Full | Path::EncodeOnly)) {
            row.insert("transcodeHwEncoding".to_string(), json!(name));
        }
    }
    row.insert("transcodeHwFullPipeline".to_string(), json!(device && path == Some(Path::Full)));
    row.insert("boostDialog".to_string(), json!(plan.boost_dialog && audio.is_some_and(|audio| !audio.copy)));
    row.insert("normalizeLoudness".to_string(), json!(plan.normalize_loudness && audio.is_some_and(|audio| !audio.copy)));
    row.insert("toneMapping".to_string(), json!(plan.tone_mapping.is_some() && video.is_some_and(|video| video.hdr && !video.copy)));
    row.insert("timeStamp".to_string(), json!(session.started));
    row.insert("maxOffsetAvailable".to_string(), json!((max * 1000.0).round() / 1000.0));
    row.insert("minOffsetAvailable".to_string(), json!((min * 1000.0).round() / 1000.0));
    Value::Object(row)
}

/// A completed segment, opened before its run can be pruned. Only the small
/// initialization header is held in memory; Range reads seek straight into the file.
pub(crate) struct SegmentRead {
    init: Vec<u8>,
    file: std::fs::File,
    first: u64,
    length: u64,
}

pub(crate) fn finish_segment(plan: SegmentPlan, response: &mut Response, request: &Request) -> Option<SegmentRead> {
    let result = if plan.header {
        plan.transcoder.header(&plan.session, plan.rep).map(|bytes| { response.body = bytes; None })
    } else {
        plan.transcoder.segment(&plan.session, plan.index, plan.rep).and_then(|(init, file)| {
            let total = file.metadata().map_err(|_| 500u16)?.len() + init.len() as u64;
            let (status, range, first, last) = super::wire::range_window(total, request.headers.get("range").map(String::as_str))
                .unwrap_or((200, None, 0, total.saturating_sub(1)));
            if status == 416 {
                *response = Response::error(416, "rex: range not satisfiable");
            } else {
                response.status = status;
            }
            if let Some(range) = range { response.headers.push(("Content-Range".into(), range)); }
            Ok((status != 416).then_some(SegmentRead { init, file, first, length: last.saturating_sub(first) + u64::from(total > 0) }))
        })
    };
    match result {
        Ok(read) => read,
        Err(status) => {
            *response = Response::error(status, if status == 404 { "rex: not found" } else { "rex: transcode failed" });
            None
        }
    }
}

pub(crate) fn serve_segment<S: Write>(stream: &mut S, response: &Response, mut read: SegmentRead, envelope: &super::wire::Wire, keep: bool) -> Result<bool, String> {
    let init_len = read.init.len() as u64;
    read.file.seek(std::io::SeekFrom::Start(read.first.saturating_sub(init_len))).map_err(|error| error.to_string())?;
    let mut init = std::io::Cursor::new(read.init);
    init.set_position(read.first.min(init_len));
    let open = super::wire::write_enveloped_head(stream, response, envelope, keep, Some(read.length))?;
    super::wire::LAST_PAYLOAD.with(|cell| cell.set(read.length));
    if envelope.method == "HEAD" { return Ok(open); }
    let mut body = init.chain(read.file).take(read.length);
    let written = std::io::copy(&mut body, stream).map_err(|error| error.to_string())?;
    if written != read.length { return Err("transcode segment ended early".into()); }
    stream.flush().map_err(|error| error.to_string())?;
    Ok(open)
}

/// `videoResolution` as PMS labels a converted Media: by width, `SD` below 720p.
pub(crate) fn resolution_label(width: i64, height: i64) -> &'static str {
    if width >= 3200 || height >= 1800 {
        "4k"
    } else if width >= 1700 || height >= 1000 {
        "1080p"
    } else if width >= 1200 || height >= 700 {
        "720p"
    } else {
        "SD"
    }
}

/// The codecs `X-Plex-Client-Profile-Extra` adds to the profile's HLS conversion target:
/// `append-`/`add-transcode-target-codec` name video and audio codecs,
/// `add-`/`append-transcode-target-audio-codec` audio ones. Plex Web 4.160 sends
/// `append-transcode-target-codec(type=videoProfile&context=streaming&videoCodec=h264&audioCodec=aac&protocol=hls)`.
pub(crate) fn profile_extra_codecs(extra: &str, protocol: Protocol) -> (Vec<String>, Vec<String>) {
    let mut video = Vec::new();
    let mut audio = Vec::new();
    for directive in extra.split('+') {
        let Some((name, rest)) = directive.split_once('(') else {
            continue;
        };
        let arguments = rest.trim_end_matches(')');
        let pairs = arguments
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .map(|(key, value)| (key.to_string(), percent_decode(value)))
            .collect::<HashMap<_, _>>();
        if pairs.get("type").is_some_and(|kind| kind != "videoProfile")
            || pairs.get("protocol").is_some_and(|named| named != protocol.name())
            || pairs.get("context").is_some_and(|context| context != "streaming")
        {
            continue;
        }
        let codecs = |key: &str| {
            pairs
                .get(key)
                .map(|list| list.split(',').map(|codec| codec.trim().to_ascii_lowercase()).filter(|codec| !codec.is_empty()).collect::<Vec<_>>())
                .unwrap_or_default()
        };
        match name.trim() {
            "append-transcode-target-codec" | "add-transcode-target-codec" => {
                video.extend(codecs("videoCodec"));
                audio.extend(codecs("audioCodec"));
            }
            "add-transcode-target-audio-codec" | "append-transcode-target-audio-codec" => audio.extend(codecs("audioCodec")),
            _ => {}
        }
    }
    (video, audio)
}

/// The smallest `maxVideoBitrate` (kbps) at which PMS 1.43.6 converts to a picture of this many
/// pixels, measured to the kbps on films of six shapes (16:9 at 2160p, 1080p 24 and 60 fps, 720p,
/// 2.40:1, 4:3, 3:2 SD and 9:16; `tests/fixtures/transcode/bitrate_presets_s1436.json`). It rises
/// with the output's pixels alone: the frame rate, the source's size and its orientation change
/// nothing. Between the measured sizes it is interpolated; below them it follows the line the
/// sizes to 1080p lie close to, 3.15 kbps per thousand pixels plus 100, which also holds where Plex
/// Web's older presets name a box (a 4:3 film at 212x160 for 208 kbps, a 3:2 one not at 240x160).
/// 2160p lies off it (21,269, where the line says 26,228; a request without Plex Web's profile
/// extra measured 26,228), so it is kept as measured.
const PRESET_THRESHOLDS: [(f64, f64); 19] = [
    (42_240.0, 236.0), (57_600.0, 282.0), (67_840.0, 317.0), (76_800.0, 343.0), (96_000.0, 404.0),
    (129_600.0, 509.0), (136_320.0, 530.0), (153_600.0, 584.0), (216_000.0, 782.0), (290_880.0, 1021.0),
    (307_200.0, 1068.0), (345_600.0, 1189.0), (680_960.0, 2254.0), (691_200.0, 2278.0), (921_600.0, 3003.0),
    (1_536_000.0, 4940.0), (1_555_200.0, 5000.0), (2_073_600.0, 6632.0), (8_294_400.0, 21269.0),
];

fn preset_threshold(pixels: f64) -> f64 {
    let line = |pixels: f64| pixels * 0.00315 + 100.0;
    let (first, last) = (PRESET_THRESHOLDS[0], PRESET_THRESHOLDS[PRESET_THRESHOLDS.len() - 1]);
    if pixels < first.0 || pixels > last.0 {
        return line(pixels);
    }
    PRESET_THRESHOLDS
        .windows(2)
        .find(|pair| pixels <= pair[1].0)
        .map(|pair| pair[0].1 + (pixels - pair[0].0) / (pair[1].0 - pair[0].0) * (pair[1].1 - pair[0].1))
        .unwrap_or(last.1)
}

/// A source of `width` x `height` fitted into a `box_width` x `box_height` box, never enlarged.
/// PMS rounds two ways (the same fixture): a size of its own ladder scales both sides and takes
/// each down to even (2.40:1 in 1280x720 is 1280x532, 16:9 in 720x480 720x404), while a box the
/// client named, and the ladder's last 160x120, takes the height down to even and the width from
/// it, rounded and then down to even (1276x532, 718x404, 9:16 in 1920x1080 608x1080; 2.40:1 and
/// 3:2 at 158 wide in 160x120). One answer of the 544 is off by 4: 2.40:1 at 320 kbps in Plex
/// Web's older 420x240 box is 316x132 on PMS, 320x132 here.
fn fit(width: f64, height: f64, box_width: f64, box_height: f64, from_height: bool) -> (i64, i64) {
    let scale = (box_width / width).min(box_height / height);
    if scale >= 1.0 {
        return (width as i64, height as i64);
    }
    // A hair over the even value below, so a product that should be whole (854 x 480/854) is not
    // taken a step down by its floating-point error.
    let down = |value: f64| ((((value + 1e-6) / 2.0).floor() as i64) * 2).max(2);
    if from_height {
        let out_height = down(height * scale);
        (down((out_height as f64 * width / height).round()), out_height)
    } else {
        (down(width * scale), down(height * scale))
    }
}

/// The converted picture's size. A client's `videoResolution` is a box the picture fits in. A
/// `maxVideoBitrate` (Plex Web's quality presets send it alone) picks, as PMS 1.43.6 does, the
/// largest size its ladder (2160p, 1080p, 720p, 480, 320 and 240 lines, the long side across a
/// portrait source's) or the client's box offers that the bitrate affords (`preset_threshold`),
/// else 160x120: at 3 Mbps a 1080p film is 720x404, where rex used to encode all 1920x1080
/// (rex#23). An add-limitation of the bitrate alone sizes nothing (measured, same fixture).
fn converted_size(width: f64, height: f64, cap: Option<(f64, f64)>, preset_kbps: Option<i64>) -> (i64, i64) {
    let named = cap.map(|(w, h)| fit(width, height, w, h, true));
    let Some(kbps) = preset_kbps else {
        return named.unwrap_or((width as i64, height as i64));
    };
    let portrait = height > width;
    let level = |long: f64, short: f64, from_height: bool| {
        let (w, h) = if portrait { (short, long) } else { (long, short) };
        fit(width, height, w, h, from_height)
    };
    let pixels = |(w, h): (i64, i64)| (w * h) as f64;
    let ladder = [(3840.0, 2160.0), (1920.0, 1080.0), (1280.0, 720.0), (720.0, 480.0), (480.0, 320.0), (320.0, 240.0)];
    let candidates = named
        .into_iter()
        .chain(ladder.iter().map(|(long, short)| level(*long, *short, false)).filter(|size| named.is_none_or(|first| pixels(*size) < pixels(first))));
    for size in candidates {
        if preset_threshold(pixels(size)) <= kbps as f64 {
            return size;
        }
    }
    // Below every size the ladder's last, never larger than a box the client named (not measured:
    // no preset names one under 160x120).
    let last = level(160.0, 120.0, true);
    named.filter(|first| pixels(*first) < pixels(last)).unwrap_or(last)
}

fn number_of(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }.filter(|value| value.is_finite())
}

impl Runtime {
    pub(super) fn project_audio_capabilities(&self, row: &mut Value) {
        let can_normalize = self.transcoder.as_ref().is_some_and(|transcoder| transcoder.with_hardware(Hardware::can_normalize_loudness));
        for media in row.get_mut("Media").and_then(Value::as_array_mut).into_iter().flatten() {
            for part in media.get_mut("Part").and_then(Value::as_array_mut).into_iter().flatten() {
                for stream in part.get_mut("Stream").and_then(Value::as_array_mut).into_iter().flatten() {
                    if stream.get("streamType").and_then(Value::as_i64) == Some(2) {
                        stream["canNormalizeLoudness"] = json!(can_normalize);
                    }
                }
            }
        }
    }

    pub(super) fn processing_requested(&self, query: &HashMap<String, String>) -> bool {
        // Android TV sends boostDialog=1 even to servers without an encoder.
        // Unadvertised processing options must not break otherwise playable media.
        ["boostDialog", "normalizeLoudness"].iter().any(|key| query.get(*key).is_some_and(|value| matches!(value.as_str(), "1" | "true")))
            && self.transcoder.as_ref().is_some_and(|transcoder| transcoder.with_hardware(|hardware|
                hardware.can_normalize_loudness() && hardware.can_boost_dialog()))
    }

    pub(super) fn stream_bitrate_limit(&self, query: &HashMap<String, String>) -> Option<i64> {
        (query.get("location").map(String::as_str) == Some("wan"))
            .then(|| number_of(self.server_pref("WanPerStreamMaxUploadRate").as_ref()).map(|rate| rate as i64))
            .flatten().filter(|rate| *rate > 0).map(|rate| rate.min(1_000_000))
    }

    pub(super) fn bandwidth_conversion_required(&self, query: &HashMap<String, String>, media: &Value) -> bool {
        let Some(limit) = self.stream_bitrate_limit(query) else { return false };
        let media = crate::catalog::unpacked(media);
        number_of(media.as_ref().get("bitrate")).is_none_or(|bitrate| bitrate <= 0.0 || bitrate > limit as f64)
    }

    /// The conversion this request asks for, or `None` when rex cannot make one: no
    /// transcoder, not HLS, no conversion target in the profile, or no source to read.
    pub(super) fn transcode_plan(
        &self,
        query: &HashMap<String, String>,
        headers: &HashMap<String, String>,
        key: &str,
        media: &Value,
        profile_name: &str,
        protocol: &str,
    ) -> Option<Plan> {
        let hardware = self.transcoder.as_ref()?.hardware();
        let tonemapx = hardware.tonemapx;
        let enabled = |name: &str| self.server_pref(name).as_ref().is_none_or(truthy);
        let tone_mapping = if enabled("TranscoderToneMapping") {
            let algorithm = self.server_pref("TranscoderToneMappingAgorithm").as_ref().map(string_value).unwrap_or_else(|| "hable".into());
            if !matches!(algorithm.as_str(), "linear" | "gamma" | "clip" | "reinhard" | "hable" | "mobius" | "bt2390") { return None; }
            if algorithm == "bt2390" && !tonemapx { return None; }
            Some(algorithm)
        } else { None };
        let requested = |name: &str| query.get(name).is_some_and(|value| matches!(value.as_str(), "1" | "true"));
        let boost_dialog = requested("boostDialog");
        let normalize_loudness = requested("normalizeLoudness");
        if (boost_dialog && !hardware.can_boost_dialog()) || (normalize_loudness && !hardware.can_normalize_loudness()) { return None; }
        let media = crate::catalog::unpacked(media);
        let media = media.as_ref();
        let wire = Protocol::parse(protocol)?;
        let extra = query
            .get("X-Plex-Client-Profile-Extra")
            .or_else(|| headers.get("x-plex-client-profile-extra"))
            .cloned()
            .unwrap_or_default();
        let profile = &decision::effective_profile(decision::resolve(&self.decision_profiles, profile_name)?, &extra, Some(media));
        // A real PMS refuses Dolby Vision profile 5 (2003): its IPT colour has no HDR10 base.
        // tonemapx applies the RPU (measured 2026-10-17: Jellyfin's P5 clip tonemaps to its
        // P8.1 and HDR10 twins' colours; untonemapped it is green), so with it rex converts one.
        let refused_as = if tonemapx { None } else { Some(media) };
        // A download converts to the profile's `static` target, which the streaming check skips.
        if wire != Protocol::File && decision::conversion(profile, protocol, refused_as) != decision::Outcome::Convert {
            return None;
        }
        let row = self.catalog.get(key)?;
        let part = media.get("Part").and_then(Value::as_array).and_then(|parts| parts.first())?;
        let (part_source, url, auth) = if let Some(external) = super::agent_extras::part_external_url(part) {
            (None, external.to_string(), None)
        } else {
            let file = part.get("file").and_then(Value::as_str).filter(|file| !file.is_empty())?;
            let (src, path) = self.part_source(row, file)?;
            let (url, auth) = src.ffmpeg_input(&path);
            (Some(src), url, auth)
        };
        if auth.as_ref().is_some_and(|auth| auth.contains(['\r', '\n'])) { return None; }
        let target = profile
            .get("targets")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
            .find(|target| {
                let context = target.get("context").and_then(Field::as_str);
                target.get("tag").and_then(Field::as_str) == Some("VideoProfile")
                    && if wire == Protocol::File {
                        context == Some("static")
                    } else {
                        target.get("protocol").and_then(Field::as_str) == Some(protocol) && context != Some("static")
                    }
            })?;
        let list = |value: Option<&Value>| {
            value
                .and_then(Value::as_str)
                .unwrap_or("")
                .split(',')
                .map(|codec| codec.trim().to_ascii_lowercase())
                .filter(|codec| !codec.is_empty())
                .collect::<Vec<_>>()
        };
        let mut video_codecs = list(target.get("codec").or_else(|| target.get("videoCodec")));
        let mut audio_codecs = list(target.get("audioCodec"));
        let (more_video, more_audio) = profile_extra_codecs(&extra, wire);
        video_codecs.extend(more_video);
        audio_codecs.extend(more_audio);
        // `*` takes any codec: Plex Desktop's `h264,hevc,*` and `opus,vorbis,flac,*`, for which
        // plexlab copies a Matroska's AAC (`http_mkv_s1434.json`).
        let names = |codecs: &[String], codec: &str| codecs.iter().any(|named| named == codec || named == "*");
        let streams = part.get("Stream").and_then(Value::as_array).cloned().unwrap_or_default();
        let kind = |stream: &Value| stream.get("streamType").and_then(Value::as_i64);
        let video_stream = streams.iter().find(|stream| kind(stream) == Some(1));
        let audio_stream = streams
            .iter()
            .find(|stream| kind(stream) == Some(2) && stream.get("selected").is_some_and(truthy))
            .or_else(|| streams.iter().find(|stream| kind(stream) == Some(2)));
        if (boost_dialog || normalize_loudness) && audio_stream.is_none() { return None; }
        if streams.iter().any(|stream| stream.get("bitrate").and_then(Value::as_i64).is_some_and(|rate| !(0..=1_000_000).contains(&rate))) { return None; }
        let flag = |name: &str| query.get(name).map(String::as_str) != Some("0");
        // An embedded image subtitle is burned in the conversion's own pass; a text one is read
        // out of the release first (`text_burn`), since FFmpeg's `subtitles` filter reads its
        // whole file before the first frame.
        let burn = matches!(query.get("subtitles").map(String::as_str), None | Some("burn" | "auto"));
        // A target in Matroska carries a selected embedded text subtitle it lists, as the
        // reference copies an SRT into Plex for Android's and iOS's segments; an image one is
        // still burned, a VobSub aside (below). ASS is copied too: the reference burns it, which rex cannot without
        // reading the whole file first, and both apps list it.
        // Plex HTPC on a Raspberry Pi names its http target's container `matroska`.
        let matroska = wire == Protocol::Http || (wire == Protocol::Hls && target.get("container").and_then(Value::as_str) == Some("mkv"));
        // fMP4 only for a recorded file, with an FFmpeg that can keep it on the title's clock
        // (`Hardware::hls_fmp4`): a live channel, a source's own HLS playlist and a channel of the
        // library keep MPEG-TS, measured nowhere in MP4, and the decision then says `mpegts`,
        // which Plezy answers with its own MPEG-TS fallback. Decided here, before the audio, so
        // an MPEG-TS answer copies what MPEG-TS copies.
        let recorded = part.get("duration").and_then(Value::as_i64).or_else(|| media.get("duration").and_then(Value::as_i64)).unwrap_or(0) > 0;
        let fmp4 = wire == Protocol::Hls
            && target.get("container").and_then(Value::as_str) == Some("mp4")
            && hardware.hls_fmp4
            && recorded
            && row.get("_channel").filter(|channel| super::livetv::scheduled(channel)).is_none()
            && part.get("container").and_then(Value::as_str) != Some("hls")
            && media.get("container").and_then(Value::as_str) != Some("hls");
        let subtitle_codecs = list(target.get("subtitleCodec"));
        // A VobSub goes into Matroska segments that list it -- an embedded one copied, a source's
        // pair muxed from its `.idx` -- as the reference does for Plex for Android's and iOS's
        // Generic targets, and is burned for Plex Web (`fixtures/subtitles/vobsub_s1422.json`).
        // A client that asks for it burned (`subtitles=burn`) gets it burned there too: Plex for
        // Android's own request below Original does, and selects no muxed track
        // (`vobsub_burn_android_s1422.json`, Pixel 6, 2026-11-04).
        // PGS is still burned everywhere: no Matroska copy of one was measured.
        let muxes_vobsub = matroska
            && query.get("subtitles").map(String::as_str) != Some("burn")
            && (names(&subtitle_codecs, "vobsub") || names(&subtitle_codecs, "dvd_subtitle"));
        let subtitle = streams
            .iter()
            .filter(|_| burn)
            .find(|stream| kind(stream) == Some(3) && stream.get("selected").is_some_and(truthy) && stream.get("key").is_none())
            .filter(|stream| {
                let codec = stream.get("codec").map(string_value).unwrap_or_default().to_ascii_lowercase();
                decision::IMAGE_SUBTITLES.contains(&codec.as_str()) && !(codec == "vobsub" && muxes_vobsub)
            })
            .and_then(|stream| stream.get("index").and_then(Value::as_i64))
            .filter(|index| *index >= 0 && video_stream.is_some());
        let text_subtitle = streams
            .iter()
            .filter(|_| burn && matroska)
            .find(|stream| kind(stream) == Some(3) && stream.get("selected").is_some_and(truthy) && stream.get("key").is_none())
            .filter(|stream| {
                let codec = stream.get("codec").map(string_value).unwrap_or_default().to_ascii_lowercase();
                codec == "vobsub" && muxes_vobsub
                    || !decision::IMAGE_SUBTITLES.contains(&codec.as_str())
                        && (names(&subtitle_codecs, &codec) || codec == "mov_text" && names(&subtitle_codecs, "srt"))
            });
        // An MP4's timed text is converted to SRT as it is read; its packets come in the pass.
        let text_to_srt = text_subtitle.is_some_and(|stream| stream.get("codec").map(string_value).is_some_and(|codec| codec.eq_ignore_ascii_case("mov_text")));
        let text_subtitle = text_subtitle.and_then(|stream| stream.get("index").and_then(Value::as_i64)).filter(|index| *index >= 0);
        // Plex Web asks `subtitles=auto`, and its profile converts subtitles to ASS
        // (`SubtitleProfile codec="ass"`): for a selected embedded SRT a real PMS copies what it
        // can of the picture and converts the SRT to ASS, `location="segments-subs"`, which Plex Web
        // reads from `/video/:/transcode/universal/subtitles` with the start's own query and
        // draws itself. 1.42.2 over HLS (`subtitles_s1422.json`) and 1.43.6 over DASH
        // (`web_soft_subtitles_s1436.json`): that answer is ASS sent as `text/vtt`, chunked, each
        // line as the conversion reaches it. The run writes it as a second output in the pass
        // that reads the release anyway, so nothing is read twice and nothing is burned. Measured
        // for SRT only; the reference burns an ASS for Plex Web, and `subtitles=burn` burns.
        let soft_subtitle = streams
            .iter()
            .filter(|_| query.get("subtitles").map(String::as_str) == Some("auto"))
            .filter(|_| matches!(wire, Protocol::Hls | Protocol::Dash) && !matroska && video_stream.is_some())
            .filter(|_| decision::converts_subtitles_to(profile, "ass"))
            .find(|stream| kind(stream) == Some(3) && stream.get("selected").is_some_and(truthy) && stream.get("key").is_none())
            .filter(|stream| stream.get("codec").map(string_value).is_some_and(|codec| codec.eq_ignore_ascii_case("srt")))
            .and_then(|stream| stream.get("index").and_then(Value::as_i64))
            .filter(|index| *index >= 0);
        // Any other client gets a selected embedded text subtitle burned, as the reference
        // burns an SRT for the iOS profile's MPEG-TS. A Matroska or MP4 release: `mkvsubs` reads
        // the track through its Cues or sample tables, where FFmpeg would read the whole release.
        let text_burn = streams
            .iter()
            .filter(|_| burn && soft_subtitle.is_none() && !matroska && wire != Protocol::File && video_stream.is_some())
            .filter(|_| matches!(media.get("container").and_then(Value::as_str), Some("mkv" | "mp4" | "mov")))
            .find(|stream| kind(stream) == Some(3) && stream.get("selected").is_some_and(truthy) && stream.get("key").is_none())
            .and_then(|stream| {
                let codec = stream.get("codec").map(string_value).unwrap_or_default().to_ascii_lowercase();
                let index = stream.get("index").and_then(Value::as_i64).filter(|index| *index >= 0)?;
                matches!(codec.as_str(), "srt" | "ass" | "ssa" | "mov_text").then_some(TextBurn { index, ass: matches!(codec.as_str(), "ass" | "ssa") })
            });
        // A selected upload carries its text on its Stream row (`_content`).
        let sidecar = streams
            .iter()
            .filter(|_| burn && subtitle.is_none() && text_subtitle.is_none() && text_burn.is_none())
            .find(|stream| kind(stream) == Some(3) && stream.get("selected").is_some_and(truthy) && stream.get("key").is_some())
            .and_then(|stream| {
                let id = stream.get("id").map(string_value)?;
                let format = stream.get("codec").map(string_value).unwrap_or_default().to_ascii_lowercase();
                let fits = if matroska { names(&subtitle_codecs, &format) } else { video_stream.is_some() };
                let content = stream.get("_content").and_then(Value::as_str)?.to_string();
                (fits && matches!(format.as_str(), "srt" | "ass" | "ssa")).then_some(Sidecar { id, format, content })
            });
        // A source's VobSub pair (`_sourceSub`, its `.idx` text kept): FFmpeg's second input.
        let vobsub = streams
            .iter()
            .filter(|_| burn && subtitle.is_none() && text_subtitle.is_none() && text_burn.is_none() && sidecar.is_none())
            .find(|stream| kind(stream) == Some(3) && stream.get("selected").is_some_and(truthy) && stream.get("_sourceSub").is_some())
            .and_then(|stream| {
                let (sub_url, _) = part_source.as_ref()?.ffmpeg_input(stream.get("_sourceSub")?.as_str()?);
                (muxes_vobsub || video_stream.is_some()).then_some(VobSub {
                    id: stream.get("id").map(string_value)?,
                    idx: stream.get("_content")?.as_str()?.to_string(),
                    sub_url,
                    language: stream.get("languageCode").and_then(Value::as_str).filter(|code| !code.is_empty()).map(str::to_string),
                    copy: muxes_vobsub,
                })
            });
        if let Some(value) = query.get("maxVideoBitrate") {
            if !value.parse::<i64>().is_ok_and(|value| (0..=1_000_000).contains(&value)) { return None; }
        }
        // The client's own `maxVideoBitrate` (a quality preset), which alone sizes the picture.
        let preset_kbps = query.get("maxVideoBitrate").and_then(|value| value.parse::<i64>().ok()).filter(|value| *value > 0);
        // `maxVideoBitrate` and the server's own stream limits hold the whole output, audio included;
        // the profile's `video.bitrate` limitation holds the video alone: PMS 1.43.6 converts Plezy's
        // 720p 3 Mbps (that limitation, no maxVideoBitrate) to 3000 kbps of video beside the AC3 it
        // copies at 640 (`plezy_fmp4_s1436.json`), where rex fitted both into 3000 and so turned the
        // AC3 into stereo AAC.
        let max_kbps = query.get("maxVideoBitrate").and_then(|value| value.parse::<i64>().ok()).filter(|value| *value > 0)
            .into_iter().chain(self.stream_bitrate_limit(query)).min();
        let video_cap = decision::video_bitrate_cap(profile);
        let cap = query.get("videoResolution").and_then(|value| {
            let (w, h) = value.split_once('x')?;
            let (w, h) = (w.trim().parse::<f64>().ok()?, h.trim().parse::<f64>().ok()?);
            (w.is_finite() && h.is_finite() && (2.0..=16384.0).contains(&w) && (2.0..=16384.0).contains(&h)).then_some((w, h))
        });
        // Plex for Android at Original quality sends `videoResolution=` empty: no cap, not a bad one
        // (refused as one, its every conversion was "No conversion profile found", rex-fun 2026-10-23).
        if query.get("videoResolution").is_some_and(|value| !value.is_empty()) && cap.is_none() { return None; }
        if audio_stream.is_some_and(|stream| stream.get("channels").and_then(Value::as_i64).is_some_and(|channels| !(1..=64).contains(&channels))) { return None; }
        if video_stream.is_some_and(|stream| ["width", "height"].iter().any(|name| number_of(stream.get(*name)).is_some_and(|size| !(2.0..=16384.0).contains(&size)))) { return None; }
        let out = if names(&audio_codecs, "aac") || audio_codecs.is_empty() { "aac".to_string() } else { audio_codecs[0].clone() };
        let mut audio = audio_stream.map(|stream| {
            let codec = stream.get("codec").map(string_value).unwrap_or_default().to_ascii_lowercase();
            let channels = stream.get("channels").and_then(Value::as_i64).unwrap_or(2).max(1);
            let source_bitrate = stream.get("bitrate").and_then(Value::as_i64).unwrap_or(0);
            let sampling_rate = stream.get("samplingRate").and_then(Value::as_i64).filter(|rate| (8000..=192000).contains(rate)).unwrap_or(48000);
            // MPEG-TS carries AAC as ADTS, with no AudioSpecificConfig, and Matroska's header needs
            // one before the first packet: "Error parsing AAC extradata" ended every Plex for
            // Android run of a YouTube HLS source (rex-fun, 2026-10-23), and aac_adtstoasc only
            // builds it after the segment muxer has written that header. Converted instead.
            let adts = codec == "aac" && matches!(media.get("container").and_then(Value::as_str), Some("mpegts" | "hls"));
            let copy = !boost_dialog && !normalize_loudness && flag("directStreamAudio")
                && names(&audio_codecs, &codec)
                && !((matroska || fmp4) && adts)
                && decision::codec_limitation(profile, "VideoAudioCodec", &codec, media).is_none();
            let ordinal = streams.iter().filter(|other| kind(other) == Some(2)).position(|other| other.get("index") == stream.get("index")).unwrap_or(0) as i64;
            if copy {
                AudioPlan { index: stream.get("index").and_then(Value::as_i64).unwrap_or(-1), ordinal, copy, source_codec: codec.clone(), codec, convert_to: out, channels, bitrate: source_bitrate, sampling_rate }
            } else {
                // The profile's own channel bound for this codec (Web: 6), else stereo.
                let mut probe = media.clone();
                let mut allowed = channels;
                while allowed > 2 {
                    if let Some(found) = probe
                        .get_mut("Part")
                        .and_then(Value::as_array_mut)
                        .and_then(|parts| parts.first_mut())
                        .and_then(|part| part.get_mut("Stream"))
                        .and_then(Value::as_array_mut)
                        .and_then(|streams| streams.iter_mut().find(|stream| stream.get("index") == audio_stream.and_then(|chosen| chosen.get("index"))))
                    {
                        found["channels"] = json!(allowed);
                        found["codec"] = json!(out);
                    }
                    if decision::codec_limitation(profile, "VideoAudioCodec", &out, &probe).is_none() {
                        break;
                    }
                    allowed -= 1;
                }
                // dialoguenhance extracts correlated stereo dialogue; do not label
                // its stereo downmix as preserved multichannel surround.
                let channels = allowed.min(if boost_dialog { 2 } else { 6 });
                AudioPlan {
                    index: stream.get("index").and_then(Value::as_i64).unwrap_or(-1),
                    ordinal,
                    copy: false,
                    source_codec: codec,
                    codec: out.clone(),
                    convert_to: out,
                    channels,
                    bitrate: if channels > 2 { 384 } else { 192 },
                    sampling_rate,
                }
            }
        });
        // Refused only when converting: a list headed by a codec rex cannot encode (dca,ac3) still
        // copies a source it names, which the gate before the copy decision refused.
        if audio.as_ref().is_some_and(|audio| !audio.copy && audio_encoder(&audio.codec).is_none()) { return None; }
        // Reserve muxing headroom rather than raising small limits to a fixed minimum.
        let max_kbps = max_kbps.map(|max| max.saturating_mul(95) / 100);
        if let Some(max) = max_kbps {
            if max < if video_stream.is_some() { 96 } else { 32 } { return None; }
            if let Some(audio) = &mut audio {
                let budget = if video_stream.is_some() { (max / 3).clamp(32, 192) } else { max.min(192) };
                if audio.bitrate <= 0 || audio.bitrate > budget || !matches!(audio.codec.as_str(), "aac" | "ac3" | "eac3" | "mp3" | "opus") {
                    let codec = audio_codecs.iter().find(|codec| matches!(codec.as_str(), "aac" | "mp3" | "opus"))?;
                    audio.codec = codec.clone();
                    audio.copy = false;
                    audio.channels = audio.channels.min(2);
                    audio.bitrate = budget;
                }
            }
        }
        let video = video_stream.map(|stream| {
            let codec = stream.get("codec").map(string_value).unwrap_or_default().to_ascii_lowercase();
            let width = number_of(stream.get("width")).or_else(|| number_of(media.get("width"))).filter(|size| (2.0..=16384.0).contains(size)).unwrap_or(1920.0);
            let height = number_of(stream.get("height")).or_else(|| number_of(media.get("height"))).filter(|size| (2.0..=16384.0).contains(size)).unwrap_or(1080.0);
            let bit_depth = stream.get("bitDepth").and_then(Value::as_i64).unwrap_or(8);
            let frame_rate = number_of(stream.get("frameRate")).filter(|rate| (1.0..=240.0).contains(rate)).unwrap_or(23.976);
            let slow = number_of(stream.get("frameRate")).is_some_and(|rate| rate > 0.0 && rate < 10.0);
            let audio_bitrate = audio_stream.and_then(|stream| stream.get("bitrate").and_then(Value::as_i64)).unwrap_or(0);
            let source_bitrate = stream
                .get("bitrate")
                .and_then(Value::as_i64)
                .or_else(|| media.get("bitrate").and_then(Value::as_i64).map(|total| total.saturating_sub(audio_bitrate).max(0)))
                .unwrap_or(0);
            let fits = cap.is_none_or(|(w, h)| width <= w && height <= h);
            let interlaced = stream.get("scanType").and_then(Value::as_str) == Some("interlaced");
            let paff_blind = interlaced && codec == "h264" && PAFF_BLIND_PROFILES.contains(&profile_name);
            // A burned subtitle is part of the picture, so the picture is converted.
            let copy = subtitle.is_none()
                && !paff_blind
                && text_burn.is_none()
                && !(sidecar.is_some() && !matroska)
                && !vobsub.as_ref().is_some_and(|vobsub| !vobsub.copy)
                && flag("directStream")
                && names(&video_codecs, &codec)
                && decision::video_copy_limitation(profile, &codec, media).is_none()
                && max_kbps.is_none_or(|max| source_bitrate > 0 && source_bitrate.saturating_add(audio.as_ref().map_or(0, |audio| audio.bitrate)) <= max)
                // PMS copies a 720p film at 15.8 Mbps under a 20000 limitation and converts it under
                // 12000 (`bitrate_presets_s1436.json`, form `extra`).
                && video_cap.is_none_or(|cap| source_bitrate > 0 && source_bitrate <= cap)
                && fits;
            let (out_width, out_height) = if copy { (width as i64, height as i64) } else { converted_size(width, height, cap, preset_kbps) };
            let audio_out = audio.as_ref().map_or(0, |audio| audio.bitrate);
            let bitrate = if copy {
                source_bitrate
            } else if let Some(max) = max_kbps {
                video_cap.map_or(max - audio_out, |cap| cap.min(max - audio_out))
            } else if source_bitrate > 0 {
                // An H.264 encode needs more bits than the HEVC/AV1/VP9 it replaces.
                let factor = if codec == "h264" { 1.1 } else { 1.5 };
                let own = ((source_bitrate as f64 * factor) as i64).clamp(1500, 40000);
                video_cap.map_or(own, |cap| own.min(cap))
            } else if let Some(cap) = video_cap {
                cap
            } else {
                match out_height {
                    h if h > 1100 => 20000,
                    h if h > 730 => 8000,
                    h if h > 500 => 4000,
                    _ => 2000,
                }
            };
            VideoPlan {
                index: stream.get("index").and_then(Value::as_i64).unwrap_or(-1),
                copy,
                source_codec: codec,
                bit_depth,
                hdr: hdr_stream(stream),
                width: out_width,
                height: out_height,
                bitrate,
                frame_rate,
                slow,
                source_profile: stream.get("profile").map(string_value).unwrap_or_default(),
                source_level: stream.get("level").and_then(Value::as_i64).unwrap_or(40),
                interlaced,
            }
        });
        if video.is_none() && audio.is_none() {
            return None;
        }
        // Without tonemapx a re-encoded profile 5 is green, worse than the reference's refusal.
        let profile_5 = video_stream.and_then(|stream| number_of(stream.get("DOVIProfile"))) == Some(5.0);
        if profile_5 && (!tonemapx || tone_mapping.is_none()) && video.as_ref().is_some_and(|video| !video.copy) {
            return None;
        }
        if tone_mapping.is_some() && !hardware.supports_tone_mapping() && video.as_ref().is_some_and(|video| video.hdr && !video.copy) { return None; }
        // A channel played from the library converts every programme to its one output, which a
        // copy of the first file could not be; with nothing left to air it has nothing to read.
        let playout = match row.get("_channel").filter(|channel| super::livetv::scheduled(channel)) {
            Some(_) => Some(Arc::new(self.playout(row, if wire == Protocol::Dash { LIVE_DASH_FIRST } else { 0 })?)),
            None => None,
        };
        let (mut video, mut audio) = (video, audio);
        if playout.is_some() {
            if let Some(video) = video.as_mut() {
                video.copy = false;
            }
            if let Some(audio) = audio.as_mut() {
                audio.copy = false;
            }
        }
        let duration_ms = part
            .get("duration")
            .and_then(Value::as_i64)
            .or_else(|| media.get("duration").and_then(Value::as_i64))
            .unwrap_or(0);
        Some(Plan {
            rating_key: key.to_string(),
            part_id: part.get("id").map(string_value).unwrap_or_default(),
            url,
            auth,
            duration_ms,
            video,
            audio,
            subtitle,
            matroska,
            fmp4,
            text_subtitle,
            text_to_srt,
            sidecar,
            vobsub,
            text_burn,
            soft_subtitle,
            incomplete_segments: query.get("X-Plex-Incomplete-Segments").map(String::as_str) == Some("1")
                || headers.get("x-plex-incomplete-segments").map(String::as_str) == Some("1"),
            copyts: query.get("copyts").map(String::as_str) == Some("1"),
            segment_length: None,
            silent_audio: false,
            account: self.viewer.id,
            playback: self.playback_session(query, headers),
            protocol: wire,
            hardware_decode: enabled("HardwareAcceleratedCodecs"),
            hardware_encode: enabled("HardwareAcceleratedCodecs") && enabled("HardwareAcceleratedEncoders"),
            tone_mapping,
            boost_dialog: boost_dialog && audio_stream.is_some(),
            normalize_loudness: normalize_loudness && audio_stream.is_some(),
            playout,
        })
    }

    /// The converted Media, from the decision's direct-play projection of the source
    /// one. Measured (`scratch_copy_mkv.json`, `scratch_q720_2mbps.json`): Media and Part
    /// describe the OUTPUT (`mpegts`/`hls`, its size and bitrate) and keep only these
    /// fields; the Part loses `key`, `file` and `size`; each Stream keeps its own fields
    /// with the output's codec, size and bitrate and gains `decision` and `location`.
    /// The decision's copy keeps `deepAnalysisVersion` and `requiredBandwidths`; the
    /// session row's does not.
    /// Whether `plan` would be one video encode past the owner's "Maximum simultaneous video
    /// transcode" (`TranscodeCountLimit`, or the 1.42.2 `_CPU-TranscodeCountLimit`; 0 is
    /// unlimited). A copied video costs almost nothing, so remuxes are never counted or
    /// refused, and the client's own earlier conversion (a seek, a quality change) is not
    /// counted against it.
    // ponytail: hardware and CPU encodes share one count; split them if a GPU host needs the CPU-only cap.
    pub(super) fn over_conversion_cap(&self, plan: &Plan) -> bool {
        let Some(transcoder) = &self.transcoder else { return false };
        if plan.video.as_ref().is_none_or(|video| video.copy) {
            return false;
        }
        let Some(cap) = ["TranscodeCountLimit", "_CPU-TranscodeCountLimit"]
            .iter()
            .filter_map(|id| number_of(self.server_pref(id).as_ref()))
            .map(|limit| limit as i64)
            .filter(|limit| *limit > 0)
            .min()
        else {
            return false;
        };
        let encoding = transcoder
            .sessions()
            .iter()
            .filter(|session| !session.stopped.load(Ordering::SeqCst)
                && (session.plan.account != plan.account || session.plan.playback != plan.playback))
            .filter(|session| session.plan.video.as_ref().is_some_and(|video| !video.copy))
            .count();
        encoding as i64 >= cap
    }

    pub(super) fn converted_media(&self, projected: &Value, plan: &Plan, decision: bool) -> Value {
        let projected = crate::catalog::unpacked(projected);
        let source = projected.as_object().cloned().unwrap_or_default();
        let part = source
            .get("Part")
            .and_then(Value::as_array)
            .and_then(|parts| parts.first())
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let video = plan.video.as_ref();
        let audio = plan.audio.as_ref();
        let (width, height) = video.map_or((0, 0), |video| (video.width, video.height));
        let video_codec = video.map(|video| if video.copy { video.source_codec.clone() } else { "h264".to_string() });
        let mut media = Map::new();
        for name in ["audioProfile", "id", "videoProfile"] {
            if let Some(value) = source.get(name).filter(|value| !value.is_null()) {
                media.insert(name.to_string(), value.clone());
            }
        }
        if let Some(audio) = audio {
            media.insert("audioChannels".to_string(), json!(audio.channels));
            media.insert("audioCodec".to_string(), json!(audio.codec));
        }
        media.insert("bitrate".to_string(), json!(plan.bitrate()));
        let dash = plan.protocol == Protocol::Dash;
        // A download's Media (`download_queue_s1422.json`): optimized, no `protocol`, streams `direct`.
        let file = plan.protocol == Protocol::File;
        // Plex Desktop's Matroska stream (`http_mkv_s1434.json`): no `protocol` either, streams `direct`.
        let progressive = file || plan.protocol == Protocol::Http;
        media.insert("container".to_string(), json!(plan.container()));
        media.insert("duration".to_string(), json!(plan.duration_ms));
        if video.is_some() {
            media.insert("height".to_string(), json!(height));
        }
        // Measured on the DASH decision only (`scratch_dash_copy.json`).
        if dash || file || plan.fmp4 {
            media.insert("optimizedForStreaming".to_string(), json!(true));
        }
        if !progressive {
            media.insert("protocol".to_string(), json!(plan.protocol.name()));
        }
        if let Some(codec) = &video_codec {
            media.insert("videoCodec".to_string(), json!(codec));
            if let Some(rate) = source.get("videoFrameRate") {
                media.insert("videoFrameRate".to_string(), rate.clone());
            }
            media.insert("videoResolution".to_string(), json!(resolution_label(width, height)));
            media.insert("width".to_string(), json!(width));
        }
        media.insert("selected".to_string(), json!(true));
        let mut out_part = Map::new();
        let names: &[&str] = if decision {
            &["audioProfile", "deepAnalysisVersion", "id", "requiredBandwidths", "videoProfile"]
        } else {
            &["audioProfile", "id", "videoProfile"]
        };
        for name in names {
            if let Some(value) = part.get(*name).filter(|value| !value.is_null()) {
                out_part.insert(name.to_string(), value.clone());
            }
        }
        out_part.insert("bitrate".to_string(), json!(plan.bitrate()));
        out_part.insert("container".to_string(), json!(plan.container()));
        out_part.insert("duration".to_string(), json!(plan.duration_ms));
        if video.is_some() {
            out_part.insert("height".to_string(), json!(height));
        }
        if dash || file || plan.fmp4 {
            out_part.insert("optimizedForStreaming".to_string(), json!(true));
        }
        if !file {
            out_part.insert("protocol".to_string(), json!(plan.protocol.name()));
        }
        if video.is_some() {
            out_part.insert("width".to_string(), json!(width));
        }
        out_part.insert("decision".to_string(), json!("transcode"));
        out_part.insert("selected".to_string(), json!(true));
        let streams = part
            .get("Stream")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|stream| {
                let mut stream = stream.as_object()?.clone();
                let kind = stream.get("streamType").and_then(Value::as_i64);
                if !decision {
                    stream.shift_remove("requiredBandwidths");
                }
                match (kind, video, audio) {
                    (Some(1), Some(video), _) => {
                        if !video.copy {
                            stream.insert("codec".to_string(), json!("h264"));
                            stream.insert("bitrate".to_string(), json!(video.bitrate));
                            stream.insert("width".to_string(), json!(video.width));
                            stream.insert("height".to_string(), json!(video.height));
                            if video.hdr && plan.tone_mapping.is_some() {
                                for name in ["DOVIPresent", "DOVIProfile", "DOVILevel", "DOVIBLPresent", "DOVIELPresent", "DOVIRPUPresent", "DOVIBLCompatID", "HDR10PlusPresent"] { stream.shift_remove(name); }
                                for (name, value) in [("colorTrc", "bt709"), ("colorPrimaries", "bt709"), ("colorSpace", "bt709")] { stream.insert(name.into(), json!(value)); }
                            }
                            stream.insert("bitDepth".into(), json!(8));
                        }
                        stream.insert("decision".to_string(), json!(if video.copy { "copy" } else { "transcode" }));
                    }
                    (Some(2), _, Some(audio)) => {
                        if !audio.copy {
                            stream.insert("codec".to_string(), json!(audio.codec));
                            stream.insert("channels".to_string(), json!(audio.channels));
                            stream.insert("bitrate".to_string(), json!(audio.bitrate));
                            stream.insert("boostDialog".to_string(), json!(plan.boost_dialog));
                            stream.insert("normalizeLoudness".to_string(), json!(plan.normalize_loudness));
                        }
                        stream.insert("decision".to_string(), json!(if audio.copy { "copy" } else { "transcode" }));
                    }
                    // The reference's rows (`subtitles_s1422.json`): a burned subtitle says
                    // `burn: "1"`, a copied one its `format`, both in the HLS segments.
                    (Some(3), _, _) if plan.subtitle.is_some() && stream.get("index").and_then(Value::as_i64) == plan.subtitle
                        || plan.text_burn.as_ref().is_some_and(|text| stream.get("index").and_then(Value::as_i64) == Some(text.index)) => {
                        stream.insert("burn".to_string(), json!("1"));
                        stream.insert("decision".to_string(), json!("burn"));
                    }
                    // The reference's VobSub rows (`vobsub_s1422.json`): burned, its `format` left
                    // out; muxed, the bitmaps it becomes, `transcode` and in `segments-subs`.
                    (Some(3), _, _) if plan.vobsub.as_ref().is_some_and(|vobsub| stream.get("id").map(string_value).as_deref() == Some(vobsub.id.as_str())) => {
                        stream.shift_remove("_content");
                        if plan.vobsub.as_ref().is_some_and(|vobsub| vobsub.copy) {
                            stream.insert("codec".to_string(), json!("vobsub"));
                            stream.insert("format".to_string(), json!("vobsub"));
                            stream.insert("decision".to_string(), json!("transcode"));
                            stream.insert("location".to_string(), json!("segments-subs"));
                            return Some(Value::Object(stream));
                        }
                        stream.shift_remove("format");
                        stream.insert("burn".to_string(), json!("1"));
                        stream.insert("decision".to_string(), json!("burn"));
                    }
                    // The reference's row for Plex Web's SRT (`web_soft_subtitles_s1436.json`).
                    (Some(3), _, _) if plan.soft_subtitle.is_some() && stream.get("index").and_then(Value::as_i64) == plan.soft_subtitle => {
                        stream.insert("codec".to_string(), json!("ass"));
                        stream.insert("container".to_string(), json!("ass"));
                        stream.insert("format".to_string(), json!("ass"));
                        stream.insert("decision".to_string(), json!("transcode"));
                        stream.insert("location".to_string(), json!("segments-subs"));
                        return Some(Value::Object(stream));
                    }
                    (Some(3), _, _) if plan.matroska && plan.text_subtitle.is_some() && stream.get("index").and_then(Value::as_i64) == plan.text_subtitle => {
                        // A converted subtitle names its new format and says `transcode`, as the
                        // reference's SRT turned ASS for Plex Web does (`subtitles_s1422.json`).
                        if plan.text_to_srt {
                            stream.insert("format".to_string(), json!("srt"));
                            stream.insert("decision".to_string(), json!("transcode"));
                        } else {
                            let codec = stream.get("codec").cloned().unwrap_or(Value::Null);
                            stream.insert("format".to_string(), codec);
                            stream.insert("decision".to_string(), json!("copy"));
                        }
                    }
                    // The reference's sidecar rows keep their `key` (stream 5 there).
                    (Some(3), _, _) if plan.sidecar.as_ref().is_some_and(|sidecar| stream.get("id").map(string_value).as_deref() == Some(sidecar.id.as_str())) => {
                        stream.shift_remove("_content");
                        if Sidecar::burned(plan) {
                            stream.insert("burn".to_string(), json!("1"));
                            stream.insert("decision".to_string(), json!("burn"));
                        } else {
                            let codec = stream.get("codec").cloned().unwrap_or(Value::Null);
                            stream.insert("format".to_string(), codec);
                            stream.insert("decision".to_string(), json!("copy"));
                        }
                    }
                    // Any other subtitle is not carried through a conversion.
                    _ => return None,
                }
                // HLS muxes both into one stream; DASH keeps a representation each.
                let location = match (dash, kind) {
                    _ if progressive => "direct",
                    (false, _) => "segments-av",
                    (_, Some(3)) => "segments-video",
                    (true, Some(1)) => "segments-video",
                    (true, _) => "segments-audio",
                };
                stream.insert("location".to_string(), json!(location));
                Some(Value::Object(stream))
            })
            .collect::<Vec<_>>();
        if !streams.is_empty() {
            out_part.insert("Stream".to_string(), Value::Array(streams));
        }
        out_part.insert("_session".to_string(), json!(true));
        media.insert("Part".to_string(), json!([Value::Object(out_part)]));
        media.insert("_session".to_string(), json!(true));
        Value::Object(media)
    }

    /// The Media a conversion of `key` reads, cut to the asked Part (`mediaIndex`, `partIndex`,
    /// each the first when out of range), with those two indexes.
    fn conversion_media(&self, key: &str, query: &HashMap<String, String>, headers: &HashMap<String, String>) -> Option<(Value, usize, usize)> {
        let row = self.playback_row(key, query, headers)?;
        let media_rows = row.get("Media").and_then(Value::as_array).cloned().unwrap_or_default();
        let index = query.get("mediaIndex").and_then(|value| value.parse::<usize>().ok()).filter(|index| *index < media_rows.len()).unwrap_or(0);
        let mut media = media_rows.get(index).cloned()?;
        let parts = media.get("Part").and_then(Value::as_array).cloned().unwrap_or_default();
        let part_index = query.get("partIndex").and_then(|value| value.parse::<usize>().ok()).filter(|index| *index < parts.len()).unwrap_or(0);
        if let (Some(object), Some(part)) = (media.as_object_mut(), parts.get(part_index)) {
            object.insert("Part".to_string(), json!([part]));
        }
        Some((media, index, part_index))
    }

    /// Whether a bare `start` asks for the http stream: `protocol=http`, or a protocol list or
    /// `*` that `decision::effective_protocol` resolves to http for this client's profile (its
    /// extra applied) and the Part asked for, exactly as the decision resolved it.
    fn bare_start_http(&self, query: &HashMap<String, String>, request: &Request) -> bool {
        let Some(protocol) = query.get("protocol") else { return false };
        if protocol == "http" {
            return true;
        }
        if !(protocol == "*" || protocol.contains(',')) {
            return false;
        }
        let Ok(key) = self.decision_target(query, request) else { return false };
        let Some(name) = ["X-Plex-Client-Profile-Name", "X-Plex-Platform", "X-Plex-Device"]
            .iter()
            .filter_map(|name| query.get(*name).or_else(|| request.headers.get(&name.to_ascii_lowercase())))
            .find(|name| self.decision_profiles.contains_key(name.as_str()))
        else {
            return false;
        };
        let Some((media, _, _)) = self.conversion_media(&key, query, &request.headers) else { return false };
        let extra = query
            .get("X-Plex-Client-Profile-Extra")
            .or_else(|| request.headers.get("x-plex-client-profile-extra"))
            .map_or("", String::as_str);
        let Some(profile) = decision::resolve(&self.decision_profiles, name) else { return false };
        let profile = decision::effective_profile(profile, extra, Some(&media));
        decision::effective_protocol(Some(&profile), protocol, Some(&media)) == "http"
    }

    /// The `/video/:/transcode/universal/*` leaves once there is an encoder; `None` hands
    /// the request back to the encoder-less answers.
    pub(super) fn route_universal(&mut self, segments: &[&str], query: &HashMap<String, String>, request: &Request) -> Option<Response> {
        let transcoder = Arc::clone(self.transcoder.as_ref()?);
        let leaf = segments.get(4).copied().unwrap_or_default();
        // A soft subtitle's stream (`Plan::soft_subtitle`), asked for with the start's own query.
        // Any other session, an unknown one, or one burning its subtitle keeps the measured 400.
        // A session this account decided with `subtitles=auto` and has not started yet is
        // answered as the reference answers it, 200 and the lines once the start comes:
        // Plex Web asks as its decision lands, beside `start.mpd`
        // (`web_soft_subtitles_early_s1436.json`, rex#23). The reference starts the conversion
        // for such a request itself, even with no decision; rex waits for the client's start
        // (`SUBTITLE_START_WAIT`) and wants the decision, as its start does.
        if leaf == "subtitles" && segments.len() == 5 && matches!(request.method.as_str(), "GET" | "HEAD") {
            let id = query.get("session").filter(|id| !id.is_empty())?.clone();
            let (session, expect) = match transcoder.session(&id) {
                Some(session) => {
                    if session.plan.soft_subtitle.is_none() || session.plan.account != self.viewer.id {
                        return None;
                    }
                    let expect = (session.plan.playback.clone(), session.plan.part_id.clone());
                    (Some(session), expect)
                }
                None => {
                    // Plex Web asks for its conversion with `directPlay=0`; a direct play has no
                    // subtitles answer to wait for.
                    if query.get("subtitles").map(String::as_str) != Some("auto") || query.get("directPlay").map(String::as_str) == Some("1") {
                        return None;
                    }
                    let protocol = match query.get("protocol").map(String::as_str) {
                        Some("dash") => "dash",
                        Some("hls") | None => "hls",
                        _ => return None,
                    };
                    let key = self.decision_target(query, request).ok()?;
                    let playback = self.playback_session(query, &request.headers);
                    if !self.decided_sessions.contains(&(sessions::account_session_id(self.viewer.id, &playback), key.clone())) {
                        return None;
                    }
                    // Only a conversion that keeps this subtitle soft is waited for, the one its
                    // start would run: a burn or a direct play has no subtitles answer.
                    let profile = ["X-Plex-Client-Profile-Name", "X-Plex-Platform", "X-Plex-Device"]
                        .iter()
                        .filter_map(|name| query.get(*name).or_else(|| request.headers.get(&name.to_ascii_lowercase())))
                        .find(|name| self.decision_profiles.contains_key(name.as_str()))
                        .cloned()?;
                    let (media, _, _) = self.conversion_media(&key, query, &request.headers)?;
                    let plan = self.transcode_plan(query, &request.headers, &key, &media, &profile, protocol)?;
                    plan.soft_subtitle?;
                    (None, (plan.playback, plan.part_id))
                }
            };
            // The reference's head (`web_soft_subtitles_s1436.json`): ASS, named `text/vtt`, chunked.
            let mut response = Response::bytes(200, "text/vtt");
            response.headers.push(("Transfer-Encoding".to_string(), "chunked".to_string()));
            response.headers.push(("Cache-Control".to_string(), "no-cache".to_string()));
            response.close = true;
            if request.method == "GET" {
                self.pending_subtitles = Some(SubtitleStream { transcoder, id, account: self.viewer.id, expect, session });
            }
            return Some(response);
        }
        // PMS 1.43.4 reopens a running DASH manifest by session alone, without a token.
        // Unknown and stopped ids answer 400 (dash_manifest_session.json).
        if leaf == "start.mpd" && !query.contains_key("path") && query.contains_key("session") {
            if segments.len() != 5 || !matches!(request.method.as_str(), "GET" | "HEAD") {
                return Some(Response::error(404, "rex: not found"));
            }
            let session = query.get("session").and_then(|id| transcoder.session(id)).filter(|session| !session.preparing);
            let Some(session) = session else {
                return Some(Response::error(400, "rex: no session"));
            };
            let (manifest, content_type) = match session.plan.protocol {
                Protocol::Dash => (session.plan.mpd(&session.id, session.started), "application/dash+xml"),
                Protocol::Hls => {
                    let mut plan = session.plan.clone();
                    plan.incomplete_segments = query.get("X-Plex-Incomplete-Segments").is_some_and(|value| value == "1");
                    (plan.master_playlist(&session.id), "application/vnd.apple.mpegurl")
                }
                _ => return Some(Response::error(400, "rex: no manifest")),
            };
            session.touch();
            let mut response = Response::bytes(200, content_type);
            response.body = manifest.into_bytes();
            response.headers.push(("Cache-Control".to_string(), "no-cache".to_string()));
            return Some(response);
        }
        match leaf {
            // Plex Desktop names no extension for `http` (its web client's `{dash: ".mpd",
            // hls: ".m3u8", http: ""}`); a bare `start` for any other protocol stays refused.
            // Plezy's music quality presets ask for one MP3 at `start.mp3` (plexav, `plezy_http_mp3.json`).
            // A list or `*` the decision resolved to http comes back with the protocol as sent
            // (rex#21's cast case): resolved here as the decision resolved it (`bare_start_http`).
            "start.m3u8" | "start.mpd" | "start" | "start.mp3" if leaf != "start" || self.bare_start_http(query, request) => {
                let protocol = match leaf {
                    "start.mpd" => "dash",
                    "start" | "start.mp3" => "http",
                    _ => "hls",
                };
                let key = match self.decision_target(query, request) {
                    Ok(key) => key,
                    Err(response) => return Some(response),
                };
                let playback = self.playback_session(query, &request.headers);
                if !self.decided_sessions.contains(&(sessions::account_session_id(self.viewer.id, &playback), key.clone())) {
                    return Some(Response::error(400, "rex: no decision for this session"));
                }
                let profile = ["X-Plex-Client-Profile-Name", "X-Plex-Platform", "X-Plex-Device"]
                    .iter()
                    .filter_map(|name| query.get(*name).or_else(|| request.headers.get(&name.to_ascii_lowercase())))
                    .find(|name| self.decision_profiles.contains_key(name.as_str()))
                    .cloned()?;
                let (media, index, part_index) = self.conversion_media(&key, query, &request.headers)?;
                let plan = if segments.first() == Some(&"music") {
                    self.music_plan(query, &request.headers, &key, &media, protocol)?
                } else {
                    self.transcode_plan(query, &request.headers, &key, &media, &profile, protocol)?
                };
                if self.over_conversion_cap(&plan) {
                    return Some(Response::error(503, "rex: the simultaneous conversion limit is reached"));
                }
                if let Err(error) = self.reserve_stream_admission(query, &request.headers, self.playback_lan(&request.headers), plan.bitrate()) {
                    return Some(Response::error(503, error.reason()));
                }
                let id = query.get("session").filter(|id| !id.is_empty()).cloned().unwrap_or_else(|| playback.clone());
                if segments.first() == Some(&"video") {
                    info!("PLAYBACK start session={} mediaIndex={index} partIndex={part_index} {}",
                        playback_report::session_tag(self.viewer.id, &id, &key), plan.playback_summary());
                }
                let content_type = match plan.protocol {
                    Protocol::Hls => "application/vnd.apple.mpegurl",
                    Protocol::Dash => "application/dash+xml",
                    Protocol::Http => if plan.matroska { "video/x-matroska" } else { "audio/mpeg" },
                    Protocol::File => return Some(Response::error(400, "rex: bad request")),
                };
                info!(
                    "TRANSCODE {id} start {} video={} audio={}",
                    logging::py_opt(query.get("path")),
                    plan.video.as_ref().map_or("none".to_string(), |video| if video.copy { format!("copy {}", video.source_codec) } else { format!("{}->h264 {}x{} {}k", video.source_codec, video.width, video.height, video.bitrate) }),
                    plan.audio.as_ref().map_or("none".to_string(), |audio| if audio.copy { format!("copy {}", audio.codec) } else { format!("{}->{} {}ch", audio.source_codec, audio.codec, audio.channels) }),
                );
                if plan.protocol == Protocol::Http {
                    let offset = query.get("offset").and_then(|value| value.parse::<f64>().ok()).filter(|value| value.is_finite() && *value > 0.0).map_or(0, |value| value as i64);
                    match transcoder.open_stream(&id, plan, offset) {
                        Ok(stream) => self.pending_stream = Some(stream),
                        Err(error) => {
                            self.release_stream_admission(self.viewer.id, &playback);
                            error!("TRANSCODE {id}: {error}");
                            return Some(Response::error(500, "rex: transcode failed"));
                        }
                    }
                    // plexlab's head (`http_mkv_s1434.json`); the body is chunked as it is made.
                    let mut response = Response::bytes(200, content_type);
                    response.headers.push(("Accept-Ranges".to_string(), "none".to_string()));
                    response.headers.push(("Transfer-Encoding".to_string(), "chunked".to_string()));
                    response.headers.push(("Cache-Control".to_string(), "no-cache".to_string()));
                    response.close = true;
                    return Some(response);
                }
                if plan.protocol == Protocol::Dash && !plan.live() && plan.video.as_ref().is_some_and(|video| video.copy) {
                    match transcoder.register(&id, plan.clone(), true) {
                        Ok(session) => self.pending_dash_start = Some(DashStart { session, plan, transcoder }),
                        Err(error) => {
                            self.release_stream_admission(self.viewer.id, &playback);
                            error!("TRANSCODE {id}: {error}");
                            return Some(Response::error(500, "rex: transcode failed"));
                        }
                    }
                    return Some(Response::bytes(200, content_type));
                }
                let session = match transcoder.start(&id, plan) {
                    Ok(session) => session,
                    Err(error) => {
                        self.release_stream_admission(self.viewer.id, &playback);
                        error!("TRANSCODE {id}: {error}");
                        return Some(Response::error(500, "rex: transcode failed"));
                    }
                };
                let manifest = match session.plan.protocol {
                    Protocol::Dash => session.plan.mpd(&session.id, session.started),
                    _ => session.plan.master_playlist(&session.id),
                };
                let mut response = Response::bytes(200, content_type);
                response.body = manifest.into_bytes();
                response.headers.push(("Cache-Control".to_string(), "no-cache".to_string()));
                Some(response)
            }
            "session" => {
                let id = segments.get(5).copied().unwrap_or_default();
                // The reference answers a live session's playlist 404 to POST, PUT and DELETE.
                let Some(session) = transcoder.session(id).filter(|session| !session.preparing && matches!(request.method.as_str(), "GET" | "HEAD")) else {
                    return Some(Response::error(404, "rex: not found"));
                };
                match (segments.get(6).copied(), segments.get(7).copied(), segments.len()) {
                    (Some("base"), Some("index.m3u8"), 8) => {
                        session.touch();
                        let mut response = Response::bytes(200, "application/vnd.apple.mpegurl");
                        response.body = match session.live_window() {
                            Some((first, last, ended)) => session.plan.live_playlist(first, last, ended),
                            None => session.plan.media_playlist(),
                        }
                        .into_bytes();
                        response.headers.push(("Cache-Control".to_string(), "no-cache".to_string()));
                        Some(response)
                    }
                    // Matroska's `EXT-X-MAP` header, `application/octet-stream` on the
                    // reference while its clusters stay `video/MP2T` (`subtitles_s1422.json`).
                    (Some("base"), Some("header"), 8) if session.plan.matroska || session.plan.fmp4 => {
                        let mut response = Response::bytes(200, "application/octet-stream");
                        response.headers.push(("Cache-Control".to_string(), "no-cache".to_string()));
                        response.headers.push(("Accept-Ranges".to_string(), "bytes".to_string()));
                        response.close = true;
                        self.pending_segment = Some(SegmentPlan { session, index: 0, rep: 0, header: true, transcoder });
                        Some(response)
                    }
                    (Some("base"), Some(name), 8) if name.ends_with(".ts") => {
                        let Ok(index) = name.trim_end_matches(".ts").parse::<i64>() else {
                            return Some(Response::error(404, "rex: not found"));
                        };
                        let mut response = Response::bytes(200, "video/MP2T");
                        response.headers.push(("Cache-Control".to_string(), "no-cache".to_string()));
                        response.headers.push(("Accept-Ranges".to_string(), "bytes".to_string()));
                        response.close = true;
                        self.pending_segment = Some(SegmentPlan { session, index, rep: 0, header: false, transcoder });
                        Some(response)
                    }
                    // DASH: `session/<id>/<rep>/header` and `session/<id>/<rep>/<n>.m4s`,
                    // both `application/octet-stream` on the reference.
                    (Some(rep), Some(name), 8) if session.plan.protocol == Protocol::Dash => {
                        let Ok(rep) = rep.parse::<usize>() else {
                            return Some(Response::error(404, "rex: not found"));
                        };
                        let index = if name == "header" {
                            None
                        } else {
                            match name.strip_suffix(".m4s").and_then(|stem| stem.parse::<i64>().ok()) {
                                Some(index) => Some(index),
                                None => return Some(Response::error(404, "rex: not found")),
                            }
                        };
                        let mut response = Response::bytes(200, "application/octet-stream");
                        response.headers.push(("Cache-Control".to_string(), "no-cache".to_string()));
                        response.headers.push(("Accept-Ranges".to_string(), "bytes".to_string()));
                        // PMS keeps completed DASH segments open for subsequent
                        // Range reads. Closing each slice repeatedly restarts TCP/TLS
                        // and can make high-bitrate video download slower than playback.
                        self.pending_segment = Some(SegmentPlan { session, index: index.unwrap_or(0), rep, header: index.is_none(), transcoder });
                        Some(response)
                    }
                    _ => Some(Response::error(404, "rex: not found")),
                }
            }
            "ping" | "stop" => {
                let id = query.get("session")?.clone();
                let playback = transcoder.session(&id).map(|session| (session.plan.account, session.plan.playback.clone()));
                let known = if leaf == "ping" { transcoder.ping(&id) } else { transcoder.stop(&id) };
                if leaf == "stop" {
                    if let Some((account, playback)) = playback {
                        self.release_stream_admission(account, &playback);
                        if let Some(entry) = self.sessions.get_mut(&sessions::account_session_id(account, &playback)) {
                            entry.player.insert("state".into(), json!("stopped"));
                        }
                    }
                }
                Some(if known { Response::empty(200) } else { Response::error(404, "rex: not found") })
            }
            _ => None,
        }
    }

    /// `/transcode/sessions` and `/transcode/sessions/{id}` with an encoder.
    pub(super) fn route_transcode_sessions(&mut self, id: Option<&str>, method: &str) -> Response {
        let Some(transcoder) = self.transcoder.clone() else {
            return match id {
                None => Response::json(200, json!({"MediaContainer": {"size": 0}})),
                Some(_) => Response::error(404, "rex: not found"),
            };
        };
        let hardware = transcoder.hardware();
        match id {
            None => {
                let rows = transcoder.sessions().iter().map(|session| transcode_session_row(session, &hardware, false)).collect::<Vec<_>>();
                let mut fields = Map::new();
                fields.insert("size".to_string(), json!(rows.len()));
                if !rows.is_empty() {
                    fields.insert("TranscodeSession".to_string(), Value::Array(rows));
                }
                Response::json(200, json!({"MediaContainer": fields}))
            }
            Some(id) => match (transcoder.session(id), method) {
                (Some(_), "DELETE") => {
                    transcoder.stop(id);
                    Response::empty(200)
                }
                (Some(session), _) => Response::json(
                    200,
                    json!({"MediaContainer": {"size": 1, "TranscodeSession": [transcode_session_row(&session, &hardware, false)]}}),
                ),
                (None, _) => Response::error(404, "rex: not found"),
            },
        }
    }

    /// What a timeline beat carries about a live conversion (measured on plexscratch):
    /// the `TranscodeSession`, a `Bandwidth` of ~1.05x the OUTPUT bitrate labelled with
    /// the output's resolution, and a conversion that died as `terminationCode 4006`.
    /// A `stopped` beat ends the conversion.
    pub(super) fn timeline_transcode(&self, account: i64, playback: &str, key: &str, state: &str, fields: &mut Map<String, Value>) {
        let Some(transcoder) = self.transcoder.as_ref() else {
            return;
        };
        if state == "stopped" {
            transcoder.stop_playback(account, playback);
            return;
        }
        let Some(session) = transcoder.for_playback(account, playback).filter(|session| session.plan.rating_key == key) else {
            return;
        };
        session.touch();
        let (width, height) = session.plan.video.as_ref().map_or((0, 0), |video| (video.width, video.height));
        fields.insert(
            "Bandwidths".to_string(),
            json!([{"Bandwidth": [{"time": 0,
                                   "bandwidth": (session.plan.bitrate() as f64 * 1.05).round() as i64,
                                   "resolution": resolution_label(width, height)}]}]),
        );
        if session.errored() {
            fields.insert("terminationCode".to_string(), json!(4006));
            fields.insert("terminationText".to_string(), json!("Conversion failed. The transcoder exited due to an error."));
        }
        fields.insert("TranscodeSession".to_string(), json!([transcode_session_row(&session, &transcoder.hardware(), true)]));
    }

    /// A Now Playing row whose player is watching a conversion: the converted Media and
    /// the `TranscodeSession` after `Session`, as the reference lists it.
    pub(super) fn session_transcode(&self, account: i64, playback: &str, key: &str, object: &mut Map<String, Value>) {
        let Some(transcoder) = self.transcoder.as_ref() else {
            return;
        };
        let Some(session) = transcoder.for_playback(account, playback).filter(|session| session.plan.rating_key == key) else {
            return;
        };
        // The Media and Part it converts: the second Part of an episode in parts showed the first's
        // id and streams under the second's duration (rex-fun's Monk S01E01, 2026-11-01).
        let rows = object.get("Media").and_then(Value::as_array).cloned().unwrap_or_default();
        let playing = rows.iter().find_map(|media| {
            let part = media.get("Part")?.as_array()?.iter().find(|part| part.get("id").map(string_value) == Some(session.plan.part_id.clone()))?;
            let mut media = media.clone();
            media["Part"] = json!([part]);
            Some(media)
        });
        if let Some(media) = playing.or_else(|| rows.first().cloned()) {
            object.insert("Media".to_string(), json!([self.converted_media(&media, &session.plan, false)]));
        }
        // A converting session's bandwidth is ~1.05x the OUTPUT (509 for 485 kbps,
        // `scratch_copy_mkv.json`), not direct play's ~2.1x the source.
        if let Some(entry) = object.get_mut("Session").and_then(Value::as_object_mut) {
            entry.insert("bandwidth".to_string(), json!((session.plan.bitrate() as f64 * 1.05).round() as i64));
        }
        object.insert("TranscodeSession".to_string(), transcode_session_row(&session, &transcoder.hardware(), true));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(copy: bool, duration_ms: i64) -> Plan {
        Plan {
            rating_key: "1".into(),
            part_id: "10".into(),
            url: "http://zurg/dav/movies/a.mkv".into(),
            auth: None,
            duration_ms,
            video: Some(VideoPlan {
                index: 0,
                copy,
                source_codec: "hevc".into(),
                bit_depth: 8,
                hdr: false,
                width: 1280,
                height: 720,
                bitrate: 4000,
                frame_rate: 23.976,
                slow: false,
                source_profile: "main".into(),
                source_level: 120,
                interlaced: false,
            }),
            audio: Some(AudioPlan { index: 1, ordinal: 0, copy: false, source_codec: "eac3".into(), codec: "aac".into(), convert_to: "aac".into(), channels: 2, bitrate: 192, sampling_rate: 48000 }),
            subtitle: None,
            matroska: false,
            fmp4: false,
            text_subtitle: None,
            text_to_srt: false,
            sidecar: None,
            vobsub: None,
            text_burn: None,
            soft_subtitle: None,
            incomplete_segments: true,
            copyts: false,
            segment_length: None,
            silent_audio: false,
            account: accounts::OWNER,
            playback: "p".into(),
            protocol: Protocol::Hls,
            hardware_decode: true,
            hardware_encode: true,
            tone_mapping: Some("bt2390".into()),
            boost_dialog: false,
            normalize_loudness: false,
            playout: None,
        }
    }

    #[test]
    fn playback_report_follows_the_conversion_plan() {
        let mut p = plan(true, 60_000);
        assert_eq!(p.playback_summary()["pipeline"], "audio conversion");
        p.audio.as_mut().unwrap().copy = true;
        assert_eq!(p.playback_summary()["pipeline"], "remux");
        p.video.as_mut().unwrap().copy = false;
        p.subtitle = Some(2);
        let report = p.playback_summary();
        assert_eq!(report["pipeline"], "video transcode");
        assert_eq!(report["subtitles"], "burn");
        assert!(!report.to_string().contains(&p.url));
    }

    #[test]
    fn an_audio_codec_rex_has_no_encoder_for_is_refused_not_handed_to_ffmpeg() {
        assert_eq!(audio_encoder("aac%2cac3%2ceac3%2cmp3"), None);
        assert_eq!(audio_encoder("-i"), None);
        assert_eq!(audio_encoder("dca"), None);
        assert_eq!(audio_encoder("opus"), Some("libopus"));
        assert_eq!(audio_encoder("ac3"), Some("ac3"));
    }

    #[test]
    fn a_copied_chunk_says_where_it_ends_in_its_sidx() {
        let hex = |text: &str| (0..text.len()).step_by(2).map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap()).collect::<Vec<u8>>();
        // FFmpeg 8.1's first video chunk (`styp`, `sidx`) of a 12 s-GOP file remuxed in 5 s
        // segments: 0.023 s to 12.023 s, past the second slot's end, so the next chunk is a slot late.
        let late = hex("00000018737479706d736468000000006d7364686d7369780000003473696478010000000000000100003e800000000000000170000000000000000000000001002916130002ee0080000000");
        assert!((chunk_end(&late).unwrap() - 12.023).abs() < 0.001);
        // A 2 s-GOP file's run from segment 4 (`-ss 20`, `-output_ts_offset 20`): 20 s to 26 s.
        let fine = hex("00000018737479706d736468000000006d7364686d7369780000003473696478010000000000000100003e80000000000004e2000000000000000000000000010014769b0001770080000000");
        assert!((chunk_end(&fine).unwrap() - 26.0).abs() < 0.001);
        assert_eq!(chunk_end(&late[..60]), None);
        assert_eq!(chunk_end(b""), None);
    }

    #[test]
    fn http_streams_matroska_to_stdout_from_its_offset() {
        // Plex Desktop's `protocol=http` (`http_mkv_s1434.json`): one Matroska stream, no
        // segments, timestamps on the title's clock with `copyts=1` and from 0 without.
        assert_eq!(Protocol::parse("http"), Some(Protocol::Http));
        let mut stream = plan(false, 600_000);
        stream.protocol = Protocol::Http;
        stream.matroska = true;
        let args = ffmpeg_args(&stream, Path::Software, &Hardware::software(), 42, std::path::Path::new("/tmp/s"));
        assert!(args.ends_with(&["-f".to_string(), "matroska".to_string(), "pipe:1".to_string()]), "{args:?}");
        assert!(!args.iter().any(|arg| arg == "-progress" || arg == "segment"), "{args:?}");
        let at = args.iter().position(|arg| arg == "-ss").unwrap();
        assert_eq!(args[at + 1], "42");
        assert!(!args.iter().any(|arg| arg == "-output_ts_offset"));
        stream.copyts = true;
        let args = ffmpeg_args(&stream, Path::Software, &Hardware::software(), 42, std::path::Path::new("/tmp/s"));
        let at = args.iter().position(|arg| arg == "-output_ts_offset").unwrap();
        assert_eq!(args[at + 1], "42");
    }

    #[test]
    fn a_copied_video_in_a_matroska_stream_gets_the_timestamps_its_source_left_out() {
        // YouTube's HLS has a P-frame per GOP with no pts or dts; Matroska refuses it with
        // "Can't write packet with unknown timestamp" and the cast stream died ~9 s in.
        let mut stream = plan(true, 600_000);
        stream.protocol = Protocol::Http;
        stream.matroska = true;
        stream.url = "http://source/live/1.m3u8".into();
        stream.video.as_mut().unwrap().source_codec = "h264".into();
        let able = Hardware { fills_timestamps: true, ..Hardware::software() };
        let args = ffmpeg_args(&stream, Path::Software, &able, 0, std::path::Path::new("/tmp/s"));
        let at = args.iter().position(|arg| arg == "-bsf:v").expect("a copied video in a Matroska stream is re-timed");
        // FFmpeg's own escape for a comma inside a filter expression is one backslash.
        assert_eq!(args[at + 1], MISSING_TIMESTAMPS);
        assert!(args[at + 1].contains("PREV_OUTDTS") && !args[at + 1].contains("PREV_INDTS"));
        assert!(at < args.iter().position(|arg| arg == "-f").unwrap(), "{args:?}");
        // Only a copied stream has the source's timestamps; a converted one makes its own.
        let mut converted = stream.clone();
        converted.video.as_mut().unwrap().copy = false;
        converted.protocol = Protocol::Http;
        converted.matroska = true;
        let args = ffmpeg_args(&converted, Path::Software, &able, 0, std::path::Path::new("/tmp/s"));
        assert!(!args.iter().any(|arg| arg == "-bsf:v"), "{args:?}");
        // And only the Matroska stream: the HLS and DASH muxers take what they are given.
        let mut hls = stream.clone();
        hls.protocol = Protocol::Hls;
        hls.matroska = false;
        let args = ffmpeg_args(&hls, Path::Software, &able, 0, std::path::Path::new("/tmp/s"));
        assert!(!args.iter().any(|arg| arg == "-bsf:v"), "{args:?}");
        // Nor for an FFmpeg whose `setts` cannot read it: that would refuse every copied stream.
        let args = ffmpeg_args(&stream, Path::Software, &Hardware::software(), 0, std::path::Path::new("/tmp/s"));
        assert!(!args.iter().any(|arg| arg == "-bsf:v"), "{args:?}");
        // Nor for a file, whose times are its container's, nor for a codec `dts2pts` cannot read.
        let mut file = stream.clone();
        file.url = "http://source/film.mkv".into();
        let mut hevc = stream.clone();
        hevc.video.as_mut().unwrap().source_codec = "hevc".into();
        let mut slow = stream.clone();
        slow.video.as_mut().unwrap().slow = true;
        for other in [file, hevc, slow] {
            let args = ffmpeg_args(&other, Path::Software, &able, 0, std::path::Path::new("/tmp/s"));
            assert!(!args.iter().any(|arg| arg == "-bsf:v"), "{args:?}");
        }
    }

    #[test]
    fn fitted_copy_gaps_leave_a_second_of_margin_without_conversion() {
        for (gap, seconds) in [(0, 5), (4499, 5), (4500, 6), (4920, 6), (5000, 6), (12_001, 14), (20_000, 21), (90_000, 91), (120_000, 121), (120_001, 5), (7_200_000, 5)] {
            let mut copy = plan(true, 90_000);
            copy.protocol = Protocol::Dash;
            copy.fit_copy_gap(gap).unwrap();
            assert_eq!(copy.segment_seconds(), seconds);
        }
        let mut copy = plan(true, 90_000);
        copy.protocol = Protocol::Dash;
        copy.fit_copy_gap(90_000).unwrap();
        // Past the cap, a gap no u32 holds included, the slot it had stays and nothing errs.
        copy.fit_copy_gap(i64::MAX).unwrap();
        assert_eq!(copy.segment_seconds(), 91);
        assert!(copy.video.as_ref().unwrap().copy);
        // The slot grows; what the player must buffer before it plays does not.
        let manifest = copy.mpd("fitted", 0.0);
        assert!(manifest.contains("duration=\"91\"") && manifest.contains("maxSegmentDuration=\"PT182S\"") && manifest.contains("minBufferTime=\"PT5S\""), "{manifest}");
    }

    #[test]
    fn mpd_matches_the_recorded_shape() {
        // plexscratch's DASH remux of Sintel for Plex Web 4.147.1's request.
        let recorded: Value = serde_json::from_str(include_str!("../../../tests/fixtures/transcode/scratch_dash_copy.json")).unwrap();
        let body = recorded["exchanges"][1]["res_body"].as_str().unwrap();
        let mut copy = plan(true, 1800690);
        copy.protocol = Protocol::Dash;
        if let Some(video) = copy.video.as_mut() {
            video.source_codec = "h264".into();
            video.source_profile = "high".into();
            video.source_level = 40;
            video.width = 1920;
            video.height = 1080;
            video.bitrate = 401;
        }
        if let Some(audio) = copy.audio.as_mut() {
            audio.copy = true;
            audio.channels = 1;
            audio.bitrate = 84;
            audio.sampling_rate = 44100;
        }
        // Byte for byte the reference's, but for `minBufferTime`, which is ours (`mpd`).
        assert_eq!(copy.mpd("rexdashdash-cop", 0.0), body.replace("minBufferTime=\"PT10S\"", "minBufferTime=\"PT5S\""));
    }

    #[test]
    fn bounded_requests_follow_the_probe() {
        let video_plan = plan(false, 60_000);
        let joined = |hardware: &Hardware| ffmpeg_args(&video_plan, Path::Software, hardware, 0, std::path::Path::new("/tmp/x")).join(" ");
        assert!(!joined(&Hardware::software()).contains("-request_size"));
        let bounded = Hardware { bounded_http: true, ..Hardware::software() };
        let args = joined(&bounded);
        // Input options: before `-i`, or FFmpeg applies them to the output.
        let at = args.find("-request_size 8388608").expect("bounded requests");
        assert!(args.contains("-initial_request_size 1048576") && at < args.find(" -i ").unwrap(), "{args}");
    }

    #[test]
    fn an_hls_source_is_read_leniently_where_ffmpeg_can() {
        let mut hls = plan(false, 60_000);
        hls.url = "http://127.0.0.1/stremio/live-tv/channels/channels-pp-live-x.m3u8".into();
        let lenient = Hardware { hls_lenient: true, ..Hardware::software() };
        let args = ffmpeg_args(&hls, Path::Software, &lenient, 0, std::path::Path::new("/tmp/x")).join(" ");
        assert!(args.contains("-extension_picky 0") && args.find("-extension_picky").unwrap() < args.find(" -i ").unwrap(), "{args}");
        // An FFmpeg without the option refuses to start with it; a file is no playlist.
        assert!(!ffmpeg_args(&hls, Path::Software, &Hardware::software(), 0, std::path::Path::new("/tmp/x")).join(" ").contains("extension_picky"));
        assert!(!ffmpeg_args(&plan(false, 60_000), Path::Software, &lenient, 0, std::path::Path::new("/tmp/x")).join(" ").contains("extension_picky"));
    }

    #[test]
    fn a_dash_run_keeps_the_titles_clock() {
        let mut dash = plan(false, 60_000);
        dash.protocol = Protocol::Dash;
        assert_eq!(dash.segment_seconds(), 2);
        let joined = ffmpeg_args(&dash, Path::Software, &Hardware::software(), 3, std::path::Path::new("/tmp/x")).join(" ");
        assert!(joined.contains("-ss 6 -i"), "{joined}");
        assert!(joined.contains("-output_ts_offset 6 -f dash -format_options movflags=+frag_discont -seg_duration 2"), "{joined}");
        assert!(joined.contains("/tmp/x/r3/manifest.mpd"), "{joined}");
        // FFmpeg's DASH muxer splits the manifest path on '/' only.
        let output = ffmpeg_args(&dash, Path::Software, &Hardware::software(), 3, &std::env::temp_dir().join("x"));
        assert!(!output.last().unwrap().contains('\\'), "{output:?}");
        assert!(joined.contains("expr:gte(t,n_forced*2)"), "{joined}");
        assert!(!joined.contains("-f segment"));
    }

    #[test]
    fn media_playlist_matches_the_recorded_shape() {
        // plexscratch's copy of Sintel: 1800.69 s in 10 s segments is 180 of 10 and a
        // last one of 1, then ENDLIST.
        let recorded: Value = serde_json::from_str(include_str!("../../../tests/fixtures/transcode/scratch_copy_mkv.json")).unwrap();
        let body = recorded["exchanges"][3]["res_body"].as_str().unwrap();
        assert_eq!(plan(true, 1800690).media_playlist(), body);
    }

    #[test]
    fn a_live_source_plays_on_without_an_end() {
        // A live channel's HLS has no duration (usatv's ABC, tests/fixtures/transcode/
        // live_hls_probe.json): its playlist was the whole "title", one segment and ENDLIST,
        // so Plex for Android and Plezy stopped after ~10 s (rex live test, 2026-10-24).
        let probe: Value = serde_json::from_str(include_str!("../../../tests/fixtures/transcode/live_hls_probe.json")).unwrap();
        assert!(probe["probe"]["format"]["format_name"] == "hls" && probe["probe"]["format"].get("duration").is_none());
        let live = plan(true, 0);
        assert!(live.live() && !plan(true, 1800690).live());
        assert_eq!(live.segment_seconds(), 4);
        let playlist = live.live_playlist(3, 9, false);
        assert!(playlist.contains("#EXT-X-MEDIA-SEQUENCE:3\n#EXTINF:4, nodesc\n00003.ts\n"), "{playlist}");
        assert!(playlist.ends_with("00009.ts\n") && !playlist.contains("ENDLIST"), "{playlist}");
        assert!(live.live_playlist(3, 9, true).ends_with("#EXT-X-ENDLIST\n"));
        // A restart after a dropped read cannot seek a broadcast: it reads the live edge and
        // numbers on from where the run stopped.
        let joined = ffmpeg_args(&live, Path::Software, &Hardware::software(), 5, std::path::Path::new("/tmp/x")).join(" ");
        assert!(!joined.contains("-ss 20") && joined.contains("-segment_start_number 5 -segment_time 4 -initial_offset 20"), "{joined}");
    }

    #[test]
    fn master_playlist_matches_the_recorded_shape() {
        let recorded: Value = serde_json::from_str(include_str!("../../../tests/fixtures/transcode/scratch_copy_mkv.json")).unwrap();
        let body = recorded["exchanges"][2]["res_body"].as_str().unwrap();
        let mut copy = plan(true, 1800690);
        if let Some(video) = copy.video.as_mut() {
            video.width = 1920;
            video.height = 1080;
            video.frame_rate = 24.0;
            video.bitrate = 401;
        }
        if let Some(audio) = copy.audio.as_mut() {
            audio.bitrate = 84;
        }
        assert_eq!(copy.master_playlist("rexcapcopy-mkv"), body);
    }

    #[test]
    fn a_seek_restart_cuts_on_absolute_boundaries() {
        let dir = std::path::Path::new("/tmp/x");
        let args = ffmpeg_args(&plan(false, 60_000), Path::Software, &Hardware::software(), 5, dir);
        let joined = args.join(" ");
        assert!(joined.contains("-ss 10 -i"), "{joined}");
        assert!(joined.contains("-segment_start_number 5 -segment_time 2 -initial_offset 10"), "{joined}");
        assert!(!joined.contains("-copyts"));
        assert!(joined.contains("expr:gte(t,n_forced*2)"));
        assert!(!joined.contains("-noaccurate_seek"));
        assert!(!joined.contains("-ss 0"), "a converted audio stream is cut by the decode: {joined}");
        let mut copied = plan(false, 60_000);
        if let Some(audio) = copied.audio.as_mut() {
            audio.copy = true;
        }
        let seek = ffmpeg_args(&copied, Path::Software, &Hardware::software(), 5, dir).join(" ");
        assert!(seek.contains("-c:a copy -ss 0 -sn"), "{seek}");
        let start = ffmpeg_args(&copied, Path::Software, &Hardware::software(), 0, dir).join(" ");
        assert!(!start.contains("-ss"), "{start}");
    }

    #[test]
    fn a_remux_copies_and_seeks_to_the_keyframe() {
        let args = ffmpeg_args(&plan(true, 60_000), Path::Software, &Hardware::software(), 2, std::path::Path::new("/tmp/x")).join(" ");
        assert!(args.contains("-c:v copy"));
        assert!(args.contains("-ss 20 -noaccurate_seek"));
        assert!(!args.contains("force_key_frames"));
    }

    #[test]
    fn an_interlaced_picture_is_deinterlaced_on_every_path() {
        // plexscratch deinterlaces with `yadif` before it scales (`interlaced_s1434.json`).
        let mut interlaced = plan(false, 60_000);
        interlaced.video.as_mut().unwrap().interlaced = true;
        let tmp = std::path::Path::new("/tmp/x");
        let software = ffmpeg_args(&interlaced, Path::Software, &Hardware::software(), 0, tmp).join(" ");
        assert!(software.contains("-vf yadif,scale=1280:720"), "{software}");
        let filters = HashSet::from(["deinterlace_vaapi".to_string(), "yadif_cuda".to_string()]);
        let vaapi = Hardware { accel: Accel::Vaapi("/dev/dri/renderD128".into()), decode: HashSet::from(["hevc".to_string()]), encode: true, filters: filters.clone(), ..Hardware::software() };
        assert_eq!(ladder(&interlaced, &vaapi)[0], Path::Full);
        let full = ffmpeg_args(&interlaced, Path::Full, &vaapi, 0, tmp).join(" ");
        assert!(full.contains("deinterlace_vaapi,scale_vaapi=w=1280:h=720:format=nv12"), "{full}");
        let upload = ffmpeg_args(&interlaced, Path::EncodeOnly, &vaapi, 0, tmp).join(" ");
        assert!(upload.contains("yadif,") && upload.contains("hwupload,scale_vaapi"), "{upload}");
        let cuda = Hardware { accel: Accel::Cuda, decode: HashSet::from(["hevc".to_string()]), encode: true, filters, ..Hardware::software() };
        assert!(ffmpeg_args(&interlaced, Path::Full, &cuda, 0, tmp).join(" ").contains("yadif_cuda,scale_cuda"));
        // A device without its deinterlacer keeps the picture off it: CPU decode and yadif.
        let without = Hardware { filters: HashSet::new(), ..vaapi.clone() };
        assert_eq!(ladder(&interlaced, &without), vec![Path::EncodeOnly, Path::Software]);
        // A progressive picture is not touched.
        assert!(!ffmpeg_args(&plan(false, 60_000), Path::Full, &vaapi, 0, tmp).join(" ").contains("deinterlace"));
    }

    #[test]
    fn a_burned_image_subtitle_stays_on_the_device_where_it_overlays_there() {
        let tmp = std::path::Path::new("/tmp/x");
        let mut burned = plan(false, 60_000);
        burned.subtitle = Some(5);
        burned.video.as_mut().unwrap().hdr = true;
        let vaapi = Hardware { accel: Accel::Vaapi("/dev/dri/renderD128".into()), decode: HashSet::from(["hevc".to_string()]), encode: true, tonemapx: true, opencl_tonemap: true, alpha_subtitles: true, ..Hardware::software() };
        assert_eq!(ladder(&burned, &vaapi), vec![Path::Full, Path::EncodeOnly, Path::Software]);
        let full = ffmpeg_args(&burned, Path::Full, &vaapi, 0, tmp).join(" ");
        assert!(full.contains("-hwaccel vaapi"), "{full}");
        assert!(full.contains("[0:0]scale_vaapi=w=1280:h=720:format=p010,hwmap=derive_device=opencl"), "{full}");
        assert!(full.contains("[0:5]scale=1280:720,format=yuva420p,hwupload[sub];[main][sub]overlay_vaapi=eof_action=pass[v]"), "{full}");
        // The CPU paths overlay the bitmap on CPU frames at the source's size, as before.
        let software = ffmpeg_args(&burned, Path::EncodeOnly, &vaapi, 0, tmp).join(" ");
        assert!(software.contains("[0:0][0:5]overlay=eof_action=pass,"), "{software}");
        // A device FFmpeg that cannot overlay with alpha, or CUDA, decodes on the CPU.
        assert_eq!(ladder(&burned, &Hardware { alpha_subtitles: false, ..vaapi.clone() })[0], Path::EncodeOnly);
        assert_eq!(ladder(&burned, &Hardware { accel: Accel::Cuda, ..vaapi.clone() })[0], Path::EncodeOnly);
    }

    #[test]
    fn the_device_path_keeps_frames_on_the_device() {
        let hardware = Hardware { accel: Accel::Vaapi("/dev/dri/renderD128".into()), decode: HashSet::from(["hevc".to_string()]), encode: true, tonemapx: true, ..Hardware::software() };
        let video_plan = plan(false, 60_000);
        assert_eq!(ladder(&video_plan, &hardware), vec![Path::Full, Path::EncodeOnly, Path::Software]);
        let full = ffmpeg_args(&video_plan, Path::Full, &hardware, 0, std::path::Path::new("/tmp/x")).join(" ");
        assert!(full.contains("-hwaccel_output_format vaapi"));
        assert!(full.contains("scale_vaapi=w=1280:h=720:format=nv12"));
        assert!(full.contains("h264_vaapi"));
        let upload = ffmpeg_args(&video_plan, Path::EncodeOnly, &hardware, 0, std::path::Path::new("/tmp/x")).join(" ");
        assert!(!upload.contains("-hwaccel vaapi"));
        assert!(upload.contains("format=nv12,hwupload,scale_vaapi"));
        // A codec the device cannot decode skips the full path.
        let mut av1 = plan(false, 60_000);
        av1.video.as_mut().unwrap().source_codec = "av1".into();
        assert_eq!(ladder(&av1, &hardware), vec![Path::EncodeOnly, Path::Software]);
        // HDR is tonemapped on the CPU, then uploaded.
        let mut hdr = plan(false, 60_000);
        hdr.video.as_mut().unwrap().hdr = true;
        assert_eq!(ladder(&hdr, &hardware)[0], Path::EncodeOnly);
        assert!(ffmpeg_args(&hdr, Path::EncodeOnly, &hardware, 0, std::path::Path::new("/tmp/x")).join(" ").contains("tonemapx="));
        // Upstream uses the real zscale/tonemap pipeline, never untonemapped success.
        let upstream = Hardware { tonemapx: false, ..hardware.clone() };
        let args = ffmpeg_args(&hdr, Path::EncodeOnly, &upstream, 0, std::path::Path::new("/tmp/x")).join(" ");
        assert!(args.contains("zscale=t=linear") && args.contains("tonemap=tonemap=bt2390"));
    }

    #[test]
    fn hdr_stays_on_the_device_where_opencl_tonemaps() {
        let hardware = Hardware { accel: Accel::Vaapi("/dev/dri/renderD128".into()), decode: HashSet::from(["hevc".to_string()]), encode: true, tonemapx: true, opencl_tonemap: true, ..Hardware::software() };
        let mut hdr = plan(false, 60_000);
        hdr.video.as_mut().unwrap().hdr = true;
        // The CPU's tonemapx stays the step down when the device path fails.
        assert_eq!(ladder(&hdr, &hardware), vec![Path::Full, Path::EncodeOnly, Path::Software]);
        let full = ffmpeg_args(&hdr, Path::Full, &hardware, 0, std::path::Path::new("/tmp/x")).join(" ");
        assert!(full.contains("-init_hw_device vaapi=va:/dev/dri/renderD128 -init_hw_device opencl=ocl@va -filter_hw_device va"), "{full}");
        assert!(full.contains(&format!("-vf scale_vaapi=w=1280:h=720:format=p010,{OPENCL_TONEMAP},tpad=stop_mode=clone:stop_duration=60.000 ")), "{full}");
        assert!(full.contains("h264_vaapi") && !full.contains("tonemapx"), "{full}");
        assert!(ffmpeg_args(&hdr, Path::EncodeOnly, &hardware, 0, std::path::Path::new("/tmp/x")).join(" ").contains("tonemapx="));
        // An SDR source on the same device opens no OpenCL device.
        let sdr = ffmpeg_args(&plan(false, 60_000), Path::Full, &hardware, 0, std::path::Path::new("/tmp/x")).join(" ");
        assert!(!sdr.contains("opencl"), "{sdr}");
        // OpenCL is derived from VA-API only: NVENC keeps HDR off its full path.
        let cuda = Hardware { accel: Accel::Cuda, ..hardware.clone() };
        assert_eq!(ladder(&hdr, &cuda)[0], Path::EncodeOnly);
        // A device whose probe failed to tonemap keeps HDR on the CPU.
        let without = Hardware { opencl_tonemap: false, ..hardware };
        assert_eq!(ladder(&hdr, &without)[0], Path::EncodeOnly);
    }

    #[test]
    fn ffmpeg_is_found_without_being_named() {
        let dir = std::env::temp_dir().join(format!("rex-find-ffmpeg-{}", std::process::id()));
        let name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
        let (jellyfin, on_path) = (dir.join("jellyfin").join(name), dir.join("bin").join(name));
        for file in [&jellyfin, &on_path] {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, b"").unwrap();
        }
        let path = Some(std::env::join_paths([dir.join("empty"), dir.join("bin")]).unwrap());
        let missing = dir.join("nowhere").join(name);
        // Named: that one, even where another is found; `off` is none.
        assert_eq!(find_ffmpeg(Some("/opt/ff/ffmpeg"), &[jellyfin.clone()], path.clone()), Some(PathBuf::from("/opt/ff/ffmpeg")));
        assert_eq!(find_ffmpeg(Some("off"), &[jellyfin.clone()], path.clone()), None);
        assert_eq!(find_ffmpeg(Some("OFF"), &[], path.clone()), None);
        // Unnamed: jellyfin-ffmpeg's place before PATH's, PATH's when no place has one.
        assert_eq!(find_ffmpeg(None, &[missing.clone(), jellyfin.clone()], path.clone()), Some(jellyfin.clone()));
        assert_eq!(find_ffmpeg(None, &[missing.clone()], path.clone()), Some(on_path));
        assert_eq!(find_ffmpeg(None, &[missing], None), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ffmpeg_major_version_is_read_off_its_banner() {
        assert_eq!(major_version("ffmpeg version 4.4.2-0ubuntu0.22.04.1 Copyright (c) 2000-2021"), Some(4));
        assert_eq!(major_version("ffmpeg version 6.1.1-3ubuntu5 Copyright"), Some(6));
        assert_eq!(major_version("ffmpeg version 8.1.2-Jellyfin Copyright"), Some(8));
        assert_eq!(major_version("ffmpeg version n7.0 Copyright"), Some(7));
        assert_eq!(major_version("ffmpeg version 7.0.2-static https://johnvansickle.com"), Some(7));
        assert_eq!(major_version("ffmpeg version N-127900-ge2798d5cad-20261021"), None);
    }

    #[test]
    fn every_tonemapping_algorithm_stays_on_the_device() {
        // Plex's default is hable, which kept every HDR conversion on the CPU (0.07-0.17x on
        // fun's J4105); tonemap_opencl ran all seven at 0.92-1.19x there, hable closest to
        // tonemapx (findings, "OpenCL tonemapping for every algorithm").
        let hardware = Hardware { accel: Accel::Vaapi("/dev/dri/renderD128".into()), decode: HashSet::from(["hevc".to_string()]), encode: true, tonemapx: true, opencl_tonemap: true, ..Hardware::software() };
        for algorithm in ["linear", "gamma", "clip", "reinhard", "hable", "mobius", "bt2390"] {
            let mut hdr = plan(false, 60_000);
            hdr.video.as_mut().unwrap().hdr = true;
            hdr.tone_mapping = Some(algorithm.to_string());
            assert_eq!(ladder(&hdr, &hardware)[0], Path::Full, "{algorithm}");
            let full = ffmpeg_args(&hdr, Path::Full, &hardware, 0, std::path::Path::new("/tmp/x")).join(" ");
            assert!(full.contains(&format!("tonemap_opencl=format=nv12:p=bt709:t=bt709:m=bt709:tonemap={algorithm}:")), "{full}");
        }
    }

    #[test]
    fn every_hdr_and_dolby_vision_kind_is_tonemapped() {
        let doc: Value = serde_json::from_str(include_str!("../../../tests/fixtures/transcode/hdr_probes.json")).unwrap();
        for (name, probe) in doc["probes"].as_object().unwrap() {
            let media = crate::mediainfo::build_media(probe, 1, 1, "/library/parts/1/1/file.mp4", "file.mp4", 0, None);
            let video = media["Part"][0]["Stream"].as_array().unwrap().iter().find(|s| s["streamType"] == 1).unwrap().clone();
            assert!(hdr_stream(&video), "{name}: {video}");
        }
        assert!(!hdr_stream(&json!({"streamType": 1, "colorTrc": "bt709"})));
    }

    #[test]
    fn a_ten_bit_bt2020_row_with_no_transfer_is_tonemapped() {
        // rex-fun's row for The.Breadwinner.2026.MULTi.2160p.WEB-DL...DV.HDR.HEVC-KiT, whose file
        // ffprobe reads as smpte2084/bt2020 but zurg pushed without either (2026-10-17).
        let pushed = json!({"streamType": 1, "codec": "hevc", "profile": "main 10", "bitDepth": 10, "colorPrimaries": null, "colorTrc": null, "colorSpace": "bt2020nc", "colorRange": "tv"});
        assert!(hdr_stream(&pushed));
        // A 10-bit SDR encode says nothing of BT.2020 and stays untonemapped.
        assert!(!hdr_stream(&json!({"streamType": 1, "bitDepth": 10, "colorTrc": null, "colorSpace": null})));
        assert!(!hdr_stream(&json!({"streamType": 1, "bitDepth": 10, "colorTrc": "bt709", "colorSpace": "bt2020nc"})));
    }

    /// rex's font and fontconfig file (`provide_fonts`, rex#23): the font is the one in `data/`,
    /// and the file keeps the host's configuration and font directories before rex's own.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_transcoder_writes_its_font_and_a_fontconfig_file_keeping_the_hosts() {
        if std::env::var_os("FONTCONFIG_FILE").is_some() {
            return;
        }
        let root = std::env::temp_dir().join(format!("rex-fonts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let conf = provide_fonts(&root).expect("a fontconfig file");
        assert_eq!(std::fs::read(root.join("fonts").join(FONT)).unwrap(), include_bytes!("../../../data/DejaVuSans.ttf"));
        let text = std::fs::read_to_string(&conf).unwrap();
        let host = text.find("<include ignore_missing=\"yes\">/etc/fonts/fonts.conf</include>").expect(&text);
        let own = text.find(&format!("<dir>{}</dir>", root.join("fonts").display())).expect(&text);
        assert!(host < own && text.contains("<dir>/usr/share/fonts</dir>"), "{text}");
        let transcoder = Transcoder {
            ffmpeg: PathBuf::from("ffmpeg"), root: root.clone(), hardware: Mutex::new(Hardware::software()),
            sessions: Mutex::new(HashMap::new()), budgets: Mutex::new(HashMap::new()),
            starts: std::sync::atomic::AtomicU64::new(0), fonts: Some(conf.clone()),
        };
        let command = transcoder.command();
        assert!(command.get_envs().any(|(name, value)| name == "FONTCONFIG_FILE" && value == Some(conf.as_os_str())));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A host with no fonts burns a subtitle as nothing; rex's font draws it (rex#23). Measured on
    /// Debian 12 with jellyfin-ffmpeg 8.1.3's portable build: "fontselect: failed to find any
    /// fallback", and the picture without its line. Here a fontconfig file naming no font stands
    /// for that host. Run with REX_TEST_FFMPEG naming an FFmpeg with libass:
    /// `REX_TEST_FFMPEG=/usr/lib/jellyfin-ffmpeg/ffmpeg cargo test fontless -- --ignored`.
    #[test]
    #[ignore = "needs REX_TEST_FFMPEG, an FFmpeg with libass"]
    fn a_fontless_host_burns_a_subtitle_only_with_rexs_font() {
        let ffmpeg = PathBuf::from(std::env::var_os("REX_TEST_FFMPEG").expect("set REX_TEST_FFMPEG"));
        let root = std::env::temp_dir().join(format!("rex-fontless-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let fonts = root.join("fonts");
        std::fs::create_dir_all(&fonts).unwrap();
        std::fs::write(fonts.join(FONT), include_bytes!("../../../data/DejaVuSans.ttf")).unwrap();
        let srt = root.join("line.srt");
        std::fs::write(&srt, "1\n00:00:00,000 --> 00:00:05,000\nMMMMMMMMMMMM\n").unwrap();
        let none = root.join("none.conf");
        std::fs::write(&none, format!("<?xml version=\"1.0\"?>\n<fontconfig>\n  <cachedir>{}</cachedir>\n</fontconfig>\n", root.join("cache").display())).unwrap();
        let ours = root.join("ours.conf");
        std::fs::write(&ours, fontconfig_file(&fonts, false)).unwrap();
        // The bright pixels of a black frame with the line burned in.
        let lit = |conf: &PathBuf| {
            let transcoder = Transcoder {
                ffmpeg: ffmpeg.clone(), root: root.clone(), hardware: Mutex::new(Hardware::software()),
                sessions: Mutex::new(HashMap::new()), budgets: Mutex::new(HashMap::new()),
                starts: std::sync::atomic::AtomicU64::new(0), fonts: Some(conf.clone()),
            };
            let output = transcoder.command()
                .args(["-v", "error", "-nostdin", "-f", "lavfi", "-i", "color=black:s=320x240:d=1", "-vf"])
                .arg(format!("subtitles=f='{}'", filter_path(&srt.to_string_lossy())))
                .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "gray", "-"])
                .stdin(Stdio::null()).stderr(Stdio::null()).output().unwrap();
            assert_eq!(output.stdout.len(), 320 * 240, "a 320x240 gray frame");
            output.stdout.iter().filter(|&&luma| luma > 128).count()
        };
        assert_eq!(lit(&none), 0, "no font: the line is not drawn");
        assert!(lit(&ours) > 200, "rex's font draws the line");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_soft_subtitle_is_a_second_output_of_the_same_run_on_the_titles_clock() {
        // The reference's `segments-subs` for Plex Web's SRT (`web_soft_subtitles_s1436.json`):
        // the copied picture's segments, and the SRT as ASS beside them, flushed per line.
        let dir = std::path::Path::new("/tmp/x");
        for protocol in [Protocol::Hls, Protocol::Dash] {
            let mut soft = plan(true, 30_000);
            soft.protocol = protocol;
            soft.soft_subtitle = Some(2);
            let args = ffmpeg_run_args(&soft, Path::Software, &Hardware::software(), 3, 7, dir).join(" ");
            let offset = 3 * soft.segment_seconds() as i64;
            let tail = format!("-map 0:2 -c:s ass -flush_packets 1 -output_ts_offset {offset} -f ass {}", dir.join("subs-00000007.ass").display());
            assert!(args.ends_with(&tail), "{protocol:?}: {args}");
            // The segments' own output still carries no subtitle stream.
            let main = &args[..args.len() - tail.len()];
            assert!(main.contains(" -sn ") && !main.contains("-map 0:2"), "{protocol:?}: {main}");
            assert!(!args.contains("subtitles=f="), "{protocol:?}: nothing is burned: {args}");
        }
    }

    /// The reference's subtitles answer for Plex Web's SRT (`web_soft_subtitles_s1436.json`): the
    /// ASS its FFmpeg wrote, CRLF lines, one header and 89 `Dialogue` lines.
    fn reference_subtitles() -> String {
        let recorded: Value = serde_json::from_str(include_str!("../../../tests/fixtures/transcode/web_soft_subtitles_s1436.json")).unwrap();
        recorded["subtitles_body"].as_str().unwrap().to_string()
    }

    fn subtitle_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rex-subs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn append(path: &std::path::Path, bytes: &[u8]) {
        use std::io::Write as _;
        std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap().write_all(bytes).unwrap();
    }

    #[test]
    fn a_soft_subtitle_file_is_read_once_as_it_grows_whatever_its_writes_split() {
        // FFmpeg flushes the run's ASS a packet at a time, so a poll can find a line half
        // written. The answer is the reference's body byte for byte, and each byte of the file
        // is read about once: the answer used to read every whole file four times a second.
        let body = reference_subtitles();
        let dir = subtitle_dir("grow");
        let file = dir.join(soft_subtitle_file(1));
        let mut reader = SubtitleReader::default();
        let mut sent = Vec::new();
        // Cuts inside the header, mid-line, between CR and LF, and on line ends.
        let bytes = body.as_bytes();
        let mut at = 0;
        for step in [7, 300, 1, 1, 61, 202, 1, 33, 4096].iter().cycle() {
            let end = (at + step).min(bytes.len());
            append(&file, &bytes[at..end]);
            at = end;
            sent.extend(reader.poll(&dir, 1));
            // Polls that find nothing new read nothing.
            let before = reader.bytes_read;
            sent.extend(reader.poll(&dir, 1));
            assert_eq!(reader.bytes_read, before);
            if at == bytes.len() {
                break;
            }
        }
        assert_eq!(String::from_utf8(sent).unwrap(), body);
        // Each poll reads only what the file gained, and the line it had left unfinished.
        let longest = body.split_inclusive('\n').map(str::len).max().unwrap() as u64;
        assert!(reader.bytes_read <= bytes.len() as u64 + 40 * longest, "{} bytes read of {}", reader.bytes_read, bytes.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_soft_subtitle_line_split_inside_a_character_is_sent_whole() {
        // A multibyte character cut between two reads: the line goes out once it ends, as written.
        // The text is test_subtitles.py's Portuguese cue in the reference's Dialogue line.
        let body = reference_subtitles();
        let header_end = body.find("Dialogue:").unwrap();
        let line = "Dialogue: 0,0:00:00.21,0:00:01.71,Default,,0,0,0,,Não é possível 1\r\n";
        let dir = subtitle_dir("utf8");
        let file = dir.join(soft_subtitle_file(1));
        let mut reader = SubtitleReader::default();
        append(&file, body[..header_end].as_bytes());
        let mut sent = reader.poll(&dir, 1);
        let cut = line.find('ã').unwrap() + 1; // inside the two bytes of 'ã'
        append(&file, &line.as_bytes()[..cut]);
        assert!(reader.poll(&dir, 1).is_empty());
        append(&file, &line.as_bytes()[cut..]);
        sent.extend(reader.poll(&dir, 1));
        assert_eq!(String::from_utf8(sent).unwrap(), format!("{}{line}", &body[..header_end]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_seek_and_a_same_start_retry_send_each_line_once() {
        let body = reference_subtitles();
        let header_end = body.find("Dialogue:").unwrap();
        let (header, lines) = (&body[..header_end], body[header_end..].split_inclusive('\n').collect::<Vec<_>>());
        let dir = subtitle_dir("runs");
        let run = |run: u64| dir.join(soft_subtitle_file(run));
        let mut reader = SubtitleReader::default();
        let mut sent = Vec::new();
        // Run 1 from segment 0 writes lines 1-30, half of line 31, and is killed by a seek.
        append(&run(1), header.as_bytes());
        append(&run(1), lines[..30].concat().as_bytes());
        sent.extend(reader.poll(&dir, 1));
        append(&run(1), &lines[30].as_bytes()[..20]);
        // Run 2, a seek back to segment 3 (line 10 on), writes its own file from its start.
        append(&run(2), header.as_bytes());
        append(&run(2), lines[9..40].concat().as_bytes());
        sent.extend(reader.poll(&dir, 2));
        // Run 3 starts segment 3 again (the source failed a read), in a file of its own.
        append(&run(3), header.as_bytes());
        sent.extend(reader.poll(&dir, 3));
        append(&run(3), lines[9..60].concat().as_bytes());
        sent.extend(reader.poll(&dir, 3));
        // Runs 4 and 5 both start and write between two polls: run 4's file is still read.
        append(&run(4), format!("{header}{}", lines[9..70].concat()).as_bytes());
        append(&run(5), format!("{header}{}", lines[9..].concat()).as_bytes());
        sent.extend(reader.poll(&dir, 5));
        let read = reader.bytes_read;
        for _ in 0..3 {
            sent.extend(reader.poll(&dir, 5));
        }
        assert_eq!(reader.bytes_read, read, "files that did not grow are not read again");
        // One header, every line once, in the order the runs reached them.
        assert_eq!(String::from_utf8(sent).unwrap(), body);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_superseded_run_writing_after_its_file_was_drained_still_sends_its_cues() {
        // A run launched by the watch thread (a failed read, the ladder) takes no `launching`
        // lock, so a seek can count its run while the run it supersedes is still writing: that
        // FFmpeg is killed only once one of the two launches stores its child. The reader drains
        // the old run's file when the run changes and leaves it, so a cue the old run flushes
        // after that drain -- or the end of a line it was writing -- was never sent.
        let body = reference_subtitles();
        let header_end = body.find("Dialogue:").unwrap();
        let (header, lines) = (&body[..header_end], body[header_end..].split_inclusive('\n').collect::<Vec<_>>());
        let dir = subtitle_dir("late");
        let run = |run: u64| dir.join(soft_subtitle_file(run));
        let mut reader = SubtitleReader::default();
        let mut sent = Vec::new();
        // Many runs before: seeks, each drained and left.
        for earlier in 1..=30u64 {
            append(&run(earlier), header.as_bytes());
            append(&run(earlier), lines[0].as_bytes());
            sent.extend(reader.poll(&dir, earlier));
        }
        // Run 31 writes lines 2-5 and half of line 6; run 32 is counted (a seek) and its first
        // poll drains run 31's file up to that half line.
        append(&run(31), format!("{header}{}", lines[1..5].concat()).as_bytes());
        append(&run(31), &lines[5].as_bytes()[..15]);
        sent.extend(reader.poll(&dir, 31));
        sent.extend(reader.poll(&dir, 32));
        append(&run(32), format!("{header}{}", lines[20..25].concat()).as_bytes());
        sent.extend(reader.poll(&dir, 32));
        // Idle: nothing grew, so nothing is read, and a poll looks at a bounded number of files
        // however many runs there were.
        let (read, checked) = (reader.bytes_read, reader.files_checked);
        for _ in 0..40 {
            sent.extend(reader.poll(&dir, 32));
        }
        assert_eq!(reader.bytes_read, read, "files that did not grow are not read again");
        assert!(reader.files_checked - checked <= 40 * 3, "{} files looked at in 40 polls", reader.files_checked - checked);
        // Run 31, superseded and drained, finishes its line and flushes one more cue before its
        // FFmpeg dies: both are sent at the next poll.
        append(&run(31), &lines[5].as_bytes()[15..]);
        append(&run(31), lines[6].as_bytes());
        sent.extend(reader.poll(&dir, 32));
        let text = String::from_utf8(sent.clone()).unwrap();
        assert!(text.contains(lines[5]) && text.contains(lines[6]), "the superseded run's late cues: {text}");
        // An older run's late cue too, within as many polls as there are runs.
        append(&run(7), lines[8].as_bytes());
        for _ in 0..32 {
            sent.extend(reader.poll(&dir, 32));
        }
        // Runs 33 and 34 both counted between two polls, run 33's FFmpeg opening its file only
        // after the reader listed the directory, and left writing as run 34's was killed.
        sent.extend(reader.poll(&dir, 34));
        append(&run(33), format!("{header}{}", lines[30..33].concat()).as_bytes());
        for _ in 0..2 {
            sent.extend(reader.poll(&dir, 34));
        }
        let read = reader.bytes_read;
        for _ in 0..40 {
            sent.extend(reader.poll(&dir, 34));
        }
        assert_eq!(reader.bytes_read, read, "a late cue is read once");
        assert_eq!(
            String::from_utf8(sent).unwrap(),
            format!("{header}{}{}{}{}{}{}", lines[0], lines[1..5].concat(), lines[20..25].concat(), lines[5..7].concat(), lines[8], lines[30..33].concat())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_retry_from_the_same_segment_is_read_whole_whenever_the_reader_counts_it() {
        // `launch_with` counts a run before its FFmpeg opens the output it was given, so a
        // reader can find the new run while only the last run's whole file is there. When both
        // runs of one segment shared `subs-<start>.ass`, the reader took that file's length for
        // the new run's, and a rewrite of the same length -- one cue changed -- sent nothing; a
        // longer one was read from that old length on, past a cue it changed. Each run's output
        // is its own now.
        let body = reference_subtitles();
        let header_end = body.find("Dialogue:").unwrap();
        let (header, lines) = (&body[..header_end], body[header_end..].split_inclusive('\n').collect::<Vec<_>>());
        let changed = lines[9].replacen("Dialogue: 0,", "Dialogue: 1,", 1);
        assert!(changed != lines[9] && changed.len() == lines[9].len());
        let early = lines[0].replacen("Dialogue: 0,", "Dialogue: 2,", 1);
        let dir = subtitle_dir("retry");
        let mut soft = plan(true, 30_000);
        soft.soft_subtitle = Some(2);
        // The output each run's FFmpeg is handed, all three from segment 3.
        let output = |run: u64| PathBuf::from(ffmpeg_run_args(&soft, Path::Software, &Hardware::software(), 3, run, &dir).last().unwrap());
        assert!(output(1) != output(2) && output(2) != output(3));
        let mut reader = SubtitleReader::default();
        let mut sent = Vec::new();
        std::fs::write(output(1), format!("{header}{}", lines[..10].concat())).unwrap();
        sent.extend(reader.poll(&dir, 1));
        // Run 2 counted, its FFmpeg not yet started: the reader sees run 1's whole file.
        sent.extend(reader.poll(&dir, 2));
        // Run 2 writes as many bytes as run 1 did, one cue different and the rest identical.
        std::fs::write(output(2), format!("{header}{}{changed}", lines[..9].concat())).unwrap();
        sent.extend(reader.poll(&dir, 2));
        assert_eq!(String::from_utf8(sent.clone()).unwrap(), format!("{header}{}{changed}", lines[..10].concat()), "the changed cue, with no later run");
        // Run 3 counted before it writes, then writes further than either, its first cue new.
        sent.extend(reader.poll(&dir, 3));
        std::fs::write(output(3), format!("{header}{early}{}{changed}{}", lines[1..9].concat(), lines[10..30].concat())).unwrap();
        for _ in 0..3 {
            sent.extend(reader.poll(&dir, 3));
        }
        // The header once, each distinct cue once, run 3's from its start.
        assert_eq!(String::from_utf8(sent).unwrap(), format!("{header}{}{changed}{early}{}", lines[..10].concat(), lines[10..30].concat()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_repeated_soft_subtitle_line_is_sent_once() {
        // As the answer always has: an identical Dialogue line (same times, style and text) once.
        let body = reference_subtitles();
        let header_end = body.find("Dialogue:").unwrap();
        let lines = body[header_end..].split_inclusive('\n').collect::<Vec<_>>();
        let dir = subtitle_dir("repeat");
        let file = dir.join(soft_subtitle_file(1));
        append(&file, format!("{}{}{}{}", &body[..header_end], lines[0], lines[0], lines[1]).as_bytes());
        let sent = SubtitleReader::default().poll(&dir, 1);
        assert_eq!(String::from_utf8(sent).unwrap(), format!("{}{}{}", &body[..header_end], lines[0], lines[1]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_matroska_target_copies_its_text_subtitle_behind_one_header() {
        let recorded: Value = serde_json::from_str(include_str!("../../../tests/fixtures/transcode/subtitles_s1422.json")).unwrap();
        let mut mkv = plan(false, 30_000);
        mkv.matroska = true;
        mkv.text_subtitle = Some(2);
        let dir = std::path::Path::new("/tmp/x");
        let args = ffmpeg_args(&mkv, Path::Software, &Hardware::software(), 0, dir).join(" ");
        assert!(args.contains("-map 0:2 -c:s copy"), "{args}");
        assert!(!args.contains("-sn"), "{args}");
        // The paths are joined with the OS's separator, `\` on Windows.
        assert!(args.contains(&format!("-f segment -segment_format matroska -segment_header_filename {}", dir.join("init-0.m4s").display())), "{args}");
        assert!(!args.contains("mpegts"), "{args}");
        // A seek drops the copied subtitle's packets from before it, as the copied audio's.
        let seek = ffmpeg_args(&mkv, Path::Software, &Hardware::software(), 5, dir).join(" ");
        assert!(seek.contains("-ss 10 -i") && seek.contains("-ss 0 -dn"), "{seek}");
        // The reference's playlist opens with the version and the header's map; the rest is
        // the MPEG-TS one (its 5 s segments are its own choice, as rex's 2 s are).
        let reference = recorded["sessions"]["android"]["index.m3u8"].as_str().unwrap();
        let head = |text: &str| text.lines().take(3).collect::<Vec<_>>().join("\n");
        assert_eq!(head(&mkv.media_playlist()), head(reference));
        assert_eq!(mkv.container(), "mkv");
        assert!(!plan(false, 30_000).media_playlist().contains("EXT-X-MAP"));
    }

    #[test]
    fn a_vobsub_sidecar_is_muxed_into_matroska_or_burned_from_its_first_track() {
        let vobsub = VobSub { id: "9".into(), idx: "# VobSub index file, v7".into(), sub_url: "http://zurg/dav/movies/a.sub".into(),
                              language: Some("swe".into()), copy: true };
        let dir = std::path::Path::new("/rex/s");
        let idx = format!("-f vobsub -i {}", dir.join("sidecar.idx").display());
        let mut mkv = plan(false, 30_000);
        mkv.matroska = true;
        mkv.vobsub = Some(vobsub.clone());
        let muxed = ffmpeg_args(&mkv, Path::Software, &Hardware::software(), 5, dir).join(" ");
        // Its own seek, as an upload's, and tagged with the language it is listed as.
        assert!(muxed.contains(&format!("-ss 10 -i http://zurg/dav/movies/a.mkv -ss 10 {idx}")), "{muxed}");
        assert!(muxed.contains("-map 1:0 -c:s copy") && muxed.contains("-metadata:s:s:0 language=swe"), "{muxed}");
        assert!(!muxed.contains("overlay"), "{muxed}");
        let mut ts = plan(false, 30_000);
        ts.vobsub = Some(VobSub { copy: false, ..vobsub });
        let burned = ffmpeg_args(&ts, Path::Software, &Hardware::software(), 0, dir).join(" ");
        assert!(burned.contains(&idx) && burned.contains("[0:0][1:0]overlay=eof_action=pass,"), "{burned}");
        assert!(burned.contains("-sn") && !burned.contains("-c:s"), "{burned}");
        assert_eq!(ts.burned_image().as_deref(), Some("1:0"));
        assert_eq!(mkv.burned_image(), None);
    }

    #[test]
    fn an_uploaded_subtitle_is_copied_into_matroska_or_burned_on_the_titles_clock() {
        let sidecar = Sidecar { id: "7".into(), format: "srt".into(), content: "1\n".into() };
        let mut mkv = plan(false, 30_000);
        mkv.matroska = true;
        mkv.sidecar = Some(sidecar.clone());
        let dir = std::path::Path::new("C:/rex/s");
        let copied = ffmpeg_args(&mkv, Path::Software, &Hardware::software(), 5, dir).join(" ");
        assert!(copied.contains(&format!("-ss 10 -i http://zurg/dav/movies/a.mkv -ss 10 -i {}", dir.join("sidecar.srt").display())), "{copied}");
        assert!(copied.contains("-map 1:0 -c:s copy"), "{copied}");
        assert!(!copied.contains("subtitles="), "{copied}");
        let mut ts = plan(false, 30_000);
        ts.sidecar = Some(sidecar);
        let burned = ffmpeg_args(&ts, Path::Software, &Hardware::software(), 5, dir).join(" ");
        assert!(burned.contains("-vf setpts=PTS+10/TB,subtitles=f='C\\:/rex/s/sidecar.srt',setpts=PTS-10/TB,scale="), "{burned}");
        assert_eq!(burned.matches(" -i ").count(), 1, "{burned}");
        assert!(burned.contains("-sn"), "{burned}");
        let start = ffmpeg_args(&ts, Path::Software, &Hardware::software(), 0, dir).join(" ");
        assert!(start.contains("-vf subtitles=f='C\\:/rex/s/sidecar.srt',scale="), "{start}");
        // libass draws on CPU frames: the device decodes and scales, the frame comes down
        // for the text and goes back up for the encoder.
        let hardware = Hardware { accel: Accel::Vaapi("/dev/dri/renderD128".into()), decode: HashSet::from(["h264".to_string(), "hevc".to_string()]), encode: true, tonemapx: true, ..Hardware::software() };
        assert_eq!(ladder(&ts, &hardware)[0], Path::Full);
        let full = ffmpeg_args(&ts, Path::Full, &hardware, 5, dir).join(" ");
        assert!(full.contains("-vf scale_vaapi=w=1280:h=720:format=nv12,hwdownload,format=nv12,setpts=PTS+10/TB,subtitles=f='C\\:/rex/s/sidecar.srt',setpts=PTS-10/TB,format=nv12,hwupload,tpad=stop_mode=clone:stop_duration=20.000 -c:v h264_vaapi"), "{full}");
        assert!(ladder(&mkv, &hardware).contains(&Path::Full));
    }

    #[test]
    fn an_embedded_text_subtitle_is_burned_once_it_has_been_read() {
        let dir = std::env::temp_dir().join(format!("rex-text-burn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut ts = plan(false, 30_000);
        ts.text_burn = Some(TextBurn { index: 2, ass: true });
        // Until the track is read the run converts without it.
        let before = ffmpeg_args(&ts, Path::Software, &Hardware::software(), 0, &dir).join(" ");
        assert!(!before.contains("subtitles="), "{before}");
        assert!(before.contains("-sn"), "{before}");
        std::fs::write(dir.join("embedded.ass"), "[Script Info]\n").unwrap();
        // As the filter takes it: `/` on Windows too, `:` escaped.
        let file = filter_path(&dir.join("embedded.ass").to_string_lossy());
        let after = ffmpeg_args(&ts, Path::Software, &Hardware::software(), 0, &dir).join(" ");
        assert!(after.contains(&format!("-vf subtitles=f='{file}',scale=")), "{after}");
        assert!(after.contains("-sn") && after.matches(" -i ").count() == 1, "{after}");
        let cuda = Hardware { accel: Accel::Cuda, decode: HashSet::from(["hevc".to_string()]), encode: true, ..Hardware::software() };
        let full = ffmpeg_args(&ts, Path::Full, &cuda, 0, &dir).join(" ");
        assert!(full.contains(&format!("scale_cuda=w=1280:h=720:format=nv12,hwdownload,format=nv12,subtitles=f='{file}',format=nv12,hwupload_cuda")), "{full}");
        // With jellyfin-ffmpeg's canvas the frames stay on the device, the text laid over them.
        let vaapi = Hardware { accel: Accel::Vaapi("/dev/dri/renderD128".into()), decode: HashSet::from(["hevc".to_string()]), encode: true, tonemapx: true, alpha_subtitles: true, ..Hardware::software() };
        let overlay = ffmpeg_args(&ts, Path::Full, &vaapi, 5, &dir).join(" ");
        assert!(overlay.contains(&format!(
            "-filter_complex [0:0]scale_vaapi=w=1280:h=720:format=nv12,tpad=stop_mode=clone:stop_duration=20.000[main];alphasrc=s=1280x720:r=10:start=0,format=yuva420p,setpts=PTS+10/TB,subtitles=f='{file}':alpha=1:sub2video=1,setpts=PTS-10/TB,hwupload[sub];[main][sub]overlay_vaapi=eof_action=pass:repeatlast=0[v] -map [v] -map 0:1"
        )), "{overlay}");
        assert!(!overlay.contains("hwdownload") && !overlay.contains("-vf ") && !overlay.contains("-map 0:0"), "{overlay}");
        // Decoded on the CPU, the frame is drawn on before its upload, as before.
        let upload = ffmpeg_args(&ts, Path::EncodeOnly, &vaapi, 0, &dir).join(" ");
        assert!(upload.contains(&format!("-vf subtitles=f='{file}',format=nv12,hwupload,scale_vaapi")), "{upload}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_burned_subtitle_is_overlaid_before_the_scale_and_upload() {
        let hardware = Hardware { accel: Accel::Vaapi("/dev/dri/renderD128".into()), decode: HashSet::from(["hevc".to_string()]), encode: true, tonemapx: true, ..Hardware::software() };
        let mut burned = plan(false, 60_000);
        burned.subtitle = Some(3);
        assert_eq!(ladder(&burned, &hardware), vec![Path::EncodeOnly, Path::Software]);
        let soft = ffmpeg_args(&burned, Path::Software, &Hardware::software(), 0, std::path::Path::new("/tmp/x")).join(" ");
        assert!(soft.contains("-filter_complex [0:0][0:3]overlay=eof_action=pass,scale=1280:720:flags=bicubic,format=yuv420p,tpad=stop_mode=clone:stop_duration=60.000[v] -map [v] -map 0:1"), "{soft}");
        assert!(!soft.contains("-vf ") && !soft.contains("-map 0:0"), "{soft}");
        let upload = ffmpeg_args(&burned, Path::EncodeOnly, &hardware, 0, std::path::Path::new("/tmp/x")).join(" ");
        assert!(upload.contains("overlay=eof_action=pass,format=nv12,hwupload,scale_vaapi"), "{upload}");
    }

    #[test]
    fn a_converted_run_holds_its_last_frame_to_the_duration() {
        let converted = ffmpeg_args(&plan(false, 11_023), Path::Software, &Hardware::software(), 2, std::path::Path::new("/tmp/x")).join(" ");
        assert!(converted.contains(",tpad=stop_mode=clone:stop_duration=7.023 ") && converted.contains(" -t 7.023 "), "{converted}");
        let copied = ffmpeg_args(&plan(true, 11_023), Path::Software, &Hardware::software(), 2, std::path::Path::new("/tmp/x")).join(" ");
        assert!(!copied.contains("tpad") && !copied.contains(" -t "), "{copied}");
    }

    #[test]
    fn hardware_preferences_control_the_exercised_paths() {
        let hw = Hardware { accel: Accel::Vaapi("/dev/dri/renderD128".into()), encode: true, decode: HashSet::from(["hevc".into()]), ..Hardware::software() };
        let mut p = plan(false, 10_000);
        p.hardware_decode = false;
        assert_eq!(ladder(&p, &hw), vec![Path::Software]);
        p.hardware_decode = true;
        p.hardware_encode = false;
        assert_eq!(ladder(&p, &hw), vec![Path::DecodeOnly, Path::Software]);
        let args = ffmpeg_args(&p, Path::DecodeOnly, &hw, 0, std::path::Path::new("/tmp/x")).join(" ");
        assert!(args.contains("-hwaccel vaapi") && args.contains("hwdownload,format=nv12") && args.contains("-c:v libx264"));
        p.video.as_mut().unwrap().hdr = true;
        p.tone_mapping = None;
        let args = ffmpeg_args(&p, Path::Software, &hw, 0, std::path::Path::new("/tmp/x")).join(" ");
        assert!(!args.contains("tonemap"));
        assert!(!Hardware::software().can_normalize_loudness());
        assert!(!Hardware::software().can_boost_dialog());
    }

    // Android's encoder takes CPU frames: no device, no upload, its decoders never asked, and
    // the keyframe on every segment boundary it was measured to keep (Pixel 6, 2026-11-09).
    #[test]
    fn mediacodec_encodes_cpu_frames_and_falls_back_to_software() {
        let hw = Hardware { accel: Accel::MediaCodec, encode: true, ..Hardware::software() };
        let p = plan(false, 10_000);
        assert_eq!(ladder(&p, &hw), vec![Path::EncodeOnly, Path::Software]);
        let args = ffmpeg_args(&p, Path::EncodeOnly, &hw, 0, std::path::Path::new("/tmp/x")).join(" ");
        assert!(args.contains("-c:v h264_mediacodec -ndk_codec 1 -bitrate_mode vbr"), "{args}");
        assert!(args.contains("format=yuv420p") && args.contains("-force_key_frames"), "{args}");
        assert!(!args.contains("-init_hw_device") && !args.contains("-hwaccel") && !args.contains("hwupload"), "{args}");
        let software = ffmpeg_args(&p, Path::Software, &hw, 0, std::path::Path::new("/tmp/x")).join(" ");
        assert!(software.contains("-c:v libx264") && !software.contains("mediacodec"), "{software}");
        assert_eq!(Accel::MediaCodec.name(), "mediacodec");
    }

    #[test]
    #[ignore = "requires REX_TRANSCODER pointing to FFmpeg with AAC and lavfi"]
    fn converted_download_is_atomic_at_the_requested_destination() {
        let ffmpeg = PathBuf::from(std::env::var("REX_TRANSCODER").expect("set REX_TRANSCODER"));
        let root = std::env::temp_dir().join(format!("rex-atomic-output-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("source.wav");
        let status = Command::new(&ffmpeg).args(["-v", "error", "-y", "-f", "lavfi", "-i", "sine=frequency=440:duration=1"]).arg(&source).status().unwrap();
        assert!(status.success());
        let transcoder = Transcoder {
            ffmpeg, root: root.join("ephemeral"), hardware: Mutex::new(Hardware::software()),
            sessions: Mutex::new(HashMap::new()), budgets: Mutex::new(HashMap::new()),
            starts: std::sync::atomic::AtomicU64::new(0), fonts: None,
        };
        let mut p = plan(false, 1000);
        p.url = source.to_string_lossy().into_owned();
        p.video = None;
        p.audio.as_mut().unwrap().index = 0;
        p.protocol = Protocol::File;
        let output = root.join("persistent").join("chosen.mp4");
        assert_eq!(transcoder.convert_file(&output, &p, &AtomicBool::new(false), |_, _, _| {}).unwrap(), output);
        let before = std::fs::read(&output).unwrap();
        assert!(before.len() > 100);
        assert!(transcoder.convert_file(&output, &p, &AtomicBool::new(true), |_, _, _| {}).is_err());
        assert_eq!(std::fs::read(&output).unwrap(), before);
        assert!(!transcoder.root.exists(), "conversion must not depend on startup-cleared transcode root");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Card 614: Settings > Transcoder's "Hardware transcoding device" listed only Auto on a
    /// rex with an RTX 3090 its probe had found. The 1.42.2 reference lists its GPU after Auto
    /// (`:Auto|8086%3a1902%3a103c%3a8055@0000%3a00%3a02.0:Intel HD Graphics 510`, translations.json),
    /// its lead localised as the bare `:Auto` is; a pick is a text setting kept as any other.
    #[test]
    fn hardware_device_setting_lists_the_device_the_probe_found() {
        let root = std::env::temp_dir().join(format!("rex-hw-device-{}", plextv::uuid4()));
        std::fs::create_dir_all(&root).unwrap();
        let catalog = root.join("catalog.json");
        std::fs::write(&catalog, json!({"machineIdentifier": "hw-device", "friendlyName": "hw", "sections": [], "items": []}).to_string()).unwrap();
        let mut runtime = Runtime::load(RuntimeOptions { catalog, state: Some(PathBuf::new()), part_mode: "redirect-only".into(), assert_claimed: true, ..RuntimeOptions::default() }).unwrap();
        let send = |runtime: &mut Runtime, method: &str, target: &str| {
            runtime.route(&Request { method: method.into(), target: target.into(), version: "HTTP/1.1".into(),
                headers: HashMap::from([("accept".to_string(), "application/json".to_string())]), body: Vec::new(), body_complete: true })
        };
        let listed = |runtime: &mut Runtime, target: &str| {
            let response = send(runtime, "GET", target);
            let body: Value = serde_json::from_slice(&response.body).unwrap_or_else(|_| panic!("{} {}", response.status, String::from_utf8_lossy(&response.body)));
            let settings = body["MediaContainer"]["Setting"].as_array().unwrap().clone();
            settings.into_iter().find(|row| row["id"] == "HardwareDevicePath").unwrap()
        };
        let with = |hardware: Hardware| Some(Arc::new(Transcoder {
            ffmpeg: PathBuf::from("ffmpeg"), root: root.join("transcode"), hardware: Mutex::new(hardware),
            sessions: Mutex::new(HashMap::new()), budgets: Mutex::new(HashMap::new()), starts: std::sync::atomic::AtomicU64::new(0), fonts: None,
        }));
        assert_eq!(listed(&mut runtime, "/:/prefs")["enumValues"], ":Auto", "no transcoder");
        runtime.transcoder = with(Hardware::software());
        assert_eq!(listed(&mut runtime, "/:/prefs")["enumValues"], ":Auto", "nothing found");
        let bare_es = listed(&mut runtime, "/:/prefs?X-Plex-Language=es")["enumValues"].clone();
        assert_eq!(bare_es, ":Automático");
        runtime.transcoder = with(Hardware { accel: Accel::Vaapi("/dev/dri/renderD128".into()), encode: true, ..Hardware::software() });
        assert_eq!(listed(&mut runtime, "/:/prefs")["enumValues"], ":Auto|vaapi:VA-API (/dev/dri/renderD128)");
        runtime.transcoder = with(Hardware { accel: Accel::Cuda, encode: true, ..Hardware::software() });
        assert_eq!(listed(&mut runtime, "/:/prefs")["enumValues"], ":Auto|cuda:NVIDIA NVENC", "a GPU NVENC named nothing for");
        assert_eq!(listed(&mut runtime, "/:/prefs?X-Plex-Language=es")["enumValues"], ":Automático|cuda:NVIDIA NVENC");
        assert_eq!(listed(&mut runtime, "/:/prefs?X-Plex-Language=pt-BR")["enumValues"], ":Automático|cuda:NVIDIA NVENC");
        assert_eq!(listed(&mut runtime, "/:/prefs?X-Plex-Language=de")["enumValues"], ":Auto|cuda:NVIDIA NVENC", "left in English, as the bare one");
        let named = nvenc_gpu_name("[h264_nvenc @ 0x55d0c8a1e2c0] [ GPU #0 - < NVIDIA GeForce RTX 3090 > has Compute SM 8.6 ]\n[h264_nvenc @ 0x55d0c8a1e2c0] supports NVENC\n");
        assert_eq!(named.as_deref(), Some("NVIDIA GeForce RTX 3090"));
        assert_eq!(nvenc_gpu_name("[h264_nvenc @ 0x55d0c8a1e2c0] Cannot load libcuda.so.1\n"), None);
        runtime.transcoder = with(Hardware { accel: Accel::Cuda, encode: true, name: named, ..Hardware::software() });
        assert_eq!(listed(&mut runtime, "/:/prefs")["enumValues"], ":Auto|cuda:NVIDIA GeForce RTX 3090");
        runtime.transcoder = with(Hardware { accel: Accel::MediaCodec, encode: true, ..Hardware::software() });
        assert_eq!(listed(&mut runtime, "/:/prefs")["enumValues"], ":Auto|mediacodec:Android MediaCodec");
        assert_eq!(send(&mut runtime, "PUT", "/:/prefs?HardwareDevicePath=mediacodec").status, 200);
        let picked = listed(&mut runtime, "/:/prefs");
        assert_eq!((picked["value"].clone(), picked["default"].clone()), (json!("mediacodec"), json!("")));
        let _ = std::fs::remove_dir_all(root);
    }

    /// Every decision PMS 1.43.6 answered Plex Web's quality presets with, and each step down its
    /// ladder to the kbps (`bitrate_presets_s1436.json`): the converted picture's size.
    #[test]
    fn bitrate_presets_size_the_picture_as_pms_does() {
        let fixture: Value = serde_json::from_str(include_str!("../../../tests/fixtures/transcode/bitrate_presets_s1436.json")).unwrap();
        let source = |title: &str| {
            let media = &fixture["sources"][title];
            (media["width"].as_f64().unwrap(), media["height"].as_f64().unwrap())
        };
        let mut checked = 0;
        for row in fixture["rows"].as_array().unwrap() {
            if row["status"] != 200 || row["video"]["decision"] != "transcode" {
                continue;
            }
            let (width, height) = source(row["title"].as_str().unwrap());
            let cap = row["videoResolution"].as_str().map(|size| {
                let (w, h) = size.split_once('x').unwrap();
                (w.parse::<f64>().unwrap(), h.parse::<f64>().unwrap())
            });
            let want = (row["video"]["width"].as_i64().unwrap(), row["video"]["height"].as_i64().unwrap());
            // The one answer no rounding rule here gives (`fit`): 316x132 on PMS, left unasserted.
            if row["title"] == "Scope Ten Eighty (2011)" && row["videoResolution"] == "420x240" && row["maxVideoBitrate"] == 320 {
                continue;
            }
            assert_eq!(converted_size(width, height, cap, row["maxVideoBitrate"].as_i64()), want, "{row}");
            checked += 1;
        }
        assert!(checked > 450, "{checked}");
        for step in fixture["thresholds"].as_array().unwrap() {
            let (width, height) = source(step["title"].as_str().unwrap());
            let lowest = step["lowest"].as_i64().unwrap();
            let size = |value: &Value| (value[0].as_i64().unwrap(), value[1].as_i64().unwrap());
            assert_eq!(converted_size(width, height, None, Some(lowest)), size(&step["size"]), "{step}");
            assert_eq!(converted_size(width, height, None, Some(lowest - 1)), size(&step["below"]), "{step}");
        }
        // No bitrate and no box: the source's own size, as before.
        assert_eq!(converted_size(1920.0, 1080.0, None, None), (1920, 1080));
        // A box under the ladder's last size is kept, and a whole product is not rounded down.
        assert_eq!(converted_size(1920.0, 1080.0, Some((128.0, 72.0)), Some(100)), (128, 72));
        assert_eq!(fit(854.0, 480.0, 480.0, 320.0, false), (480, 268));
    }

    #[test]
    #[ignore = "requires REX_TRANSCODER pointing to FFmpeg with libx264 and lavfi"]
    fn packets_without_a_timestamp_get_the_one_they_had() {
        // The frame's place cannot be told from its neighbours: with one, two or three B-frames
        // after it the same packet is shown two, three or four frames later (rex#21).
        let ffmpeg = PathBuf::from(std::env::var("REX_TRANSCODER").expect("set REX_TRANSCODER"));
        let root = std::env::temp_dir().join(format!("rex-missing-stamps-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("source.ts");
        // `framecrc` writes what the muxer is given: dts, pts and duration of each packet.
        let packets = |filters: &str| -> Vec<(i64, i64, i64)> {
            let output = Command::new(&ffmpeg).args(["-v", "error", "-i"]).arg(&source)
                .args(["-c:v", "copy", "-bsf:v", filters, "-f", "framecrc", "-"]).output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            String::from_utf8_lossy(&output.stdout).lines().filter(|line| !line.starts_with('#')).map(|line| {
                let field: Vec<i64> = line.split(',').skip(1).take(3).map(|field| field.trim().parse().unwrap()).collect();
                (field[0], field[1], field[2])
            }).collect()
        };
        for order in ["bframes=0", "bframes=1:b-adapt=0", "bframes=2:b-adapt=0:b-pyramid=0", "bframes=3:b-adapt=0:b-pyramid=0", "bframes=3:b-adapt=0:b-pyramid=2", "bframes=16:b-adapt=0:b-pyramid=2"] {
            let made = Command::new(&ffmpeg).args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=160x120:rate=25", "-frames:v", "96", "-c:v", "libx264",
                "-x264-params", &format!("keyint=24:min-keyint=24:scenecut=0:{order}"), "-f", "mpegts"]).arg(&source).status().unwrap();
            assert!(made.success());
            let whole = packets("null");
            assert_eq!(whole.len(), 96, "{order}");
            assert_eq!(packets(MISSING_TIMESTAMPS), whole, "{order}: a stream with every time is left as it is");
            // Nor on a finer clock, as an fMP4 playlist may keep, nor past a gap of four seconds.
            for clock in ["27000000", "1000000000"] {
                let fine = format!(r"setts=pts=PTS+gte(N\,48)*360000:dts=DTS+gte(N\,48)*360000,setts=time_base=1/{clock}:pts=PTS:dts=DTS");
                let back = "setts=time_base=1/90000:pts=PTS:dts=DTS";
                let kept = packets(&format!("{fine},{back}"));
                assert!(kept.iter().any(|packet| packet.1 > packet.0) || order == "bframes=0", "{order}: frames are reordered");
                assert_eq!(packets(&format!("{fine},{MISSING_TIMESTAMPS}")), kept, "{order} at {clock}");
            }
            // The first packet after each keyframe, as YouTube's; then a run of three.
            for lost in [r"eq(mod(N\,24)\,1)", r"between(mod(N\,24)\,4\,6)"] {
                let repaired = packets(&format!(r"setts=dts=if({lost}\,NOPTS\,DTS):pts=if({lost}\,NOPTS\,PTS),{MISSING_TIMESTAMPS}"));
                // Not the last group: `dts2pts` meets the end of the stream there.
                assert_eq!(repaired[..72], whole[..72], "{order} without {lost}");
            }
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn resolution_labels() {
        assert_eq!(resolution_label(1920, 1080), "1080p");
        assert_eq!(resolution_label(718, 404), "SD");
        assert_eq!(resolution_label(1280, 720), "720p");
        assert_eq!(resolution_label(3840, 2160), "4k");
    }
}
