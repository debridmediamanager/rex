use super::{decision, info, json, truthy, universal, Digest, HashMap, Map, Runtime, Value};

type Params = HashMap<String, String>;

// Download Logs and rex support carry these lines. Neither the session handle
// (a bearer credential on the manifest route), nor a raw profile extra, Part,
// or decision text belongs in them. A codec in a decision can come from a feed.
fn codec(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str).and_then(known_codec)
}

fn known_codec(value: &str) -> Option<&str> {
    Some(value).filter(|s| {
        matches!(
            *s,
            "aac"
                | "ac3"
                | "eac3"
                | "dca"
                | "dts"
                | "truehd"
                | "opus"
                | "mp2"
                | "mpeg1video"
                | "wmav2"
                | "wmv2"
                | "wmv3"
                | "pcm_bluray"
                | "eia_608"
                | "prores"
                | "mp3"
                | "flac"
                | "vorbis"
                | "alac"
                | "pcm"
                | "h264"
                | "hevc"
                | "mpeg2video"
                | "mpeg4"
                | "av1"
                | "vp9"
                | "vp8"
                | "vc1"
                | "srt"
                | "ass"
                | "ssa"
                | "pgs"
                | "hdmv_pgs_subtitle"
                | "dvd_subtitle"
                | "vobsub"
                | "mov_text"
                | "webvtt"
        )
    })
}

fn number(v: Option<&Value>) -> Option<i64> {
    let v = v?;
    v.as_i64().or_else(|| v.as_str()?.parse().ok())
}

fn track(stream: Option<&Map<String, Value>>) -> Value {
    let Some(s) = stream else { return Value::Null };
    json!({"id":number(s.get("id")),"index":number(s.get("index")),"codec":codec(s.get("codec"))})
}

// Only expose recognized codec names. A profile extra is arbitrary client input.
// Preserve combinations (including unrestricted fields) from each profile row.
fn formats(profile: &decision::Profile, media: &Value) -> Vec<Value> {
    let Some(container) = media["container"].as_str() else {
        return vec![];
    };
    let mut formats = vec![];
    for row in profile
        .get("directplay")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if row["tag"] != "VideoProfile"
            || row.get("protocol").is_some_and(truthy)
            || !row["container"]
                .as_str()
                .is_some_and(|s| s.split(',').any(|v| v.trim() == container))
        {
            continue;
        }
        let codecs = |field: &str| {
            row[field].as_str().filter(|v| !v.is_empty()).map(|s| {
                s.split(',')
                    .filter_map(|v| known_codec(v.trim()))
                    .take(16)
                    .collect::<Vec<_>>()
            })
        };
        let pair = json!({"video":codecs("codec"),"audio":codecs("audioCodec")});
        if !formats.contains(&pair) {
            formats.push(pair);
        }
        if formats.len() == 8 {
            break;
        }
    }
    formats
}

fn describe(query: &Params, media: &Value, profile: &decision::Profile) -> Value {
    let part = &media["Part"][0];
    let sub = part
        .get("Stream")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .find(|&s| number(s.get("streamType")) == Some(3) && s.get("selected").is_some_and(truthy));
    let max_size = query.get("videoResolution").and_then(|s| {
        let (w, h) = s.split_once('x')?;
        Some([w.trim().parse::<u32>().ok()?, h.trim().parse::<u32>().ok()?])
    });
    let max_kbps = query
        .get("maxVideoBitrate")
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|v| *v > 0)
        .into_iter()
        .chain(decision::video_bitrate_cap(profile))
        .min();
    json!({
        "requestedMedia":query.get("mediaIndex").and_then(|v|v.parse::<i64>().ok()),
        "requestedPart":query.get("partIndex").and_then(|v|v.parse::<i64>().ok()),
        "mediaId":number(media.get("id")),"partId":number(part.get("id")),
        "container":media["container"].as_str().filter(|c| matches!(*c,"mkv"|"mp4"|"avi"|"mpegts"|"mov"|"webm"|"m4v"|"hls"|"asf"|"mpeg"|"ogg"|"wtv"|"rm"|"dv")),
        "profileFormatsForContainer":formats(profile, media),
        "video":codec(media.get("videoCodec")),"height":number(media.get("height")),
        "audio":track(decision::evaluated_audio(media)),"subtitle":track(sub),
        "maxKbps":max_kbps,"maxSize":max_size
    })
}

pub(super) fn session_tag(account: i64, session: &str, key: &str) -> String {
    let digest = sha2::Sha256::digest(format!("{account}\0{session}\0{key}").as_bytes());
    format!("{digest:x}")[..12].to_string()
}

fn reason(text: Option<&str>, mde: bool) -> &'static str {
    match text {
        None if mde => "client direct play decision",
        None => "matched the playback profile",
        Some(s) if s.contains("Direct play is disabled") => "client disabled direct play",
        Some(s) if s.contains("Multi-part") => "all parts requested",
        Some(s) if s.contains("audio enhancement") => "audio processing requested",
        Some(s) if s.contains("WAN bitrate") => "server WAN bitrate limit",
        Some(s) if s.contains("HLS playlist") => "source is a playlist",
        Some(s) if s.contains("audio.bitrate limitation applies:") && s.contains(" < ") => {
            "below the profile minimum audio bitrate"
        }
        Some(s) if s.contains("audio.channels limitation applies:") => {
            "profile audio channel restriction"
        }
        Some(s) if s.contains("video.width limitation applies:") => {
            "profile video width restriction"
        }
        Some(s) if s.contains("video.height limitation applies:") => {
            "profile video height restriction"
        }
        Some(s) if s.contains("video.level limitation applies:") => "unsupported video level",
        Some(s) if s.contains("video.profile limitation applies:") => "unsupported video profile",
        Some(s) if s.contains("video.bitDepth limitation applies:") => {
            "unsupported video bit depth"
        }
        Some(s) if s.contains("part.optimizedForStreaming limitation applies:") => {
            "profile requires streaming optimization"
        }
        Some(s) if s.contains("subtitle codec none") => {
            "profile cannot play this track combination directly"
        }
        Some(s) if s.contains("subtitle") => "profile cannot play the selected subtitles directly",
        Some(s) if s.contains("audio stream") => "profile cannot select that audio track directly",
        Some(s) if s.contains("audio codec") => "profile does not support this audio combination",
        Some(s) if s.contains("bitrate") => "profile bitrate limit",
        Some(s) if s.contains("video codec") => {
            "profile does not support this container and video codec"
        }
        _ => "outside the playback profile",
    }
}

fn compatible(profile: &decision::Profile, media: &Value, report: &Value) -> bool {
    if media["container"] == "hls" || media["Part"].as_array().is_none_or(|p| p.len() != 1) {
        return false;
    }
    if let Some(limit) = report["maxKbps"].as_i64() {
        if number(media.get("bitrate")).is_none_or(|v| v <= 0 || v > limit) {
            return false;
        }
    }
    if let Some(size) = report["maxSize"].as_array() {
        if ["width", "height"].iter().enumerate().any(|(i, k)| {
            number(media.get(*k)).is_none_or(|v| v <= 0 || v > size[i].as_i64().unwrap_or(0))
        }) {
            return false;
        }
    }
    decision::direct_play(profile, media).0
}

impl Runtime {
    // MDE clients decide direct play themselves. A server profile comparison
    // cannot tell which other version such an app would have accepted.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn explain_decision(
        &self,
        query: &Params,
        headers: &Params,
        key: &str,
        versions: &[Value],
        index: usize,
        media: &Value,
        name: &str,
        refusal: Option<&str>,
        plan: Option<&universal::Plan>,
        capped: bool,
        denied: Option<super::limits::AdmissionError>,
    ) {
        let Some(base) = decision::resolve(&self.decision_profiles, name) else {
            return;
        };
        let extra = query
            .get("X-Plex-Client-Profile-Extra")
            .or_else(|| headers.get("x-plex-client-profile-extra"));
        let extended = extra
            .filter(|s| !s.is_empty())
            .map(|s| decision::with_extra(base, s));
        let profile = extended.as_ref().unwrap_or(base);
        let mde = query.get("hasMDE").is_some_and(|s| s == "1");
        let mut report = describe(query, media, profile);
        let session = self.playback_session(query, headers);
        report["session"] = json!(session_tag(
            self.viewer.id,
            query
                .get("session")
                .filter(|s| !s.is_empty())
                .unwrap_or(&session),
            key
        ));
        report["profile"] = json!(name);
        report["mediaIndex"] = json!(index);
        if media["Part"]
            .as_array()
            .is_some_and(|parts| parts.len() > 1)
        {
            for k in ["partId", "audio", "subtitle"] {
                report[k] = Value::Null;
            }
        }
        report["why"] = json!(denied.map_or_else(|| reason(refusal, mde), |e| e.reason()));
        report["serverMaxKbps"] = json!(self.stream_bitrate_limit(query));
        report["decision"] = if denied.is_some() {
            json!("playback denied")
        } else if capped {
            json!("server conversion limit")
        } else if let Some(plan) = plan {
            plan.playback_summary()
        } else if refusal.is_some() {
            json!("conversion unavailable")
        } else {
            json!("direct play")
        };
        let disabled =
            query.get("directPlay").is_some_and(|s| s == "0") || self.processing_requested(query);
        report["otherDirectPlayVersions"] = if denied.is_some() || mde || disabled {
            Value::Null
        } else {
            let matches = versions
                .iter()
                .enumerate()
                .filter(|(i, m)| {
                    *i != index
                        && !self.bandwidth_conversion_required(query, m)
                        && compatible(profile, m, &report)
                })
                .map(|(i, m)| json!({"mediaIndex":i,"height":number(m.get("height"))}))
                .collect::<Vec<_>>();
            Value::Array(matches)
        };
        info!("PLAYBACK decision {report}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn measured_refusals_do_not_blame_unselected_subtitles_or_a_video_cap() {
        let rows: Value =
            serde_json::from_str(include_str!("../../../tests/fixtures/decisions/rows.json"))
                .unwrap();
        let mut seen = [0; 3];
        for line in include_str!("../../../tests/fixtures/decisions/cells.jsonl").lines() {
            let cell: Value = serde_json::from_str(line).unwrap();
            let Some(index) = cell["text"].as_u64() else {
                continue;
            };
            let text = rows["texts"][index as usize].as_str().unwrap();
            let why = reason(Some(text), false);
            if text.contains("subtitle codec none") {
                assert!(!why.contains("subtitle"));
                seen[0] += 1;
            } else if text.contains("audio.bitrate limitation applies:") && text.contains(" < ") {
                assert_eq!(why, "below the profile minimum audio bitrate");
                seen[1] += 1;
            } else if text.contains("video.width limitation applies:") {
                assert_eq!(why, "profile video width restriction");
                seen[2] += 1;
            }
        }
        assert!(seen.into_iter().all(|n| n > 0));
    }

    #[test]
    fn compatible_copy_must_meet_the_request_limits() {
        let profiles =
            decision::parse_profiles(include_str!("../../../data/client_profiles.json")).unwrap();
        let profile = decision::resolve(&profiles, "Roku").unwrap();
        let rows: Value =
            serde_json::from_str(include_str!("../../../tests/fixtures/decisions/rows.json"))
                .unwrap();
        let media = &rows["rows"]["kids:1"]["Media"];
        assert!(compatible(profile, media, &json!({})));
        let formats = formats(profile, media);
        assert_eq!(formats[0]["audio"], json!(["aac", "mp3", "flac"]));
        assert!(!compatible(profile, media, &json!({"maxSize":[1280,720]})));
        assert!(!compatible(profile, media, &json!({"maxKbps":2000})));
        assert_ne!(
            session_tag(1, "private", "11"),
            session_tag(2, "private", "11")
        );
        assert!(!session_tag(1, "private", "11").contains("private"));
    }

    fn recorded(input: &str) -> (Params, Value) {
        let f: Value = serde_json::from_str(input).unwrap();
        let query = serde_json::from_value::<Vec<(String, String)>>(f["query"].clone())
            .unwrap()
            .into_iter()
            .collect();
        (query, f["source_media"].clone())
    }

    #[test]
    fn quality_preset_and_original_are_distinct() {
        let profiles =
            decision::parse_profiles(include_str!("../../../data/client_profiles.json")).unwrap();
        let generic = decision::resolve(&profiles, "Generic").unwrap();
        let (q, media) = recorded(include_str!(
            "../../../tests/fixtures/decisions/plezy_quality_limit_s1422.json"
        ));
        let p = decision::with_extra(generic, &q["X-Plex-Client-Profile-Extra"]);
        let report = describe(&q, &media, &p);
        assert_eq!(report["maxKbps"], 2000);
        assert_eq!(report["maxSize"], json!([1280, 720]));
        assert_eq!(report["audio"]["codec"], "aac");
        let (q, _) = recorded(include_str!(
            "../../../tests/fixtures/decisions/shield_android_tv_decision.json"
        ));
        assert!(describe(&q, &media, generic)["maxSize"].is_null());
    }

    #[test]
    fn selected_track_not_the_first_or_a_url() {
        let f: Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/decision_streams_selected.json"
        ))
        .unwrap();
        let mut streams = f["zen"]["2925"]["item"].clone();
        streams[2]["key"] = json!("https://example.invalid/path?secret=private");
        let media = json!({"Part":[{"Stream":streams}]});
        let report = describe(&Params::new(), &media, &decision::Profile::new());
        assert_eq!(report["audio"]["id"], 19459);
        assert_eq!(report["audio"]["codec"], "eac3");
        assert!(!report.to_string().contains("private"));
    }

    #[test]
    fn web_uses_the_recorded_profile_extras() {
        let profiles =
            decision::parse_profiles(include_str!("../../../data/client_profiles.json")).unwrap();
        let web = decision::resolve(&profiles, "Web").unwrap();
        let f: Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/decisions/web_hevc_main10_s1436.json"
        ))
        .unwrap();
        for row in f["rows"].as_array().unwrap() {
            let media = &f["items"][row["item"].as_str().unwrap()]["Media"][0];
            let profile =
                decision::with_extra(web, row["X-Plex-Client-Profile-Extra"].as_str().unwrap());
            assert_eq!(describe(&Params::new(), media, &profile)["video"], "hevc");
        }
    }
}
