//! The measured plain-form Plex decision engine.
//!
//! `client_profiles.json` is the profile resource shipped by the reference
//! PMS.  The functions below preserve the profile's arbitrary JSON fields and
//! apply the measured check order from the Python oracle.  The fixture corpus
//! tests every selected outcome and the exact text recorded for status-200
//! decisions; status-400 refusal cells intentionally assert only the outcome,
//! matching the Python oracle's corpus contract.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};

pub type Profile = Map<String, Value>;
pub type Profiles = HashMap<String, Profile>;

pub(crate) const IMAGE_SUBTITLES: &[&str] = &[
    "pgs",
    "hdmv_pgs_subtitle",
    "dvd_subtitle",
    "vobsub",
    "dvb_subtitle",
    "dvbsub",
    "xsub",
];

const NO_PROFILE: &str =
    "App cannot direct play this item. No direct play video profile exists for protocol http, with container ";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    DirectPlay,
    Convert,
    Neither,
    Refuse,
}

impl Outcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::DirectPlay => "directplay",
            Self::Convert => "convert",
            Self::Neither => "neither",
            Self::Refuse => "refuse",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    pub outcome: Outcome,
    pub text: Option<String>,
}

pub fn parse_profiles(source: &str) -> Result<Profiles, serde_json::Error> {
    serde_json::from_str(source)
}

fn array(value: Option<&Value>) -> Option<&Vec<Value>> {
    value.and_then(Value::as_array)
}

fn text(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str)
}

/// Python's truth test is used by the reference for optional profile fields.
fn truthy(value: Option<&Value>) -> bool {
    value.is_some_and(crate::metadata::truthy)
}

fn number(value: Option<&Value>) -> Option<f64> {
    match value {
        Some(Value::Bool(value)) => Some(if *value { 1.0 } else { 0.0 }),
        Some(Value::Number(value)) => value.as_f64(),
        Some(Value::String(value)) => value.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn python_string(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "None".to_string(),
        Some(Value::Bool(value)) => {
            if *value {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Some(Value::Number(value)) => value.to_string(),
        Some(Value::String(value)) => value.clone(),
        Some(Value::Array(value)) => format!("{value:?}"),
        Some(Value::Object(value)) => format!("{value:?}"),
    }
}

fn python_string_text(value: Option<&str>) -> String {
    value.unwrap_or("None").to_string()
}

fn shown(value: Option<&Value>) -> String {
    let rendered = python_string(value);
    match number(value) {
        Some(number) if number == number.trunc() => format!("{number:.0}"),
        _ => rendered,
    }
}

fn names(value: Option<&Value>) -> Vec<&str> {
    text(value)
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .collect()
}

fn entries<'a>(object: &'a Map<String, Value>, key: &str) -> Vec<&'a Map<String, Value>> {
    array(object.get(key))
        .into_iter()
        .flat_map(|values| values.iter().filter_map(Value::as_object))
        .collect()
}

fn stream_type(stream: &Map<String, Value>) -> Option<f64> {
    match stream.get("streamType") {
        Some(Value::Number(value)) => value.as_f64(),
        _ => None,
    }
}

fn streams(media: &Value) -> Vec<&Map<String, Value>> {
    let Some(media) = media.as_object() else {
        return Vec::new();
    };
    let Some(parts) = array(media.get("Part")) else {
        return Vec::new();
    };
    let Some(part) = parts.first().and_then(Value::as_object) else {
        return Vec::new();
    };
    array(part.get("Stream"))
        .into_iter()
        .flat_map(|values| values.iter().filter_map(Value::as_object))
        .collect()
}

fn first_audio(streams: &[&Map<String, Value>]) -> Option<usize> {
    streams
        .iter()
        .position(|stream| stream_type(stream) == Some(2.0))
}

fn audio_indices(streams: &[&Map<String, Value>]) -> Vec<usize> {
    streams
        .iter()
        .enumerate()
        .filter_map(|(index, stream)| (stream_type(stream) == Some(2.0)).then_some(index))
        .collect()
}

fn selected_audio(streams: &[&Map<String, Value>]) -> Option<usize> {
    let audio = audio_indices(streams);
    audio
        .iter()
        .copied()
        .find(|index| truthy(streams[*index].get("selected")))
        .or_else(|| audio.first().copied())
}

/// Return the index in the first Part's stream list that the server would play.
pub fn evaluated_audio(media: &Value) -> Option<&Map<String, Value>> {
    let stream_list = streams(media);
    selected_audio(&stream_list).map(|index| stream_list[index])
}

fn value_or<'a>(object: &'a Map<String, Value>, key: &str, fallback: Option<&'a Value>) -> Value {
    object
        .get(key)
        .filter(|value| truthy(Some(value)))
        .cloned()
        .or_else(|| fallback.filter(|value| truthy(Some(value))).cloned())
        .unwrap_or(Value::Null)
}

fn one_if_truthy(value: Option<&Value>) -> Value {
    Value::from(if truthy(value) { 1 } else { 0 })
}

fn is_one(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(true)) => true,
        Some(Value::Number(value)) => number(Some(&Value::Number(value.clone()))) == Some(1.0),
        Some(Value::String(value)) => value == "1",
        _ => false,
    }
}

fn measured_values(
    media: &Value,
    streams: &[&Map<String, Value>],
    selected_audio_index: Option<usize>,
) -> HashMap<String, Value> {
    let media_object = media.as_object().cloned().unwrap_or_default();
    let video = streams
        .iter()
        .find(|stream| stream_type(stream) == Some(1.0))
        .copied()
        .cloned()
        .unwrap_or_default();
    let part = media_object
        .get("Part")
        .and_then(Value::as_array)
        .and_then(|parts| parts.first())
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let optimized = part
        .get("optimizedForStreaming")
        .or_else(|| media_object.get("optimizedForStreaming"));
    let mut values = HashMap::from([
        (
            "video.width".to_string(),
            value_or(&video, "width", media_object.get("width")),
        ),
        (
            "video.height".to_string(),
            value_or(&video, "height", media_object.get("height")),
        ),
        (
            "video.bitDepth".to_string(),
            video.get("bitDepth").cloned().unwrap_or(Value::Null),
        ),
        (
            "video.level".to_string(),
            video.get("level").cloned().unwrap_or(Value::Null),
        ),
        (
            "video.profile".to_string(),
            video.get("profile").cloned().unwrap_or(Value::Null),
        ),
        (
            "video.frameRate".to_string(),
            video.get("frameRate").cloned().unwrap_or(Value::Null),
        ),
        (
            "video.bitrate".to_string(),
            video.get("bitrate").cloned().unwrap_or(Value::Null),
        ),
        (
            "video.refFrames".to_string(),
            video.get("refFrames").cloned().unwrap_or(Value::Null),
        ),
        (
            "video.anamorphic".to_string(),
            one_if_truthy(video.get("anamorphic")),
        ),
        (
            "video.hasScalingMatrix".to_string(),
            one_if_truthy(video.get("hasScalingMatrix")),
        ),
        (
            "video.scanType".to_string(),
            video.get("scanType").cloned().unwrap_or(Value::Null),
        ),
        ("video.separateFields".to_string(), Value::from(0)),
        (
            "video.DOVIProfile".to_string(),
            video.get("DOVIProfile").cloned().unwrap_or(Value::Null),
        ),
        // Plex Web 4.162.1 permits HDR by a `videoTranscodeTarget` match list on it
        // (`tests/fixtures/decisions/web_hevc_main10_s1436.json`).
        (
            "video.colorTrc".to_string(),
            video.get("colorTrc").cloned().unwrap_or(Value::Null),
        ),
        (
            "part.optimizedForStreaming".to_string(),
            Value::from(if is_one(optimized) { 1 } else { 0 }),
        ),
        (
            "part.has64bitOffsets".to_string(),
            one_if_truthy(part.get("has64bitOffsets")),
        ),
    ]);
    if let Some(index) = selected_audio_index {
        let audio = streams[index];
        for (name, key) in [
            ("audio.channels", "channels"),
            ("audio.samplingRate", "samplingRate"),
            ("audio.bitrate", "bitrate"),
            ("audio.profile", "profile"),
            ("audio.bitDepth", "bitDepth"),
        ] {
            values.insert(
                name.to_string(),
                audio.get(key).cloned().unwrap_or(Value::Null),
            );
        }
    }
    values
}

fn limitation(limits: &[&Map<String, Value>], values: &HashMap<String, Value>) -> Option<String> {
    for limit in limits {
        if text(limit.get("onlyTranscodes")) == Some("true") {
            continue;
        }
        let name = text(limit.get("name"));
        let tag = text(limit.get("tag"));
        let Some(name) = name else {
            continue;
        };
        let Some(actual) = values.get(name).filter(|value| !value.is_null()) else {
            continue;
        };
        if matches!(tag, Some("UpperBound") | Some("LowerBound")) {
            let Some(have) = number(Some(actual)) else {
                continue;
            };
            let Some(bound) = number(limit.get("value")) else {
                continue;
            };
            if tag == Some("UpperBound") && have > bound {
                return Some(format!(
                    "{name} limitation applies: {} > {}",
                    shown(Some(actual)),
                    shown(limit.get("value"))
                ));
            }
            if tag == Some("LowerBound") && have < bound {
                return Some(format!(
                    "{name} limitation applies: {} < {}",
                    shown(Some(actual)),
                    shown(limit.get("value"))
                ));
            }
        } else if matches!(tag, Some("Match") | Some("NotMatch")) {
            let actual_text = python_string(Some(actual)).to_lowercase();
            let value = limit.get("value");
            let list = limit.get("list");
            let substring = limit.get("substring");
            let wanted = if truthy(value) {
                python_string(value)
            } else if truthy(list) {
                python_string(list)
            } else if truthy(substring) {
                python_string(substring)
            } else {
                "None".to_string()
            };
            let wanted = if value.is_none_or(Value::is_null) && list.is_some() {
                format!("{wanted} [list]")
            } else {
                wanted
            };
            let hit = if let Some(substring) = text(substring) {
                actual_text.contains(&substring.to_lowercase())
            } else if let Some(list) = text(list) {
                list.split('|')
                    .map(str::to_lowercase)
                    .any(|entry| entry == actual_text)
            } else {
                let expected = python_string(value).to_lowercase();
                actual_text == expected
                    || number(Some(actual))
                        .zip(expected.parse::<f64>().ok())
                        .is_some_and(|(actual, expected)| actual == expected)
            };
            if tag == Some("Match") && !hit {
                return Some(format!(
                    "{name} limitation applies: {} != {wanted}",
                    shown(Some(actual))
                ));
            }
            if tag == Some("NotMatch") && hit {
                return Some(format!(
                    "{name} limitation applies: {} == {wanted}",
                    shown(Some(actual))
                ));
            }
        }
    }
    None
}

/// The first codec-profile limitation `codec` breaks in `scope` (`VideoCodec`,
/// `VideoAudioCodec`), with the `onlyTranscodes` ones included: those are exactly the
/// rules for a stream a conversion copies rather than one the app plays directly.
/// The video bitrate a conversion is held to by the profile: an `upperBound` on `video.bitrate` for
/// any codec (`*`, which an extra's limitation arrives as an empty name) or H.264, which rex converts
/// to. Plezy brings its quality as one in its extra (`add-limitation(scope=videoCodec&scopeName=*&
/// type=upperBound&name=video.bitrate&value=2000)`) with no `maxVideoBitrate`, and a real 1.42.2
/// converts at 2000 (`tests/fixtures/decisions/plezy_quality_limit_s1422.json`).
pub fn video_bitrate_cap(profile: &Profile) -> Option<i64> {
    entries(profile, "codecprofiles")
        .into_iter()
        .filter(|entry| text(entry.get("tag")) == Some("VideoCodec"))
        .filter(|entry| {
            let codecs = names(entry.get("name"));
            codecs.is_empty() || codecs.iter().any(|name| *name == "*" || name.eq_ignore_ascii_case("h264"))
        })
        .flat_map(|entry| entries(entry, "limitations"))
        .filter(|limit| text(limit.get("name")) == Some("video.bitrate") && text(limit.get("tag")).is_some_and(|tag| tag.eq_ignore_ascii_case("UpperBound")))
        .filter_map(|limit| number(limit.get("value")))
        .filter(|value| *value >= 1.0)
        .map(|value| value as i64)
        .min()
}

pub fn codec_limitation(profile: &Profile, scope: &str, codec: &str, media: &Value) -> Option<String> {
    let stream_list = streams(media);
    let values = measured_values(media, &stream_list, selected_audio(&stream_list));
    let groups = entries(profile, "codecprofiles")
        .into_iter()
        .filter(|entry| text(entry.get("tag")) == Some(scope))
        .filter(|entry| names(entry.get("name")).iter().any(|name| *name == "*" || name.eq_ignore_ascii_case(codec)))
        .collect::<Vec<_>>();
    let replaced = replaced_names(&groups);
    let limits = groups
        .into_iter()
        .flat_map(|entry| entries(entry, "limitations"))
        .filter(|limit| unreplaced(limit, &replaced))
        .map(|limit| {
            let mut limit = limit.clone();
            limit.remove("onlyTranscodes");
            limit
        })
        .collect::<Vec<_>>();
    limitation(&limits.iter().collect::<Vec<_>>(), &values)
}

/// The names a client's `add-limitation(...&replace=true)` takes over: that limitation stands
/// in for every other one of its name the stream's codec meets. Plex Web 4.162.1 sends
/// `scopeName=hevc&name=video.bitDepth&value=10&replace=true` for a browser decoding 10-bit HEVC,
/// and a real 1.43.6 then copies a Main 10 stream the Web profile's `*` 8-bit bound would refuse;
/// the same extra without `replace=true` converts it (`web_hevc_main10_s1436.json`).
fn replaced_names(groups: &[&Map<String, Value>]) -> HashSet<String> {
    groups
        .iter()
        .flat_map(|entry| entries(entry, "limitations"))
        .filter(|limit| truthy(limit.get("replace")))
        .filter_map(|limit| text(limit.get("name")).map(str::to_string))
        .collect()
}

fn unreplaced(limit: &Map<String, Value>, replaced: &HashSet<String>) -> bool {
    truthy(limit.get("replace")) || text(limit.get("name")).is_none_or(|name| !replaced.contains(name))
}

/// Why a conversion may not copy this video stream: the profile's codec limitations (a
/// client's `replace=true` ones in place of the profile's own), then the client's
/// `videoTranscodeTarget` limitations for its codec. A real 1.43.6 copies Plex Web 4.162.1's
/// HEVC Main 10 HDR10 into its DASH or HLS conversion only while the extra's `video.colorTrc`
/// list names `smpte2084`, converts a 4K one under a composed `video.width` bound of 1920, and
/// applies such a bound whatever `protocol` it names (`web_hevc_main10_s1436.json`).
/// Not measured: a Dolby Vision stream. Plex Web 4.162.1 says `canDisplayDolbyVision` false and
/// its list names `smpte2084`, which a profile 5 stream also reports, so it keeps the profile's
/// own bounds (`replace` ignored), as before, until a real PMS is measured on one.
pub fn video_copy_limitation(profile: &Profile, codec: &str, media: &Value) -> Option<String> {
    let own = if dolby_vision_profile(media).is_some() {
        let mut own = profile.clone();
        for entry in own.get_mut("codecprofiles").and_then(Value::as_array_mut).into_iter().flatten() {
            for limit in entry.get_mut("limitations").and_then(Value::as_array_mut).into_iter().flatten() {
                if let Some(limit) = limit.as_object_mut() {
                    limit.remove("replace");
                }
            }
        }
        Some(own)
    } else {
        None
    };
    codec_limitation(own.as_ref().unwrap_or(profile), "VideoCodec", codec, media).or_else(|| {
        let stream_list = streams(media);
        let values = measured_values(media, &stream_list, selected_audio(&stream_list));
        let limits = entries(profile, "targetlimitations")
            .into_iter()
            .filter(|entry| names(entry.get("name")).iter().any(|name| *name == "*" || name.eq_ignore_ascii_case(codec)))
            .flat_map(|entry| entries(entry, "limitations"))
            .collect::<Vec<_>>();
        limitation(&limits, &values)
    })
}

/// Whether the profile converts subtitles to `codec` for the client to draw: a
/// `SubtitleProfile` target naming it, outside a download's `static` context (the Web profile's
/// `<SubtitleProfile container="ass" codec="ass" context="all"/>`).
pub fn converts_subtitles_to(profile: &Profile, codec: &str) -> bool {
    entries(profile, "targets").iter().any(|entry| {
        text(entry.get("tag")) == Some("SubtitleProfile")
            && text(entry.get("context")) != Some("static")
            && names(entry.get("codec")).iter().any(|name| name.eq_ignore_ascii_case(codec))
    })
}

fn has_subtitle_target(profile: &Profile) -> bool {
    ["targets", "directplay"].iter().any(|key| {
        entries(profile, key)
            .iter()
            .any(|entry| text(entry.get("tag")) == Some("SubtitleProfile"))
    })
}

pub fn direct_play(profile: &Profile, media: &Value) -> (bool, String) {
    let stream_list = streams(media);
    let audio = audio_indices(&stream_list);
    let selected_audio_index = selected_audio(&stream_list);
    let first_audio_index = first_audio(&stream_list);
    let can_select = entries(profile, "settings").iter().any(|setting| {
        text(setting.get("name")) == Some("DirectPlayStreamSelection")
            && text(setting.get("value")) == Some("true")
    });
    let not_first = "App cannot direct play this item. Selected audio stream is not the first audio stream and app cannot select audio streams in direct play.";
    if selected_audio_index.is_some() && first_audio_index != selected_audio_index && !can_select {
        return (false, not_first.to_string());
    }

    let media_object = media.as_object();
    let container = media_object.and_then(|value| text(value.get("container")));
    let video_codec = media_object.and_then(|value| text(value.get("videoCodec")));
    let candidates = entries(profile, "directplay")
        .into_iter()
        .filter(|entry| {
            text(entry.get("tag")) == Some("VideoProfile")
                && !truthy(entry.get("protocol"))
                && names(entry.get("container")).contains(&container.unwrap_or(""))
                && (!truthy(entry.get("codec"))
                    || names(entry.get("codec")).contains(&video_codec.unwrap_or("")))
        })
        .collect::<Vec<_>>();
    if candidates.is_empty() {
        return (
            false,
            format!(
                "{NO_PROFILE}{}, and video codec {}.",
                python_string_text(container),
                python_string_text(video_codec)
            ),
        );
    }

    let subtitle_index = stream_list
        .iter()
        .position(|stream| stream_type(stream) == Some(3.0) && truthy(stream.get("selected")));
    if let Some(index) = subtitle_index {
        if truthy(stream_list[index].get("key")) && !has_subtitle_target(profile) {
            return (
                false,
                "App cannot direct play this item. Selected sidecar subtitle stream cannot be direct played."
                    .to_string(),
            );
        }
    }

    let skip_unselected = entries(profile, "settings").iter().any(|setting| {
        text(setting.get("name")) == Some("StreamUnselectedIncompatibleAudioStreams")
            && text(setting.get("value")) == Some("true")
    });
    let audio_codec = selected_audio_index.and_then(|index| text(stream_list[index].get("codec")));
    for index in &audio {
        if skip_unselected && Some(*index) != selected_audio_index {
            continue;
        }
        let codec = text(stream_list[*index].get("codec"));
        let compatible = candidates.iter().any(|entry| {
            !truthy(entry.get("audioCodec"))
                || codec.is_none()
                || names(entry.get("audioCodec")).contains(&codec.unwrap_or(""))
        });
        if !compatible {
            return (
                false,
                format!(
                    "{NO_PROFILE}{}, video codec {}, and audio codec {}.",
                    python_string_text(container),
                    python_string_text(video_codec),
                    python_string_text(codec)
                ),
            );
        }
    }
    let candidates = candidates
        .into_iter()
        .filter(|entry| {
            !truthy(entry.get("audioCodec"))
                || audio_codec.is_none()
                || names(entry.get("audioCodec")).contains(&audio_codec.unwrap_or(""))
        })
        .collect::<Vec<_>>();
    if candidates.is_empty() {
        return (
            false,
            format!(
                "{NO_PROFILE}{}, video codec {}, and audio codec {}.",
                python_string_text(container),
                python_string_text(video_codec),
                python_string_text(audio_codec)
            ),
        );
    }

    if let Some(index) = subtitle_index {
        let subtitle = stream_list[index];
        if !truthy(subtitle.get("key")) {
            let subtitle_codec = text(subtitle.get("codec"));
            let convertible = has_subtitle_target(profile)
                && subtitle_codec.is_none_or(|codec| !IMAGE_SUBTITLES.contains(&codec));
            let candidates = candidates
                .iter()
                .filter(|entry| {
                    convertible
                        || names(entry.get("subtitleCodec")).contains(&subtitle_codec.unwrap_or(""))
                        || names(entry.get("subtitleFormat"))
                            .contains(&subtitle_codec.unwrap_or(""))
                })
                .collect::<Vec<_>>();
            if candidates.is_empty() {
                return (
                    false,
                    format!(
                        "{NO_PROFILE}{}, using video codec {}, audio codec {}, and subtitle codec {}.",
                        python_string_text(container),
                        python_string_text(video_codec),
                        python_string_text(audio_codec),
                        python_string_text(subtitle_codec)
                    ),
                );
            }
        }
    }

    if let Some(index) = subtitle_index {
        let subtitle = stream_list[index];
        if !truthy(subtitle.get("key")) && !can_select {
            let embedded = stream_list
                .iter()
                .enumerate()
                .filter_map(|(index, stream)| {
                    (stream_type(stream) == Some(3.0) && !truthy(stream.get("key")))
                        .then_some(index)
                })
                .collect::<Vec<_>>();
            if !embedded.is_empty() && embedded[0] != index {
                return (
                    false,
                    "App cannot direct play this item. Selected embedded subtitle stream is not the first embedded subtitle stream."
                        .to_string(),
                );
            }
        }
    }

    let values = measured_values(media, &stream_list, selected_audio_index);
    let mut groups = Vec::new();
    for holder in entries(profile, "containerprofiles") {
        let holder_names = names(holder.get("name"));
        if text(holder.get("tag")) == Some("VideoContainer")
            && (holder_names.contains(&"*") || holder_names.contains(&container.unwrap_or("")))
        {
            groups.push((0_u8, holder));
        }
    }
    for codec in entries(profile, "codecprofiles") {
        let codec_names = names(codec.get("name"));
        let is_video = text(codec.get("tag")) == Some("VideoCodec")
            && (codec_names.contains(&"*") || codec_names.contains(&video_codec.unwrap_or("")));
        let is_audio = text(codec.get("tag")) == Some("VideoAudioCodec")
            && selected_audio_index.is_some()
            && (codec_names.contains(&"*") || codec_names.contains(&audio_codec.unwrap_or("")));
        if is_video || is_audio {
            groups.push((if codec_names.contains(&"*") { 2 } else { 1 }, codec));
        }
    }
    groups.sort_by_key(|(rank, _)| *rank);
    let video_groups = groups
        .iter()
        .filter(|(_, group)| text(group.get("tag")) == Some("VideoCodec"))
        .map(|(_, group)| *group)
        .collect::<Vec<_>>();
    let replaced = replaced_names(&video_groups);
    for (_, group) in groups {
        let limits = entries(group, "limitations")
            .into_iter()
            .filter(|limit| text(group.get("tag")) != Some("VideoCodec") || unreplaced(limit, &replaced))
            .collect::<Vec<_>>();
        if let Some(reason) = limitation(&limits, &values) {
            return (
                false,
                format!("This app cannot play this item. The reason is: {reason}."),
            );
        }
    }
    (true, "Direct play OK.".to_string())
}

fn dolby_vision_profile(media: &Value) -> Option<&Value> {
    streams(media)
        .into_iter()
        .find(|stream| stream_type(stream) == Some(1.0))
        .and_then(|stream| truthy(stream.get("DOVIPresent")).then(|| stream.get("DOVIProfile")))
        .flatten()
}

/// The protocols a profile declares on its conversion targets, in declaration order
/// (the same targets `conversion` walks: `VideoProfile`, not `static`).
fn declared_protocols(profile: &Profile) -> Vec<&str> {
    streaming_targets(profile)
        .into_iter()
        .filter_map(|target| text(target.get("protocol")))
        .collect()
}

fn streaming_targets(profile: &Profile) -> Vec<&Map<String, Value>> {
    entries(profile, "targets")
        .into_iter()
        .filter(|target| {
            text(target.get("tag")) == Some("VideoProfile")
                && text(target.get("context")) != Some("static")
        })
        .collect()
}

/// A client may send `protocol=*` (Plex for Android opening a live HLS channel from a library
/// row), where `conversion` compares the string against a target's one declared protocol and so
/// finds none: 4005 "No conversion profile found for protocol *". plexlab (1.43.4,
/// `tests/fixtures/decisions/protocol_wildcard_s1434.json`) converts exactly `*` to the profile's
/// first declared protocol (hls for Android and for Plex Web), and refuses everything else that
/// names no protocol of its own -- ` * `, `*,*`, `*,hls`, `hls,http` -- with that 4005, as rex
/// does by passing them on for a file. With no declared protocol `*` is `hls` for an HLS-container
/// source and `http` otherwise (not measured: every profile plexlab was asked as declares one).
///
/// Casting. When a Plex app casts to another Plex client the receiving device becomes the
/// client, and a TV asks for `protocol=http` for an HLS-container item (a source's playlist, which
/// no PMS holds, so nothing to measure against). Generic, Universal TV, Android, tvOS and Samsung
/// declare only an HLS streaming target, so `conversion` found no `http` one and refused every
/// queued item (mrapierre, rex#21: ~100 in 16 s). For an HLS item only, `http` -- or a list,
/// whose first entry the profile converts on wins -- is `hls` when the profile does NOT convert
/// on what was asked but DOES on `hls`. Profiles that convert on `http` (Roku, Chromecast, Plex
/// Desktop: their Matroska stream, `tests/test_http_mkv.py`) are found by asking `conversion`
/// itself and keep exactly that path; a file's protocol is never changed.
pub fn effective_protocol<'a>(
    profile: Option<&'a Profile>,
    requested: &'a str,
    media: Option<&Value>,
) -> &'a str {
    if requested == "*" {
        if let Some(first) = profile.map(declared_protocols).unwrap_or_default().first() {
            return first;
        }
        return if is_hls_source(media) { "hls" } else { "http" };
    }
    let Some(profile) = profile.filter(|_| is_hls_source(media)) else {
        return requested;
    };
    let converts = |protocol: &str| conversion(profile, protocol, media) == Outcome::Convert;
    // A Dolby Vision profile 5 channel converts on nothing, which said "no profile for http"
    // (4005) of a client whose hls target only that colour rules out (2003). So a protocol that
    // converts nothing here is `hls` as well where the profile has that target and no other.
    let declares = |protocol: &str| conversion(profile, protocol, None) == Outcome::Convert;
    if requested.contains(',') {
        let listed = || requested.split(',').map(str::trim).filter(|entry| !entry.is_empty() && *entry != "*");
        if let Some(listed) = listed().find(|entry| converts(entry)) {
            return listed;
        }
        if converts("hls") {
            return "hls";
        }
        return listed().find(|entry| declares(entry)).unwrap_or(if declares("hls") { "hls" } else { requested });
    }
    if requested == "http"
        && conversion(profile, "http", media) == Outcome::Neither
        && (converts("hls") || conversion(profile, "http", None) == Outcome::Neither && declares("hls"))
    {
        return "hls";
    }
    requested
}

/// The Media cut to its Part `index` (whole when it has none there), as a decision, its
/// conversion and its start each read it. A source may push an HLS playlist and a file as the
/// parts of one item, whose Media names one container for both: the playlist was direct played
/// as a file, or the file refused as a playlist. Such a Part's own container, video codec,
/// duration and bitrate stand in for the Media's, which are its first Part's; parts that are all
/// files keep the Media's, which is what a real PMS was measured on.
pub fn cut_to_part(media: &Value, index: usize) -> Value {
    let mut cut = media.clone();
    let part = media.get("Part").and_then(Value::as_array).and_then(|parts| parts.get(index));
    if let (Some(object), Some(part)) = (cut.as_object_mut(), part) {
        let own = text(part.get("container"));
        if own.is_some() && (own == Some("hls")) != (text(media.get("container")) == Some("hls")) {
            object.insert("container".to_string(), part["container"].clone());
            // A live playlist has no duration: with the file's it was converted as a film that long.
            match part.get("duration") {
                Some(duration) => object.insert("duration".to_string(), duration.clone()),
                None => object.shift_remove("duration"),
            };
            // The WAN limit is held against the Media's bitrate: this Part's, or none, which converts.
            let whole = |name: &str| part.get(name).and_then(Value::as_i64).filter(|value| *value > 0);
            match whole("size").zip(whole("duration")) {
                Some((bytes, ms)) => object.insert("bitrate".to_string(), Value::from(bytes.saturating_mul(8) / ms)),
                None => object.shift_remove("bitrate"),
            };
            // Direct play reads the codec off the Media: an HEVC file is no H.264 for the playlist before it.
            if let Some(codec) = crate::catalog::part_streams(part).iter()
                .find(|stream| stream.as_object().and_then(stream_type) == Some(1.0))
                .and_then(|stream| stream.get("codec"))
            {
                object.insert("videoCodec".to_string(), codec.clone());
            }
        }
        object.insert("Part".to_string(), Value::Array(vec![part.clone()]));
    }
    cut
}

/// The standard HLS streaming target given to a profile that declares none (see
/// `effective_profile`). The single source of truth for that default.
pub const DEFAULT_HLS_EXTRA: &str = "add-transcode-target(type=videoProfile&context=streaming&protocol=hls&container=mpegts&videoCodec=h264&audioCodec=aac)";

/// The profile a decision and its transcode plan both use: the profile with the client's
/// `X-Plex-Client-Profile-Extra` applied. When the item is an HLS source and neither the profile
/// nor the Extra has a streaming video target (Generic has none; Universal TV only static ones),
/// `DEFAULT_HLS_EXTRA` stands in so the profile can convert. A TV that is cast to behaves like
/// these profiles and otherwise refuses every item (4005, protocol http). A target naming no
/// protocol (the bundled renderer profiles, PlayStation 3's) is a target: those keep theirs alone.
pub fn effective_profile(profile: &Profile, extra: &str, media: Option<&Value>) -> Profile {
    let applied = if extra.is_empty() { profile.clone() } else { with_extra(profile, extra) };
    if is_hls_source(media) && streaming_targets(&applied).is_empty() {
        return with_extra(&applied, DEFAULT_HLS_EXTRA);
    }
    applied
}

/// True when the item's first Part is an HLS playlist rather than a file.
pub fn is_hls_source(media: Option<&Value>) -> bool {
    media
        .and_then(|media| media.get("Part"))
        .and_then(Value::as_array)
        .and_then(|parts| parts.first())
        .and_then(|part| text(part.get("container")))
        == Some("hls")
}

pub fn conversion(profile: &Profile, protocol: &str, media: Option<&Value>) -> Outcome {
    let source_codec = if media
        .and_then(dolby_vision_profile)
        .and_then(|profile| number(Some(profile)))
        == Some(5.0)
    {
        Some(
            streams(media.expect("DoVi profile came from media"))
                .into_iter()
                .find(|stream| stream_type(stream) == Some(1.0))
                .and_then(|stream| stream.get("codec").filter(|value| truthy(Some(value))))
                .map(|value| python_string(Some(value)))
                .unwrap_or_default()
                .to_lowercase(),
        )
    } else {
        None
    };
    for target in entries(profile, "targets") {
        if text(target.get("tag")) != Some("VideoProfile")
            || text(target.get("context")) == Some("static")
        {
            continue;
        }
        let target_codec_text = target
            .get("videoCodec")
            .filter(|value| truthy(Some(value)))
            .map(|value| python_string(Some(value)))
            .unwrap_or_default();
        let target_codecs = target_codec_text
            .split(',')
            .map(str::trim)
            .filter(|piece| !piece.is_empty())
            .map(str::to_lowercase)
            .collect::<Vec<_>>();
        let blocked = source_codec
            .as_ref()
            .is_some_and(|source| !target_codecs.iter().any(|codec| codec == source));
        let declared = target.get("protocol").filter(|value| !value.is_null());
        if text(declared) == Some(protocol) {
            if !blocked {
                return Outcome::Convert;
            }
            continue;
        }
        if declared.is_none() && protocol == "http" {
            if text(target.get("container")) == Some("asf") {
                // Xbox 360's asf-only target. Its 400 is the audio's: a Media with no audio
                // stream (a raw .avc, .m2v, .fli or .vp3 on plexscratch42, 2026-11-04) is
                // 3000/2000/4007, "Implementation for video encoder 'wmv2' not found."
                if media.is_some_and(|media| !streams(media).iter().any(|stream| stream_type(stream) == Some(2.0))) {
                    return Outcome::Neither;
                }
                return Outcome::Refuse;
            }
            if !blocked {
                return Outcome::Convert;
            }
        }
    }
    Outcome::Neither
}

/// `profile` is the one the decision used (`effective_profile`).
pub fn dolby_vision_blocked(
    profile: Option<&Profile>,
    media: Option<&Value>,
    protocol: &str,
) -> bool {
    let Some(profile) = profile else {
        return false;
    };
    let Some(media) = media else {
        return false;
    };
    if dolby_vision_profile(media).and_then(|profile| number(Some(profile))) != Some(5.0) {
        return false;
    }
    conversion(profile, protocol, None) == Outcome::Convert
        && conversion(profile, protocol, Some(media)) != Outcome::Convert
}

pub fn resolve<'a>(profiles: &'a Profiles, name: &str) -> Option<&'a Profile> {
    let mut profile = profiles.get(name);
    let mut seen = HashSet::new();
    while let Some(current) = profile {
        let Some(redirect_value) = current.get("redirect") else {
            break;
        };
        if !truthy(Some(redirect_value)) {
            break;
        }
        let Some(redirect) = text(Some(redirect_value)) else {
            break;
        };
        if !seen.insert(redirect.to_string()) {
            break;
        }
        profile = profiles.get(redirect);
    }
    profile
}

/// The profile with what `X-Plex-Client-Profile-Extra` adds to it: `add-direct-play-profile`
/// and `add-limitation`. Plex for Android adds `type=notMatch&name=video.DOVIProfile&value=5`
/// for HEVC on a device without Dolby Vision profile 5, and a real 1.42.2 then refuses that
/// direct play ("video.DOVIProfile limitation applies: 5 == 5") while a non-DV HEVC file still
/// plays (`tests/fixtures/decisions/dovi_profile5_limitation_s1422.json`). Plex for iOS names
/// the empty `Generic` profile and brings its whole HLS target in an `add-transcode-target`,
/// which a real 1.42.2 converts to (`tests/fixtures/decisions/generic_transcode_target_s1422.json`).
// ponytail: the other directives (settings) are not applied to the decision.
pub fn with_extra(profile: &Profile, extra: &str) -> Profile {
    let mut profile = profile.clone();
    let capital = |word: &str| {
        let mut chars = word.chars();
        chars.next().map(|first| first.to_ascii_uppercase().to_string() + chars.as_str()).unwrap_or_default()
    };
    for directive in extra.split('+') {
        let Some((kind, rest)) = directive.split_once('(') else {
            continue;
        };
        // Plezy sends `audioCodec=aac%2Cac3%2Ceac3%2Cmp3`, which a real 1.42.2 reads as the list
        // Plex's apps send with plain commas (`tests/fixtures/decisions/plezy_codec_lists_s1422.json`).
        let pairs: HashMap<&str, String> = rest
            .trim_end_matches(')')
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .map(|(key, value)| (key, crate::runtime::percent_decode(value)))
            .collect();
        let named = |key: &str| pairs.get(key).map(String::as_str).unwrap_or("");
        // The profile resource says "any" with an empty field; a client's extra says `*`.
        let field = |key: &str| Value::from(Some(named(key)).filter(|value| *value != "*").unwrap_or(""));
        let (list, entry) = match kind.trim() {
            "add-direct-play-profile" if named("type") == "videoProfile" => (
                "directplay",
                serde_json::json!({"tag": "VideoProfile", "container": field("container"),
                    "codec": field("videoCodec"), "audioCodec": field("audioCodec")}),
            ),
            "add-transcode-target" if named("type") == "videoProfile" => (
                "targets",
                serde_json::json!({"tag": "VideoProfile", "context": field("context"), "protocol": field("protocol"),
                    "container": field("container"), "codec": field("videoCodec"), "audioCodec": field("audioCodec"),
                    "subtitleCodec": field("subtitleCodec")}),
            ),
            "add-limitation" => {
                let mut limit = serde_json::json!({"name": field("name"), "tag": capital(named("type")), "value": field("value")});
                // A match list (`list=bt709|...|smpte2084`) and `replace=true`, both measured on
                // Plex Web 4.162.1's HEVC extra (`web_hevc_main10_s1436.json`).
                if pairs.contains_key("list") {
                    limit["list"] = field("list");
                }
                if named("replace") == "true" {
                    limit["replace"] = Value::Bool(true);
                }
                // A `videoTranscodeTarget` limitation bounds what a conversion may copy of its
                // `scopeName` codec; the conversion's own profile limits are a separate list.
                let list = if named("scope") == "videoTranscodeTarget" { "targetlimitations" } else { "codecprofiles" };
                (list, serde_json::json!({"tag": capital(named("scope")), "name": field("scopeName"), "limitations": [limit]}))
            }
            _ => continue,
        };
        if let Some(Value::Array(entries)) = profile.get_mut(list) {
            entries.push(entry);
        } else {
            profile.insert(list.to_string(), Value::Array(vec![entry]));
        }
    }
    profile
}

pub fn decide(
    profiles: &Profiles,
    name: &str,
    media: &Value,
    protocol: &str,
    direct: bool,
) -> Decision {
    let Some(profile) = resolve(profiles, name) else {
        return Decision {
            outcome: Outcome::Refuse,
            text: None,
        };
    };
    decide_profile(profile, media, protocol, direct)
}

pub fn decide_profile(profile: &Profile, media: &Value, protocol: &str, direct: bool) -> Decision {
    let mut text = "App cannot direct play this item. Direct play is disabled.".to_string();
    if direct {
        let (ok, reason) = direct_play(profile, media);
        text = reason;
        if ok {
            return Decision {
                outcome: Outcome::DirectPlay,
                text: Some(text),
            };
        }
    }
    Decision {
        outcome: conversion(
            profile,
            if protocol.is_empty() {
                "http"
            } else {
                protocol
            },
            Some(media),
        ),
        text: Some(text),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    const PROFILES: &str = include_str!("../../data/client_profiles.json");
    const ROWS: &str = include_str!("../../tests/fixtures/decisions/rows.json");
    const CELLS: &str = include_str!("../../tests/fixtures/decisions/cells.jsonl");

    fn integer(value: Option<&Value>) -> Option<i64> {
        value.and_then(Value::as_i64)
    }

    fn expected_outcome(cell: &Map<String, Value>) -> Outcome {
        if integer(cell.get("status")) != Some(200) {
            return Outcome::Refuse;
        }
        if integer(cell.get("directPlayDecisionCode")) == Some(1000) {
            return Outcome::DirectPlay;
        }
        if integer(cell.get("generalDecisionCode")) == Some(1001)
            || integer(cell.get("transcodeDecisionCode")) == Some(4002)
        {
            return Outcome::Convert;
        }
        if integer(cell.get("generalDecisionCode")) == Some(2000) {
            return Outcome::Neither;
        }
        panic!("unrecognised measured decision cell: {cell:?}");
    }

    #[test]
    fn measured_corpus_matches_outcomes_and_status_200_texts() {
        let profiles = parse_profiles(PROFILES).expect("profile fixture parses");
        let rows: Value = serde_json::from_str(ROWS).expect("row fixture parses");
        let row_map = rows["rows"].as_object().expect("rows object");
        let texts = rows["texts"].as_array().expect("texts array");
        let mut measured = 0;
        let mut outcome_matches = 0;
        let mut exact_matches = 0;
        let mut recorded = 0;
        let mut recorded_matches = 0;
        for line in CELLS.lines().filter(|line| !line.trim().is_empty()) {
            let cell: Value = serde_json::from_str(line).expect("decision cell parses");
            let cell = cell.as_object().expect("decision cell object");
            let row = row_map
                .get(cell["row"].as_str().expect("row name"))
                .expect("row exists");
            let media = row.get("Media").expect("row media");
            let answer = decide(
                &profiles,
                cell["profile"].as_str().expect("profile name"),
                media,
                "http",
                true,
            );
            let wanted = expected_outcome(cell);
            let exact = answer.outcome == wanted
                && (wanted == Outcome::Refuse
                    || answer.text.as_deref()
                        == cell
                            .get("text")
                            .and_then(Value::as_u64)
                            .and_then(|index| texts.get(index as usize))
                            .and_then(Value::as_str));
            if cell.get("state").and_then(Value::as_str) == Some("pre-selection") {
                recorded += 1;
                recorded_matches += usize::from(exact);
            } else {
                measured += 1;
                outcome_matches += usize::from(answer.outcome == wanted);
                exact_matches += usize::from(exact);
                assert!(exact, "decision mismatch for {cell:?}: got {answer:?}");
            }
        }
        assert_eq!(profiles.len(), 78);
        assert_eq!(row_map.len(), 57);
        assert_eq!(measured, 4368);
        assert_eq!(outcome_matches, measured);
        assert_eq!(exact_matches, measured);
        assert_eq!(recorded, 156);
        assert_eq!(recorded_matches, 67);
    }

    #[test]
    fn redirects_and_missing_profiles_follow_reference_resolution() {
        let profiles = parse_profiles(PROFILES).expect("profile fixture parses");
        assert_eq!(resolve(&profiles, "Chrome"), resolve(&profiles, "Web"));
        assert!(resolve(&profiles, "Raspberry PI").is_none());
    }

    #[test]
    fn numeric_helpers_match_python_json_semantics() {
        assert_eq!(number(Some(&Value::String(" 2.0 ".to_string()))), Some(2.0));

        let numeric = serde_json::json!({
            "Part": [{"Stream": [{"streamType": 2, "selected": true}]}]
        });
        let textual = serde_json::json!({
            "Part": [{"Stream": [{"streamType": "2", "selected": true}]}]
        });
        assert_eq!(
            evaluated_audio(&numeric).and_then(|stream| stream.get("streamType")),
            Some(&Value::from(2))
        );
        assert!(evaluated_audio(&textual).is_none());
    }

    const DOVI: &str = include_str!("../../tests/fixtures/decisions/dovi_profile5_limitation_s1422.json");

    #[test]
    fn a_client_extra_limitation_refuses_dolby_vision_profile_5_as_a_real_pms_does() {
        let profiles = parse_profiles(PROFILES).expect("profile fixture parses");
        let fixture: Value = serde_json::from_str(DOVI).expect("dovi fixture parses");
        let samsung = resolve(&profiles, "Samsung").expect("Samsung profile");
        let mut checked = 0;
        for row in fixture["decisions"].as_array().expect("decisions") {
            if !row["label"].as_str().unwrap_or("").contains("-samsung-") {
                continue;
            }
            let media = &fixture["items"][row["item"].as_str().expect("item")]["Media"][0];
            let extra = row["req_headers"]["X-Plex-Client-Profile-Extra"].as_str().unwrap_or("");
            let answer = decide_profile(&with_extra(samsung, extra), media, "hls", true);
            let reference = &row["response"];
            let direct = reference["directPlayDecisionCode"].as_i64() == Some(1000);
            assert_eq!(answer.outcome == Outcome::DirectPlay, direct, "{}", row["label"]);
            assert_eq!(answer.text.as_deref(), reference["directPlayDecisionText"].as_str(), "{}", row["label"]);
            if !direct {
                assert_eq!(reference["transcodeDecisionCode"].as_i64(), Some(2003), "{}", row["label"]);
                assert!(dolby_vision_blocked(resolve(&profiles, "Samsung"), Some(media), "hls"), "{}", row["label"]);
            }
            checked += 1;
        }
        assert_eq!(checked, 6);
    }

    const GENERIC: &str = include_str!("../../tests/fixtures/decisions/generic_transcode_target_s1422.json");

    #[test]
    fn a_client_extra_transcode_target_lets_the_generic_profile_convert_as_a_real_pms_does() {
        let profiles = parse_profiles(PROFILES).expect("profile fixture parses");
        let fixture: Value = serde_json::from_str(GENERIC).expect("generic fixture parses");
        let media = &fixture["items"]["1"]["Media"][0];
        let rows = fixture["decisions"].as_array().expect("decisions");
        for row in rows {
            let name = row["req_headers"]["X-Plex-Client-Profile-Name"].as_str().expect("profile name");
            let extra = row["req_headers"]["X-Plex-Client-Profile-Extra"].as_str().unwrap_or("");
            let profile = with_extra(resolve(&profiles, name).expect("profile"), extra);
            let answer = decide_profile(&profile, media, "hls", false);
            let converts = row["response"]["generalDecisionCode"].as_i64() == Some(1001);
            assert_eq!(answer.outcome == Outcome::Convert, converts, "{}", row["label"]);
        }
        assert_eq!(rows.len(), 4);
    }

    const PLEZY: &str = include_str!("../../tests/fixtures/decisions/plezy_codec_lists_s1422.json");

    #[test]
    fn a_client_extra_codec_list_joined_with_an_encoded_comma_is_the_same_list_as_a_real_pms_reads_it() {
        let profiles = parse_profiles(PROFILES).expect("profile fixture parses");
        let fixture: Value = serde_json::from_str(PLEZY).expect("plezy fixture parses");
        let media = &fixture["items"]["1"]["Media"][0];
        let rows = fixture["decisions"].as_array().expect("decisions");
        for row in rows {
            let label = row["label"].as_str().expect("label");
            let asked = |name: &str| {
                row["query"].as_array().expect("query").iter().find(|pair| pair[0] == name).and_then(|pair| pair[1].as_str()).expect(name)
            };
            let profile = with_extra(resolve(&profiles, asked("X-Plex-Client-Profile-Name")).expect("profile"), asked("X-Plex-Client-Profile-Extra"));
            let converts = row["response"]["generalDecisionCode"].as_i64() == Some(1001);
            assert_eq!(decide_profile(&profile, media, "hls", false).outcome == Outcome::Convert, converts, "{label}");
            let target = profile["targets"].as_array().expect("targets").iter().find(|target| target["protocol"] == "hls").expect("hls target");
            assert_eq!(target["audioCodec"], "aac,ac3,eac3,mp3", "{label}");
            let video = if target["container"] == "mp4" { "hevc,h264" } else { "h264" };
            assert_eq!(target["codec"], video, "{label}");
        }
        assert_eq!(rows.len(), 6);
    }

    const WEB_HEVC: &str = include_str!("../../tests/fixtures/decisions/web_hevc_main10_s1436.json");

    #[test]
    fn plex_web_hevc_main_10_is_copied_where_a_real_pms_copies_it_and_hdr_only_where_the_client_permits_it() {
        let profiles = parse_profiles(PROFILES).expect("profile fixture parses");
        let fixture: Value = serde_json::from_str(WEB_HEVC).expect("web hevc fixture parses");
        let web = resolve(&profiles, "Web").expect("Web profile");
        let rows = fixture["rows"].as_array().expect("rows");
        for row in rows {
            let label = row["label"].as_str().expect("label");
            let media = &fixture["items"][row["item"].as_str().expect("item")]["Media"][0];
            let profile = with_extra(web, row["X-Plex-Client-Profile-Extra"].as_str().expect("extra"));
            let copied = row["video"]["decision"] == "copy";
            let refused = video_copy_limitation(&profile, "hevc", media);
            assert_eq!(refused.is_none(), copied, "{label}: {refused:?}");
        }
        assert_eq!(rows.len(), 23);
        // Not measured: the same HDR10 stream carrying Dolby Vision keeps the Web profile's own
        // 8-bit bound, as before, rather than following Plex Web's HEVC bound.
        let mut dovi = fixture["items"]["1"]["Media"][0].clone();
        let video = dovi["Part"][0]["Stream"].as_array_mut().expect("streams").iter_mut().find(|stream| stream["streamType"] == 1).expect("video");
        video["DOVIPresent"] = Value::Bool(true);
        video["DOVIProfile"] = Value::from(5);
        let extra = rows.iter().find(|row| row["label"] == "web-hevc10-dash-1").expect("row")["X-Plex-Client-Profile-Extra"].as_str().expect("extra");
        assert!(video_copy_limitation(&with_extra(web, extra), "hevc", &dovi).is_some());
    }

    /// `protocol=*` and lists must resolve to a protocol the profile converts to; a single
    /// concrete value must come back untouched (Plex for Android's live HLS channel, 4005).
    #[test]
    fn an_unrecognised_protocol_falls_back_and_a_concrete_one_is_untouched() {
        let profiles = parse_profiles(PROFILES).expect("profile fixture parses");
        let android = resolve(&profiles, "Android").expect("Android profile");
        let hls_media = serde_json::json!({"Part": [{"container": "hls"}]});
        let file_media = serde_json::json!({"Part": [{"container": "mkv"}]});
        // single recognised values, whatever the profile or media: exactly as before.
        // The one exception is `http` on an HLS item for a profile with no http target (a cast to a
        // TV): `cast_http_on_an_hls_item_resolves_to_hls_when_the_profile_has_no_http_target`.
        for value in ["http", "hls", "dash", "mp4"] {
            let expected = if value == "http" { "hls" } else { value };
            assert_eq!(effective_protocol(Some(android), value, Some(&hls_media)), expected);
            assert_eq!(effective_protocol(Some(android), value, Some(&file_media)), value);
            assert_eq!(effective_protocol(None, value, None), value);
        }
        // `*`: the profile's own declared protocol. A list names no protocol and stays as sent,
        // refused as plexlab refuses it (`plexlab_converts_exactly_a_bare_wildcard`).
        assert_eq!(effective_protocol(Some(android), "*", Some(&file_media)), "hls");
        for value in ["*,*", " * ", "*,hls", "hls,http", "http,hls", "dash,*"] {
            assert_eq!(effective_protocol(Some(android), value, Some(&file_media)), value, "{value}");
        }
        // On an HLS item a list is the first entry the profile converts on, else hls (a cast).
        for value in ["*,*", "*,hls", "hls,http", "http,hls", "dash,*"] {
            assert_eq!(effective_protocol(Some(android), value, Some(&hls_media)), "hls", "{value}");
        }
        // no profile: hls for an hls source, else the old default.
        assert_eq!(effective_protocol(None, "*", Some(&hls_media)), "hls");
        assert_eq!(effective_protocol(None, "*", Some(&file_media)), "http");
        assert_eq!(effective_protocol(None, "*", None), "http");
        // and conversion now succeeds for `*` where it refused before.
        let wide = effective_protocol(Some(android), "*", Some(&hls_media));
        assert_eq!(conversion(android, "*", Some(&hls_media)), Outcome::Neither);
        assert_eq!(conversion(android, wide, Some(&hls_media)), Outcome::Convert);
    }

    const PROTOCOL_WILDCARD: &str = include_str!("../../tests/fixtures/decisions/protocol_wildcard_s1434.json");

    #[test]
    fn plexlab_converts_exactly_a_bare_wildcard() {
        let profiles = parse_profiles(PROFILES).expect("profile fixture parses");
        let fixture: Value = serde_json::from_str(PROTOCOL_WILDCARD).expect("fixture parses");
        let media = &fixture["item"];
        let rows = fixture["rows"].as_array().expect("rows");
        for row in rows {
            let profile = resolve(&profiles, row["client"].as_str().expect("client")).expect("profile");
            let sent = row["protocol"].as_str().expect("protocol");
            let protocol = effective_protocol(Some(profile), sent, Some(media));
            let converted = row["transcodeDecisionCode"] == 1001;
            assert_eq!(conversion(profile, protocol, Some(media)) == Outcome::Convert, converted, "{} {sent:?}", row["client"]);
            if let Some(answered) = row["Media"]["protocol"].as_str().filter(|_| converted) {
                assert_eq!(protocol, answered, "{} {sent:?}", row["client"]);
            }
        }
        assert_eq!(rows.len(), 20);
    }

    /// Review (PR 21, CodeRabbit): the protocol must come from the profile the decision is made
    /// with, i.e. WITH the client's `X-Plex-Client-Profile-Extra` applied. The empty Generic
    /// profile declares no protocol, so a file-backed item with `protocol=*` used to resolve to
    /// `http` and then match no target of the extra's HLS transcode.
    #[test]
    fn protocol_star_on_a_file_item_uses_the_extra_applied_profile() {
        let profiles = parse_profiles(PROFILES).expect("profile fixture parses");
        let generic = resolve(&profiles, "Generic").expect("Generic profile");
        let extra = "add-transcode-target(type=videoProfile&context=streaming&protocol=hls&container=mpegts&videoCodec=h264&audioCodec=aac)";
        for container in ["mkv", "mp4"] {
            let file_media = serde_json::json!({"Part": [{"container": container}]});
            // before the fix: base profile -> http -> nothing to convert to.
            let base = effective_protocol(Some(generic), "*", Some(&file_media));
            assert_eq!(base, "http", "{container}");
            assert_eq!(decide_profile(&with_extra(generic, extra), &file_media, base, false).outcome, Outcome::Neither, "{container}");
            // after: one extra-applied profile picks the protocol and decides.
            let profile = with_extra(generic, extra);
            let protocol = effective_protocol(Some(&profile), "*", Some(&file_media));
            assert_eq!(protocol, "hls", "{container}");
            assert_eq!(decide_profile(&profile, &file_media, protocol, false).outcome, Outcome::Convert, "{container}");
            // a single concrete protocol is untouched, extra or not.
            assert_eq!(effective_protocol(Some(&profile), "http", Some(&file_media)), "http", "{container}");
            assert_eq!(effective_protocol(Some(&profile), "hls", Some(&file_media)), "hls", "{container}");
        }
    }

    /// Cast playback: a receiving TV asks for `protocol=http` on an HLS-container item under a
    /// profile that declares only an HLS target. That used to refuse ("No conversion profile
    /// found for protocol http"); it must now resolve to `hls` and convert. Profiles that
    /// already convert on `http`, and file containers, must be left exactly as they were.
    #[test]
    fn cast_http_on_an_hls_item_resolves_to_hls_when_the_profile_has_no_http_target() {
        let profiles = parse_profiles(PROFILES).expect("profile fixture parses");
        let hls_media = serde_json::json!({"Part": [{"container": "hls"}]});
        let profile_of = |value: Value| -> Profile { value.as_object().cloned().expect("profile object") };
        let hls_only = profile_of(serde_json::json!({"targets": [
            {"tag": "VideoProfile", "context": "streaming", "protocol": "hls", "container": "mpegts", "videoCodec": "h264", "audioCodec": "aac"}
        ]}));
        // (a) an hls-only streaming profile: refused on http before, converts on hls now.
        assert_eq!(conversion(&hls_only, "http", Some(&hls_media)), Outcome::Neither);
        let protocol = effective_protocol(Some(&hls_only), "http", Some(&hls_media));
        assert_eq!(protocol, "hls");
        assert_eq!(conversion(&hls_only, protocol, Some(&hls_media)), Outcome::Convert);
        // the extra-applied Generic profile (an hls transcode target) behaves the same way.
        let generic = resolve(&profiles, "Generic").expect("Generic profile");
        let extra = "add-transcode-target(type=videoProfile&context=streaming&protocol=hls&container=mpegts&videoCodec=h264&audioCodec=aac)";
        let with_hls = with_extra(generic, extra);
        let protocol = effective_protocol(Some(&with_hls), "http", Some(&hls_media));
        assert_eq!(protocol, "hls");
        assert_eq!(decide_profile(&with_hls, &hls_media, protocol, false).outcome, Outcome::Convert);
        // (b) a Roku-like profile that declares http keeps http and still converts.
        let roku_like = profile_of(serde_json::json!({"targets": [
            {"tag": "VideoProfile", "context": "streaming", "protocol": "http", "container": "mkv", "videoCodec": "h264", "audioCodec": "aac"},
            {"tag": "VideoProfile", "context": "streaming", "protocol": "hls", "container": "mpegts", "videoCodec": "h264", "audioCodec": "aac"}
        ]}));
        assert_eq!(effective_protocol(Some(&roku_like), "http", Some(&hls_media)), "http");
        assert_eq!(conversion(&roku_like, "http", Some(&hls_media)), Outcome::Convert);
        // a target with no protocol at all also answers http in `conversion`: left alone.
        let undeclared = profile_of(serde_json::json!({"targets": [
            {"tag": "VideoProfile", "context": "streaming", "container": "mkv", "videoCodec": "h264", "audioCodec": "aac"}
        ]}));
        assert_eq!(effective_protocol(Some(&undeclared), "http", Some(&hls_media)), "http");
        // the shipped profiles that already convert on http are untouched, and the five that
        // refused now resolve to hls and convert.
        for name in ["Roku", "Chromecast", "Plex Desktop"] {
            let profile = resolve(&profiles, name).unwrap_or_else(|| panic!("{name} profile"));
            assert_eq!(conversion(profile, "http", Some(&hls_media)), Outcome::Convert, "{name}");
            assert_eq!(effective_protocol(Some(profile), "http", Some(&hls_media)), "http", "{name}");
        }
        for name in ["Generic", "Android", "tvOS", "Samsung", "Universal TV"] {
            let profile = resolve(&profiles, name).unwrap_or_else(|| panic!("{name} profile"));
            let profile = with_extra(profile, extra);
            let protocol = effective_protocol(Some(&profile), "http", Some(&hls_media));
            assert_eq!(protocol, "hls", "{name}");
            assert_eq!(conversion(&profile, protocol, Some(&hls_media)), Outcome::Convert, "{name}");
        }
        // (c) a non-HLS item (mkv) asking for http is unchanged, whatever the profile.
        let mkv_media = serde_json::json!({"Part": [{"container": "mkv"}]});
        for profile in [&hls_only, &roku_like, &undeclared, &with_hls] {
            assert_eq!(effective_protocol(Some(profile), "http", Some(&mkv_media)), "http");
        }
        assert_eq!(effective_protocol(Some(&hls_only), "http", None), "http");
        assert_eq!(effective_protocol(None, "http", Some(&hls_media)), "http");
        // (d) other single concrete values stay untouched on an HLS item.
        for value in ["hls", "dash", "mp4"] {
            assert_eq!(effective_protocol(Some(&hls_only), value, Some(&hls_media)), value);
        }
    }

    /// Generic (no targets) and Universal TV (static targets only) declare no streaming target.
    /// With no Extra on an HLS item they get the default hls target and convert; everything
    /// else is unchanged.
    #[test]
    fn a_profile_with_no_streaming_target_gets_a_default_hls_target_for_hls_items() {
        let profiles = parse_profiles(PROFILES).expect("profile fixture parses");
        let hls_media = serde_json::json!({"Part": [{"container": "hls"}]});
        let mkv_media = serde_json::json!({"Part": [{"container": "mkv"}]});
        let profile_of = |value: Value| -> Profile { value.as_object().cloned().expect("profile object") };
        let universal_like = profile_of(serde_json::json!({"targets": [
            {"tag": "VideoProfile", "context": "static", "protocol": "http", "container": "mp4", "videoCodec": "h264", "audioCodec": "aac"},
            {"tag": "SubtitleProfile", "context": "streaming", "protocol": "http", "container": "srt"}
        ]}));
        let mut declaring_none = vec![universal_like];
        for name in ["Generic", "Universal TV"] {
            declaring_none.push(resolve(&profiles, name).unwrap_or_else(|| panic!("{name} profile")).clone());
        }
        for raw in &declaring_none {
            assert!(declared_protocols(raw).is_empty());
            let profile = effective_profile(raw, "", Some(&hls_media));
            for requested in ["http", "hls"] {
                let protocol = effective_protocol(Some(&profile), requested, Some(&hls_media));
                assert_eq!(protocol, "hls");
                assert_eq!(decide_profile(&profile, &hls_media, protocol, false).outcome, Outcome::Convert);
            }
            // a file-backed item gets no default: unchanged.
            assert_eq!(effective_profile(raw, "", Some(&mkv_media)), *raw);
            assert_eq!(effective_profile(raw, "", None), *raw);
            assert_eq!(effective_protocol(Some(raw), "http", Some(&mkv_media)), "http");
            // the client's own Extra wins; the default is not added on top.
            let own = effective_profile(raw, DEFAULT_HLS_EXTRA, Some(&hls_media));
            assert_eq!(own, with_extra(raw, DEFAULT_HLS_EXTRA));
            let other = "add-transcode-target(type=videoProfile&context=streaming&protocol=hls&container=mpegts&videoCodec=hevc&audioCodec=aac)";
            assert_eq!(effective_profile(raw, other, Some(&hls_media)), with_extra(raw, other));
        }
        // profiles that already declare a streaming target are unchanged without an Extra.
        for name in ["Android", "Roku", "Chromecast", "tvOS", "Samsung", "Plex Desktop"] {
            let raw = resolve(&profiles, name).unwrap_or_else(|| panic!("{name} profile"));
            assert!(!declared_protocols(raw).is_empty(), "{name}");
            assert_eq!(effective_profile(raw, "", Some(&hls_media)), *raw, "{name}");
        }
        // nor a profile whose streaming targets name no protocol: the bundled renderers' do.
        let unnamed: Vec<&String> = profiles.keys().filter(|name| {
            resolve(&profiles, name).is_some_and(|raw| declared_protocols(raw).is_empty() && !streaming_targets(raw).is_empty())
        }).collect();
        assert!(!unnamed.is_empty());
        for name in unnamed {
            let raw = resolve(&profiles, name).unwrap();
            assert_eq!(effective_profile(raw, "", Some(&hls_media)), *raw, "{name}");
        }
        for (name, expected) in [("Chromecast", "http"), ("Android", "hls"), ("tvOS", "hls"), ("Samsung", "hls")] {
            assert_eq!(effective_protocol(resolve(&profiles, name), "http", Some(&hls_media)), expected, "{name}");
        }
        // A Dolby Vision profile 5 channel is refused for that, not for want of a profile.
        let dovi = serde_json::json!({"videoCodec": "hevc", "Part": [{"container": "hls", "Stream": [{"streamType": 1, "codec": "hevc", "DOVIPresent": true, "DOVIProfile": 5}]}]});
        let generic = resolve(&profiles, "Generic").expect("Generic");
        assert!(!dolby_vision_blocked(Some(generic), Some(&dovi), "hls"));
        assert!(dolby_vision_blocked(Some(&effective_profile(generic, "", Some(&dovi))), Some(&dovi), "hls"));
        let roku = resolve(&profiles, "Roku").expect("Roku");
        assert_eq!(effective_protocol(Some(roku), "http", Some(&hls_media)), "http");
    }

    /// Every shipped profile, asking for a Dolby Vision profile 5 channel: where the same channel
    /// without it converts, the refusal names the colour (2003) and never a missing profile.
    #[test]
    fn a_dolby_vision_profile_5_channel_is_refused_for_its_colour_over_any_protocol() {
        let profiles = parse_profiles(PROFILES).expect("profile fixture parses");
        let channel = |stream: Value| serde_json::json!({"videoCodec": "hevc", "container": "hls", "Part": [{"container": "hls", "Stream": [stream]}]});
        let plain = channel(serde_json::json!({"streamType": 1, "codec": "hevc"}));
        let dovi = channel(serde_json::json!({"streamType": 1, "codec": "hevc", "DOVIPresent": true, "DOVIProfile": 5}));
        let mut refused = Vec::new();
        for name in profiles.keys() {
            let raw = resolve(&profiles, name).expect("profile");
            for requested in ["http", "hls", "*", "http,hls", "hls,http"] {
                let decided = |media: &Value| {
                    let profile = effective_profile(raw, "", Some(media));
                    let protocol = effective_protocol(Some(&profile), requested, Some(media)).to_string();
                    let outcome = conversion(&profile, &protocol, Some(media));
                    (dolby_vision_blocked(Some(&profile), Some(media), &protocol), outcome, protocol)
                };
                let (_, outcome, protocol) = decided(&plain);
                let (blocked, own, with) = decided(&dovi);
                if outcome == Outcome::Convert && own != Outcome::Convert {
                    assert!(blocked, "{name} asking {requested}: {with}, {protocol} without Dolby Vision");
                    refused.push((name.as_str(), requested));
                }
            }
        }
        for case in [("Generic", "http"), ("Android", "http"), ("Generic", "http,hls"), ("Generic", "hls")] {
            assert!(refused.contains(&case), "{case:?}");
        }
    }

    #[test]
    fn a_cut_media_names_the_container_of_a_part_that_is_or_follows_a_playlist() {
        let media = |own: &str, parts: [Option<&str>; 2]| serde_json::json!({"container": own, "Part": parts.map(|container| match container {
            Some(container) => serde_json::json!({"container": container}),
            None => serde_json::json!({}),
        })});
        let mixed = media("mkv", [Some("mkv"), Some("hls")]);
        assert_eq!(cut_to_part(&mixed, 0)["container"], "mkv");
        assert_eq!(cut_to_part(&mixed, 1), serde_json::json!({"container": "hls", "Part": [{"container": "hls"}]}));
        let mut film = mixed.clone();
        film["duration"] = serde_json::json!(30000);
        assert_eq!(cut_to_part(&film, 0)["duration"], 30000);
        assert!(cut_to_part(&film, 1).get("duration").is_none(), "a live playlist after a film is no 30 s film");
        // A 20 Mbps film after a 2 Mbps playlist is held to the WAN limit as 20 Mbps.
        let mut film_second = media("hls", [Some("hls"), Some("mkv")]);
        film_second["bitrate"] = serde_json::json!(2000);
        assert!(cut_to_part(&film_second, 1).get("bitrate").is_none());
        film_second["Part"][1]["duration"] = serde_json::json!(30000);
        film_second["Part"][1]["size"] = serde_json::json!(75_000_000);
        assert_eq!(cut_to_part(&film_second, 1)["bitrate"], 20000);
        assert_eq!(cut_to_part(&film_second, 0)["bitrate"], 2000);
        let playlist_first = media("hls", [Some("hls"), Some("mkv")]);
        assert_eq!(cut_to_part(&playlist_first, 0)["container"], "hls");
        assert_eq!(cut_to_part(&playlist_first, 1)["container"], "mkv");
        // Files keep the Media's, and a Part that names none says nothing against it.
        assert_eq!(cut_to_part(&media("mkv", [Some("mkv"), Some("mp4")]), 1)["container"], "mkv");
        assert_eq!(cut_to_part(&media("hls", [None, None]), 1)["container"], "hls");
        assert_eq!(cut_to_part(&mixed, 2), mixed);

        // An HEVC file after an H.264 playlist is asked about as HEVC, its streams packed or not.
        let profiles = parse_profiles(PROFILES).expect("profile fixture parses");
        let roku = resolve(&profiles, "Roku").expect("Roku");
        for (codec, plays) in [("h264", true), ("hevc", false)] {
            let streams = serde_json::json!([{"streamType": 1, "codec": codec, "index": 0}, {"streamType": 2, "codec": "aac", "index": 1, "selected": true}]);
            let of = |file: Value| serde_json::json!({"container": "hls", "videoCodec": "h264", "Part": [{"container": "hls"}, file]});
            let cut = cut_to_part(&of(serde_json::json!({"container": "mkv", "Stream": streams})), 1);
            assert_eq!(cut["videoCodec"], codec);
            assert_eq!(direct_play(roku, &cut).0, plays, "{codec}");
            let packed = of(serde_json::json!({"container": "mkv", crate::catalog::PACKED_STREAMS: streams.to_string()}));
            assert_eq!(cut_to_part(&packed, 1)["videoCodec"], codec);
        }
    }
}
