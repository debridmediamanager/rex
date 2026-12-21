//! Plex metadata-agent IVA extras and `/services/iva/assets/*` 302 redirects.

use super::*;

struct ParentInfo {
    guid: Option<String>,
    art: Option<Value>,
    title: String,
    section: Value,
}

/// A row copied onto a new key (a split, a show its episode moves to) owns none of its
/// original's clips: it fetches its own agent extras on its first open.
pub(super) fn forget_extras(row: &mut Value) {
    if let Some(object) = row.as_object_mut() {
        object.shift_remove("_extrasFetched");
        object.shift_remove("_extrasFresh");
        object.shift_remove("primaryExtraKey");
    }
}

pub(super) fn is_trailer(row: &Value) -> bool {
    row.get("extraType")
        .and_then(|value| value.as_i64().or_else(|| string_value(value).trim().parse().ok()))
        == Some(1)
}

/// The url an agent clip's Part plays from: only one this module stored (`_ivaAsset`), and only
/// on IVA's own host, since the transcoder hands it to FFmpeg and the route redirects to it.
pub(super) fn part_external_url(part: &Value) -> Option<&str> {
    part.get("_ivaAsset")?;
    part.get("_url").and_then(Value::as_str).filter(|url| iva_host(url))
}

/// Measured on plexlab (1.43.4, 2026-12-21): PMS answers every `/services/iva/assets/{id}/video.mp4`
/// with a 302 to `https://video.internetvideoarchive.net/video.mp4?...`, and the agent's `/extras`
/// answer names the same host. Any other url in an agent answer is not played or redirected to.
fn iva_host(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else { return false };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    if host.contains(['@', ':']) {
        return false;
    }
    let host = host.to_ascii_lowercase();
    host == "internetvideoarchive.net" || host.ends_with(".internetvideoarchive.net")
}

/// No Content-Type on 302 (cycle 16); `wire::envelope` adds standard and CORS headers.
pub(super) fn redirect_to_url(url: &str) -> Response {
    Response {
        status: 302,
        content_type: String::new(),
        body: Vec::new(),
        // plexlab's 302 says `Cache-Control: public` (2026-12-21); the envelope would add no-cache.
        headers: vec![("Location".to_string(), url.to_string()), ("Cache-Control".to_string(), "public".to_string())],
        close: false,
        doc: None,
    }
}

fn nonempty_str<'a>(value: Option<&'a Value>) -> Option<&'a str> {
    value.and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn as_i64(value: Option<&Value>) -> Option<i64> {
    value.and_then(|v| v.as_i64().or_else(|| v.as_str()?.trim().parse::<i64>().ok()))
}

fn copy_ints(dst: &mut Map<String, Value>, src: &Value, keys: &[&str]) {
    for &key in keys {
        if let Some(value) = as_i64(src.get(key)) {
            dst.insert(key.to_string(), json!(value));
        }
    }
}

fn copy_strs(dst: &mut Map<String, Value>, src: &Value, keys: &[&str]) {
    for &key in keys {
        if let Some(value) = nonempty_str(src.get(key)) {
            dst.insert(key.to_string(), json!(value));
        }
    }
}

fn extra_identity(row: &Value) -> Option<String> {
    nonempty_str(row.get("ratingKey").or_else(|| row.get("guid")))
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

fn url_params(url: &str) -> Vec<(String, String)> {
    url.split_once('?')
        .map(|(_, q)| parse_query(q.split('#').next().unwrap_or("")))
        .unwrap_or_default()
}

fn find_param<'a>(params: &'a [(String, String)], name: &str) -> Option<&'a str> {
    params
        .iter()
        .find(|(k, v)| k.eq_ignore_ascii_case(name) && !v.is_empty())
        .map(|(_, v)| v.as_str())
}

fn iva_asset_id(row: &Value, media_url: &str, params: &[(String, String)]) -> Option<String> {
    if let Some(rest) = nonempty_str(row.get("ratingKey")).and_then(|rk| rk.strip_prefix("iva-")) {
        if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
            return Some(rest.to_string());
        }
    }
    if !media_url.contains("internetvideoarchive.net") {
        return None;
    }
    find_param(params, "publishedid")
        .filter(|id| id.bytes().all(|b| b.is_ascii_digit()))
        .map(str::to_string)
}

fn agent_media_url(media: &Value) -> Option<&str> {
    media
        .get("url")
        .or_else(|| media.pointer("/Part/0/url"))
        .and_then(Value::as_str)
        .filter(|url| iva_host(url))
}

fn build_streams(agent_part: Option<&Value>, rating: i64, media_index: usize) -> Vec<Value> {
    let Some(raw) = agent_part.and_then(|part| part.get("Stream")).and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(raw.len());
    for (si, stream) in raw.iter().enumerate() {
        if !stream.is_object() {
            continue;
        }
        let stream_type = as_i64(stream.get("streamType")).unwrap_or(0);
        let id = rating * 1000 + (media_index as i64) * 10 + (si as i64) + 1;
        let mut dst = Map::new();
        dst.insert("id".to_string(), json!(id));
        dst.insert("streamType".to_string(), json!(stream_type));
        // Measured: IVA video streams omit `selected`.
        if stream_type != 1 && stream.get("selected").is_some_and(truthy) {
            dst.insert("selected".to_string(), json!(true));
        }
        copy_strs(&mut dst, stream, &["codec"]);
        dst.insert("index".to_string(), json!(as_i64(stream.get("index")).unwrap_or(si as i64)));
        copy_ints(&mut dst, stream, &["bitrate", "height", "width", "channels"]);
        copy_strs(&mut dst, stream, &["language"]);
        if let Some(raw_code) = nonempty_str(stream.get("languageCode")) {
            let tag = nonempty_str(stream.get("languageTag")).unwrap_or(raw_code);
            let code = mediainfo::language_code_of_tag(tag).unwrap_or_else(|| raw_code.to_string());
            dst.insert("languageTag".to_string(), json!(tag));
            dst.insert("languageCode".to_string(), json!(code));
        }
        mediainfo::stream_titles(&mut dst, None, None);
        if stream_type == 1 {
            // Measured: IVA video streams use `SD (H.264)` for `displayTitle` too.
            if let Some(ext) = dst.get("extendedDisplayTitle").cloned() {
                dst.insert("displayTitle".to_string(), ext);
            }
        }
        if !dst.contains_key("displayTitle") {
            if let Some(display) = nonempty_str(stream.get("displayTitle")) {
                dst.insert("displayTitle".to_string(), json!(display));
                dst.insert("extendedDisplayTitle".to_string(), json!(display));
            }
        }
        out.push(Value::Object(dst));
    }
    out
}

fn has_iva_media(agent_row: &Value) -> bool {
    agent_row
        .get("Media")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|media| {
            agent_media_url(media)
                .is_some_and(|url| iva_asset_id(agent_row, url, &url_params(url)).is_some())
        })
}

fn build_clip_row(
    key: &str,
    stamp: i64,
    added_at: i64,
    index: i64,
    parent: &ParentInfo,
    parent_key: &str,
    agent_id: &str,
    agent_row: &Value,
) -> Option<Value> {
    let rating = key.parse::<i64>().unwrap_or(0);
    let raw_media = agent_row.get("Media").and_then(Value::as_array)?;
    let mut media_rows = Vec::new();
    let mut first_iva: Option<String> = None;

    for (mi, media) in raw_media.iter().enumerate() {
        let Some(url) = agent_media_url(media) else { continue };
        let params = url_params(url);
        let Some(asset_id) = iva_asset_id(agent_row, url, &params) else { continue };
        if first_iva.is_none() {
            first_iva = Some(asset_id.clone());
        }
        let media_id = rating * 100 + mi as i64;
        let part_id = if mi < 10 { rating * 10 + mi as i64 } else { media_id };
        let agent_part = media.pointer("/Part/0");
        let streams = build_streams(agent_part, rating, mi);

        let container = nonempty_str(media.get("container"))
            .or_else(|| nonempty_str(agent_part.and_then(|p| p.get("container"))))
            .or_else(|| nonempty_str(media.get("extension")))
            .unwrap_or("mp4");
        let duration = as_i64(media.get("duration"))
            .or_else(|| as_i64(agent_part.and_then(|p| p.get("duration"))))
            .or_else(|| as_i64(agent_row.get("duration")));
        let bitrate = as_i64(media.get("bitrate"));
        let fmt = find_param(&params, "fmt").unwrap_or("4");
        let kb_owned;
        let kb = match find_param(&params, "videokbrate") {
            Some(v) => v,
            None => {
                kb_owned = bitrate.unwrap_or(750).to_string();
                &kb_owned
            }
        };

        let mut part_map = Map::new();
        part_map.insert("id".to_string(), json!(part_id));
        if let Some(duration) = duration {
            part_map.insert("duration".to_string(), json!(duration));
        }
        part_map.insert("container".to_string(), json!(container));
        part_map.insert("key".to_string(), json!(format!("/services/iva/assets/{asset_id}/video.mp4?fmt={fmt}&bitrate={kb}")));
        part_map.insert("_ivaAsset".to_string(), json!(asset_id));
        part_map.insert("_ivaFmt".to_string(), json!(fmt));
        part_map.insert("_ivaBitrate".to_string(), json!(kb));
        part_map.insert("_url".to_string(), json!(url));
        if !streams.is_empty() {
            part_map.insert("Stream".to_string(), Value::Array(streams));
        }

        let mut media_map = Map::new();
        media_map.insert("id".to_string(), json!(media_id));
        if let Some(duration) = duration {
            media_map.insert("duration".to_string(), json!(duration));
        }
        copy_ints(&mut media_map, media, &["bitrate", "width", "height"]);
        if let Some(ratio) = media.get("aspectRatio").and_then(Value::as_f64) {
            media_map.insert("aspectRatio".to_string(), json!(ratio));
        } else if let (Some(w), Some(h)) = (as_i64(media.get("width")), as_i64(media.get("height"))) {
            if w > 0 && h > 0 {
                // Snap near-16:9 (e.g. 480x272 -> 1.78, measured).
                let raw = w as f64 / h as f64;
                let ratio = if (raw - 16.0 / 9.0).abs() < 0.03 { 1.78 } else { (raw * 100.0).round() / 100.0 };
                media_map.insert("aspectRatio".to_string(), json!(ratio));
            }
        }
        copy_strs(&mut media_map, media, &["audioCodec", "videoCodec", "videoResolution"]);
        media_map.insert("container".to_string(), json!(container));
        if media.get("optimizedForStreaming").is_some_and(truthy) {
            media_map.insert("optimizedForStreaming".to_string(), json!(1));
        }
        media_map.insert("protocol".to_string(), json!(nonempty_str(media.get("protocol")).unwrap_or("mp4")));
        media_map.insert("premium".to_string(), json!(true));
        media_map.insert("hasVoiceActivity".to_string(), json!(false));
        media_map.insert("Part".to_string(), json!([Value::Object(part_map)]));
        media_rows.push(Value::Object(media_map));
    }

    let asset_id = first_iva?;
    let extra_type = as_i64(agent_row.get("extraType"))
        .filter(|&n| n > 0)
        .unwrap_or_else(|| scan::pushed_extra_type(nonempty_str(agent_row.get("subtype"))));
    let subtype = nonempty_str(agent_row.get("subtype")).unwrap_or_else(|| scan::extra_subtype(extra_type));
    let title = nonempty_str(agent_row.get("title")).unwrap_or(&parent.title);
    // Measured: PMS derives `year` and `originallyAvailableAt` from `addedAt`.
    let (added_year, added_month, added_day) = utc_ymd(added_at);

    let mut clip = Map::new();
    clip.insert("ratingKey".to_string(), json!(key));
    clip.insert("key".to_string(), json!(format!("/library/metadata/{key}")));
    clip.insert("guid".to_string(), json!(format!("iva://api.internetvideoarchive.com/2.0/DataService/VideoAssets({asset_id})")));
    clip.insert("type".to_string(), json!("clip"));
    clip.insert("title".to_string(), json!(title));
    clip.insert("summary".to_string(), json!(agent_row.get("summary").and_then(Value::as_str).unwrap_or("")));
    clip.insert("index".to_string(), json!(index));
    clip.insert("year".to_string(), json!(added_year));
    if let Some(thumb_url) = nonempty_str(agent_row.get("thumb")) {
        clip.insert("thumb".to_string(), json!(format!("/library/metadata/{key}/thumb/{stamp}")));
        clip.insert("_poster_url".to_string(), json!(thumb_url));
    }
    // Measured: only trailers carry `primaryGuid`.
    if let Some(parent_guid) = parent.guid.as_deref().filter(|g| extra_type == 1 && g.starts_with("plex://")) {
        clip.insert("primaryGuid".to_string(), json!(parent_guid));
    }
    if let Some(art) = &parent.art {
        clip.insert("art".to_string(), art.clone());
    }
    clip.insert("subtype".to_string(), json!(subtype));
    if let Some(duration) = as_i64(agent_row.get("duration")).or_else(|| as_i64(media_rows[0].get("duration"))) {
        clip.insert("duration".to_string(), json!(duration));
    }
    clip.insert("originallyAvailableAt".to_string(), json!(format!("{added_year:04}-{added_month:02}-{added_day:02}")));
    clip.insert("addedAt".to_string(), json!(added_at));
    clip.insert("extraType".to_string(), json!(extra_type));
    clip.insert("Media".to_string(), Value::Array(media_rows));
    clip.insert("_parentRatingKey".to_string(), json!(parent_key));
    clip.insert("_librarySectionID".to_string(), parent.section.clone());
    clip.insert("_agentExtra".to_string(), json!(agent_id));
    Some(Value::Object(clip))
}

impl Runtime {
    /// Reconcile `_agentExtra` clips for a movie/show without touching source-pushed clips.
    pub(super) fn sync_agent_extras(&mut self, parent_key: &str, agent_rows: &[Value]) -> bool {
        let Some(parent) = self.catalog.get(parent_key).and_then(|row| {
            matches!(row.get("type").and_then(Value::as_str), Some("movie" | "show")).then(|| ParentInfo {
                guid: nonempty_str(row.get("guid")).map(str::to_string),
                art: row.get("art").filter(|art| !art.is_null()).cloned(),
                title: nonempty_str(row.get("title")).unwrap_or("Extra").to_string(),
                section: row.get("librarySectionID").cloned().unwrap_or(Value::Null),
            })
        }) else {
            return false;
        };

        let mut source_max_index = 0i64;
        let mut existing: HashMap<String, Value> = HashMap::new();
        for clip in self.extras_of(parent_key) {
            if let Some(agent_id) = clip.get("_agentExtra").and_then(Value::as_str) {
                existing.insert(agent_id.to_string(), clip.clone());
            } else {
                source_max_index = source_max_index.max(clip_index(clip));
            }
        }
        if agent_rows.is_empty() && existing.is_empty() {
            return self.mark_extras_fetched(parent_key);
        }

        let stamp = now();
        let mut changed = false;
        let mut seen = HashSet::new();
        let mut next_index = source_max_index;
        for agent_row in agent_rows {
            let Some(agent_id) = extra_identity(agent_row) else { continue };
            if !seen.insert(agent_id.clone()) || !has_iva_media(agent_row) {
                continue;
            }
            let prev = existing.remove(&agent_id);
            let (key, added_at) = match &prev {
                Some(old) => (
                    key_of(old).unwrap_or_else(|| self.mint_key()),
                    old.get("addedAt").and_then(Value::as_i64).unwrap_or(stamp),
                ),
                None => (self.mint_key(), stamp),
            };
            next_index += 1;
            let Some(mut built) = build_clip_row(&key, stamp, added_at, next_index, &parent, parent_key, &agent_id, agent_row) else {
                next_index -= 1;
                continue;
            };
            if let (Some(old), Some(built_obj)) = (&prev, built.as_object_mut()) {
                // The artwork pass's own fields too, or an unchanged answer rewrites the row and
                // restamps its thumb on every refresh.
                if old.get("_poster_url") == built_obj.get("_poster_url") {
                    for field in ["thumb", "_thumbFor"] {
                        if let Some(value) = old.get(field) {
                            built_obj.insert(field.to_string(), value.clone());
                        }
                    }
                }
                if old.get("art") == built_obj.get("art") {
                    if let Some(value) = old.get("_artFor") {
                        built_obj.insert("_artFor".to_string(), value.clone());
                    }
                }
                for field in accounts::VIEW_FIELDS.iter().copied().chain(std::iter::once("skipCount")) {
                    if let Some(value) = old.get(field) {
                        built_obj.insert(field.to_string(), value.clone());
                    }
                }
            }
            match prev {
                Some(old) if crate::catalog::unpacked(&old).as_ref() == &built => {}
                Some(_) => {
                    if let Some(slot) = self.catalog.get_mut(&key) {
                        *slot = built;
                    } else {
                        self.catalog.add(built);
                    }
                    changed = true;
                }
                None => {
                    self.catalog.add(built);
                    changed = true;
                }
            }
        }

        // One reindex for them all: each `remove` shifts every index of the catalog.
        let stale: HashSet<String> = existing.values().filter_map(key_of).collect();
        if !stale.is_empty() {
            self.retire_clips(&stale);
            changed = true;
        }

        changed |= self.refresh_primary_extra(parent_key);
        changed |= self.mark_extras_fetched(parent_key);
        if changed {
            self.dirty = true;
        }
        changed
    }

    fn mark_extras_fetched(&mut self, parent_key: &str) -> bool {
        let already = self.catalog.get(parent_key).is_some_and(|row| {
            row.get("_extrasFetched").is_some_and(truthy) && row.get("_extrasFresh").is_none()
        });
        if already {
            return false;
        }
        if let Some(row) = self.catalog.get_mut(parent_key).and_then(Value::as_object_mut) {
            row.insert("_extrasFetched".to_string(), json!(true));
            row.shift_remove("_extrasFresh");
            self.dirty = true;
            return true;
        }
        false
    }

    /// Mark fetched titles stale on `force=1` Refresh All Metadata so existing trailers keep
    /// working while the next detail open fetches fresh past `plex_cache.db`.
    pub(super) fn invalidate_agent_extras(&mut self, parent_key: &str) -> bool {
        let marked = self
            .catalog
            .lazy_get(parent_key)
            .and_then(|row| row.get("_extrasFetched"))
            .is_some_and(|v| v.as_bool() == Some(true));
        if !marked {
            return false;
        }
        self.extras_retry_after.remove(parent_key);
        if self.catalog.get(parent_key).and_then(|row| row.get("_extrasFresh")).is_some_and(truthy) {
            return false;
        }
        if let Some(row) = self.catalog.get_mut(parent_key).and_then(Value::as_object_mut) {
            row.insert("_extrasFresh".to_string(), json!(true));
            self.dirty = true;
            return true;
        }
        false
    }

    /// Fetch Plex agent extras on demand when a movie/show lacks `_extrasFetched` or has `_extrasFresh`.
    /// Returns `None` if an off-lock `agent_answer` round was scheduled, `Some(true)` if the row
    /// changed, `Some(false)` if unchanged.
    pub(super) fn ensure_agent_extras(&mut self, key: &str) -> Option<bool> {
        let Some(plex) = self.plex.clone() else {
            return Some(false);
        };
        if self.extras_retry_after.get(key).is_some_and(|&until| until > now()) {
            return Some(false);
        }
        let Some(row) = self.catalog.get(key) else {
            return Some(false);
        };
        let fresh = row.get("_extrasFresh").is_some_and(truthy);
        if row.get("deletedAt").is_some() || (row.get("_extrasFetched").is_some_and(truthy) && !fresh) {
            return Some(false);
        }
        let Some(kind) = row.get("type").and_then(Value::as_str).filter(|k| matches!(*k, "movie" | "show")) else {
            return Some(false);
        };
        let Some(id) = row
            .get("guid")
            .and_then(Value::as_str)
            .and_then(|g| g.strip_prefix("plex://")?.strip_prefix(kind)?.strip_prefix('/'))
            .filter(|id| !id.is_empty())
            .map(str::to_string)
        else {
            return Some(false);
        };
        let language = self.row_language(row);
        let answer = self.agent_answer(format!("lazy-extras\u{1f}{key}\u{1f}{id}"), move || {
            match plex.extras(&language, &id, fresh, std::time::Duration::from_secs(5)) {
                Some(rows) => Value::Array(rows),
                None => Value::Null,
            }
        })?;
        match answer.as_array() {
            Some(rows) => {
                self.extras_retry_after.remove(key);
                let changed = self.sync_agent_extras(key, rows);
                if changed {
                    self.save_if_dirty();
                }
                Some(changed)
            }
            None => {
                self.extras_retry_after.insert(key.to_string(), now() + 600);
                Some(false)
            }
        }
    }

    /// Clips leave as any removed row leaves (`fold_versions`): one reindex for them all, and gone
    /// from play queues (a cinema trailer queued before its title's refresh), playlists and history.
    fn retire_clips(&mut self, keys: &HashSet<String>) {
        if keys.is_empty() {
            return;
        }
        self.catalog.remove_many(keys);
        self.drop_from_queues(&keys.iter().cloned().collect::<Vec<_>>());
        self.forget_rows(keys);
    }

    /// Agent clips whose title is gone (a delete, an emptied trash, a library or source removed,
    /// a show absorbed by a merge): nothing shows a clip without its title, so they are dropped
    /// at a start instead of in every path that removes a title.
    pub(super) fn drop_orphan_agent_clips(&mut self) -> bool {
        let mut orphans = Vec::new();
        self.catalog.hot().lazy().for_each(|row| {
            let Some(parent) = row.get("_parentRatingKey").map(string_value) else { return };
            if self.catalog.position(&parent).is_none() {
                orphans.extend(key_of(&row));
            }
        });
        let orphans: HashSet<String> = orphans
            .into_iter()
            .filter(|key| self.catalog.get(key).is_some_and(|row| row.get("_agentExtra").is_some()))
            .collect();
        if orphans.is_empty() {
            return false;
        }
        info!("EXTRAS dropped {} agent clip(s) whose title is gone", orphans.len());
        self.retire_clips(&orphans);
        self.dirty = true;
        true
    }

    pub(super) fn remove_clips(&mut self, parent_key: &str, agent_only: bool) -> bool {
        let keys: HashSet<String> = self
            .extras_of(parent_key)
            .into_iter()
            .filter(|clip| !agent_only || clip.get("_agentExtra").is_some())
            .filter_map(key_of)
            .collect();
        let mut changed = !keys.is_empty();
        self.retire_clips(&keys);
        if agent_only {
            let has_flags = self.catalog.get(parent_key).is_some_and(|row| {
                row.get("_extrasFetched").is_some() || row.get("_extrasFresh").is_some()
            });
            if has_flags {
                if let Some(row) = self.catalog.get_mut(parent_key).and_then(Value::as_object_mut) {
                    row.shift_remove("_extrasFetched");
                    row.shift_remove("_extrasFresh");
                    changed = true;
                }
            }
            changed |= self.refresh_primary_extra(parent_key);
        }
        if changed {
            self.dirty = true;
        }
        changed
    }

    /// Set `primaryExtraKey` to the lowest-index trailer; checks `get` first to avoid dirtying unchanged rows.
    pub(super) fn refresh_primary_extra(&mut self, parent_key: &str) -> bool {
        let trailer = self
            .extras_of(parent_key)
            .into_iter()
            .find(|row| is_trailer(row))
            .and_then(|row| row.get("key").cloned());
        if self.catalog.get(parent_key).and_then(|row| row.get("primaryExtraKey")) == trailer.as_ref() {
            return false;
        }
        let Some(row) = self.catalog.get_mut(parent_key).and_then(Value::as_object_mut) else {
            return false;
        };
        match trailer {
            Some(key) => {
                row.insert("primaryExtraKey".to_string(), key);
            }
            None => {
                row.shift_remove("primaryExtraKey");
            }
        }
        true
    }

    pub(super) fn route_iva_asset(
        &self,
        path: &str,
        query: &HashMap<String, String>,
        request: &Request,
    ) -> Response {
        if request.method != "GET" && request.method != "HEAD" {
            return Response::error(404, "rex: not found");
        }
        if let Some(session_id) = query.get("X-Plex-Session-Identifier").filter(|v| !v.is_empty()) {
            if self.terminated_sessions.contains_key(&sessions::account_session_id(self.viewer.id, session_id)) {
                return Response::error(503, "rex: session terminated");
            }
        }
        let Some(rest) = path.strip_prefix("/services/iva/assets/") else {
            return Response::error(404, "rex: not found");
        };
        let mut pieces = rest.split('/').filter(|p| !p.is_empty());
        let (Some(asset_id), Some(_file), None) = (pieces.next(), pieces.next(), pieces.next()) else {
            return Response::error(404, "rex: not found");
        };
        if !asset_id.bytes().all(|b| b.is_ascii_digit()) {
            return Response::error(404, "rex: not found");
        }
        let wanted_fmt = query.get("fmt").map(String::as_str);
        let wanted_bitrate = query.get("bitrate").map(String::as_str);
        let mut fallback: Option<&str> = None;
        let iva_guid = format!("iva://api.internetvideoarchive.com/2.0/DataService/VideoAssets({asset_id})");

        for clip in self.catalog.rows_by(crate::catalog::By::Guid, &iva_guid) {
            if clip.get("type").and_then(Value::as_str) != Some("clip") {
                continue;
            }
            let Some(parent_key) = clip.get("_parentRatingKey").map(string_value) else { continue };
            let Some(parent) = self.catalog.get(&parent_key) else { continue };
            if parent.get("deletedAt").is_some() || !self.visible(parent) {
                continue;
            }
            for media in clip.get("Media").and_then(Value::as_array).into_iter().flatten() {
                for part in media.get("Part").and_then(Value::as_array).into_iter().flatten() {
                    if part.get("_ivaAsset").and_then(Value::as_str) != Some(asset_id) {
                        continue;
                    }
                    let Some(url) = part_external_url(part) else { continue };
                    let fmt_ok = wanted_fmt.is_none_or(|f| part.get("_ivaFmt").and_then(Value::as_str) == Some(f));
                    let br_ok = wanted_bitrate.is_none_or(|b| part.get("_ivaBitrate").and_then(Value::as_str) == Some(b));
                    if fmt_ok && br_ok {
                        info!("IVA {asset_id} -> 302");
                        return redirect_to_url(url);
                    }
                    fallback.get_or_insert(url);
                }
            }
        }

        if let Some(url) = fallback {
            info!("IVA {asset_id} -> 302 (fallback)");
            return redirect_to_url(url);
        }
        Response::error(404, "rex: not found")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_runtime(suffix: &str) -> (Runtime, PathBuf) {
        let dir = std::env::temp_dir().join(format!("rex-agent-extras-{suffix}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let catalog = dir.join("catalog.json");
        let document = json!({
            "machineIdentifier": "0000000000000000000000000000000000000099",
            "friendlyName": "extras-test",
            "sections": [{"key": "1", "type": "movie", "title": "Movies", "uuid": "00000000000000000000000000000000000000aa"}],
            "items": [{
                "ratingKey": "1",
                "key": "/library/metadata/1",
                "guid": "plex://movie/5d7768352e80df001ebde4c9",
                "type": "movie",
                "title": "Big Buck Bunny",
                "librarySectionID": 1,
                "art": "/library/metadata/1/art/1700000000",
                "thumb": "/library/metadata/1/thumb/1700000000"
            }]
        });
        fs::write(&catalog, document.to_string()).unwrap();
        let runtime = Runtime::load(RuntimeOptions { catalog, state: None, ..RuntimeOptions::default() }).unwrap();
        (runtime, dir)
    }

    fn normalize_ids(mut row: Value) -> Value {
        if let Some(obj) = row.as_object_mut() {
            obj.insert("ratingKey".into(), json!("K"));
            obj.insert("key".into(), json!("/library/metadata/K"));
            obj.insert("thumb".into(), json!("/library/metadata/K/thumb/T"));
            for image in obj.get_mut("Image").and_then(Value::as_array_mut).into_iter().flatten() {
                if let Some(img) = image.as_object_mut() {
                    img.insert("url".into(), json!("/library/metadata/K/thumb/T"));
                }
            }
            for media in obj.get_mut("Media").and_then(Value::as_array_mut).into_iter().flatten() {
                if let Some(mobj) = media.as_object_mut() {
                    mobj.insert("id".into(), json!(0));
                    for part in mobj.get_mut("Part").and_then(Value::as_array_mut).into_iter().flatten() {
                        if let Some(pobj) = part.as_object_mut() {
                            pobj.insert("id".into(), json!(0));
                            for stream in pobj.get_mut("Stream").and_then(Value::as_array_mut).into_iter().flatten() {
                                if let Some(sobj) = stream.as_object_mut() {
                                    sobj.insert("id".into(), json!(0));
                                    sobj.shift_remove("canNormalizeLoudness");
                                }
                            }
                        }
                    }
                }
            }
        }
        row
    }

    #[test]
    fn clip_row_matches_measured_reference_walk_extra() {
        let refresh: Value = serde_json::from_str(include_str!("../../../tests/fixtures/refresh_s1434.json")).unwrap();
        let agent_extra = refresh["refreshes"][0]["outbound"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["path"] == "/library/metadata/5d7768352e80df001ebde4c9/extras")
            .unwrap()["response"]["MediaContainer"]["Metadata"][0]
            .clone();

        let walk = include_str!("../../../tests/fixtures/reference-walk.jsonl");
        let measured_line = walk.lines().find(|line| line.contains("\"path\": \"/library/metadata/1\"") && line.contains("iva://")).unwrap();
        let measured_entry: Value = serde_json::from_str(measured_line).unwrap();
        let measured_body: Value = serde_json::from_str(measured_entry["res_body"].as_str().unwrap()).unwrap();
        let measured_clip = measured_body["MediaContainer"]["Metadata"][0]["Extras"]["Metadata"][0].clone();
        let measured_added = measured_clip["addedAt"].as_i64().unwrap();

        let (mut runtime, dir) = test_runtime("parity");
        let parent = ParentInfo {
            guid: Some("plex://movie/5d7768352e80df001ebde4c9".into()),
            art: Some(json!("/library/metadata/1/art/1700000000")),
            title: "Big Buck Bunny".into(),
            section: json!(1),
        };
        let built = build_clip_row("5", measured_added, measured_added, 1, &parent, "1", "iva-481939", &agent_extra).unwrap();
        runtime.catalog.add(built);
        let projected = runtime.extras_block("1")["Metadata"][0].clone();

        assert_eq!(normalize_ids(projected), normalize_ids(measured_clip));
        let _ = fs::remove_dir_all(&dir);
    }

    fn recorded_film_extras() -> Vec<Value> {
        let fixture: Value = serde_json::from_str(include_str!("../../../tests/fixtures/refresh_s1434.json")).unwrap();
        fixture["refreshes"][0]["outbound"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["path"] == "/library/metadata/5d7768352e80df001ebde4c9/extras")
            .unwrap()["response"]["MediaContainer"]["Metadata"]
            .as_array()
            .unwrap()
            .clone()
    }

    #[test]
    fn reconciles_and_redirects_recorded_iva_extra() {
        let agent_extras = recorded_film_extras();

        let (mut runtime, dir) = test_runtime("reconcile");
        assert!(runtime.sync_agent_extras("1", &agent_extras));
        let clip_key = key_of(runtime.extras_of("1")[0]).unwrap();
        assert_eq!(runtime.catalog.get("1").unwrap()["primaryExtraKey"], format!("/library/metadata/{clip_key}"));

        assert!(!runtime.sync_agent_extras("1", &agent_extras));
        assert_eq!(key_of(runtime.extras_of("1")[0]).unwrap(), clip_key);

        let req = Request {
            method: "GET".to_string(),
            target: "/services/iva/assets/481939/video.mp4?fmt=4&bitrate=750".to_string(),
            version: "HTTP/1.1".to_string(),
            headers: HashMap::new(),
            body: Vec::new(),
            body_complete: true,
        };
        let query = HashMap::from([("fmt".to_string(), "4".to_string()), ("bitrate".to_string(), "750".to_string())]);
        let res = runtime.route_iva_asset("/services/iva/assets/481939/video.mp4", &query, &req);
        assert_eq!(res.status, 302);
        assert_eq!(res.content_type, "");
        let location = res.headers.iter().find(|(k, _)| k == "Location").map(|(_, v)| v.as_str());
        assert_eq!(
            location,
            Some("https://video.internetvideoarchive.net/video.mp4?customerid=112548&cmd=6&e=253370764800&fmt=4&publishedid=481939&videokbrate=750&h=b58091e35edd2ef733744ec97b8bdf80")
        );

        runtime.catalog.add(json!({
            "ratingKey": "999",
            "key": "/library/metadata/999",
            "guid": "local://999",
            "type": "clip",
            "title": "Local Featurette",
            "index": 1,
            "extraType": 10,
            "subtype": "featurette",
            "_parentRatingKey": "1",
            "_librarySectionID": 1
        }));
        assert!(runtime.remove_clips("1", true));
        let remaining = runtime.extras_of("1");
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0]["ratingKey"], "999");
        assert!(runtime.catalog.get("1").unwrap().get("primaryExtraKey").is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preserves_local_view_state_and_string_extra_type() {
        let mut agent_extras = recorded_film_extras();

        let (mut runtime, dir) = test_runtime("view-state");
        assert!(runtime.sync_agent_extras("1", &agent_extras));
        let clip_key = key_of(runtime.extras_of("1")[0]).unwrap();
        if let Some(obj) = runtime.catalog.get_mut(&clip_key).and_then(Value::as_object_mut) {
            obj.insert("viewCount".to_string(), json!(1));
            obj.insert("viewOffset".to_string(), json!(12_000));
            obj.insert("lastViewedAt".to_string(), json!(1_700_000_100));
            obj.insert("userRating".to_string(), json!(8.0));
        }

        // Identical agent response does not dirty or wipe local playback state.
        assert!(!runtime.sync_agent_extras("1", &agent_extras));
        let clip = runtime.catalog.get(&clip_key).unwrap();
        assert_eq!(clip["viewCount"], json!(1));
        assert_eq!(clip["viewOffset"], json!(12_000));
        assert_eq!(clip["lastViewedAt"], json!(1_700_000_100));
        assert_eq!(clip["userRating"], json!(8.0));

        // Updated signed IVA URL updates the clip while preserving local state.
        agent_extras[0]["Media"][0]["url"] = json!("https://video.internetvideoarchive.net/video.mp4?publishedid=481939&fmt=4&videokbrate=750&h=updated");
        assert!(runtime.sync_agent_extras("1", &agent_extras));
        let clip = runtime.catalog.get(&clip_key).unwrap();
        assert_eq!(clip["viewCount"], json!(1));
        assert_eq!(clip["viewOffset"], json!(12_000));
        assert_eq!(clip["lastViewedAt"], json!(1_700_000_100));
        assert_eq!(clip["userRating"], json!(8.0));

        // A source trailer with string-valued extraType "1" at lower index wins primaryExtraKey
        // and survives agent-only removal.
        runtime.catalog.add(json!({
            "ratingKey": "998",
            "key": "/library/metadata/998",
            "guid": "local://998",
            "type": "clip",
            "title": "Source Trailer",
            "index": 0,
            "extraType": "1",
            "subtype": "trailer",
            "_parentRatingKey": "1",
            "_librarySectionID": 1
        }));
        assert!(runtime.refresh_primary_extra("1"));
        assert_eq!(runtime.catalog.get("1").unwrap()["primaryExtraKey"], json!("/library/metadata/998"));
        assert!(runtime.remove_clips("1", true));
        assert_eq!(runtime.catalog.get("1").unwrap()["primaryExtraKey"], json!("/library/metadata/998"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_agent_url_off_ivas_host_is_never_stored_played_or_redirected_to() {
        let (mut runtime, dir) = test_runtime("iva-host");
        let mut agent_extras = recorded_film_extras();
        for url in [
            "http://video.internetvideoarchive.net/video.mp4?publishedid=481939&fmt=4",
            "https://169.254.169.254/video.mp4?publishedid=481939&fmt=4",
            "https://internetvideoarchive.net.example/video.mp4?publishedid=481939",
            "https://video.internetvideoarchive.net@10.0.0.1/video.mp4?publishedid=481939",
            "https://video.internetvideoarchive.net:8443/video.mp4?publishedid=481939",
        ] {
            agent_extras[0]["Media"][0]["url"] = json!(url);
            runtime.sync_agent_extras("1", &agent_extras);
            assert!(runtime.extras_of("1").is_empty(), "{url} made a clip");
        }
        // The one the agent answered, on IVA's host, is kept.
        assert!(runtime.sync_agent_extras("1", &recorded_film_extras()));
        assert_eq!(runtime.extras_of("1").len(), 1);
        // A Part not made from an agent answer has no url to play, whatever it carries.
        assert!(part_external_url(&json!({"_url": "https://video.internetvideoarchive.net/video.mp4"})).is_none());
        assert!(part_external_url(&json!({"_ivaAsset": "1", "_url": "https://10.0.0.1/video.mp4"})).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_split_off_version_owns_no_clip_and_fetches_its_own() {
        let (mut runtime, dir) = test_runtime("split");
        let media = |id: i64| json!({"id": id, "Part": [{"id": id, "file": format!("/mnt/rex/movies/BBB{id}/BBB.mkv")}]});
        runtime.catalog.get_mut("1").unwrap()["Media"] = json!([media(11), media(12)]);
        assert!(runtime.sync_agent_extras("1", &recorded_film_extras()));
        let trailer = runtime.catalog.get("1").unwrap()["primaryExtraKey"].clone();
        assert!(trailer.is_string());
        assert_eq!(runtime.route_split("1").status, 200);
        let new_row = runtime
            .catalog
            .find_where(|row| row.get("type").and_then(Field::as_str) == Some("movie") && key_of(row).as_deref() != Some("1"))
            .cloned()
            .expect("a split-off row");
        // Copied, it claimed the original's trailer and skipped its own fetch for good.
        assert!(new_row.get("primaryExtraKey").is_none(), "{new_row}");
        assert!(new_row.get("_extrasFetched").is_none(), "{new_row}");
        assert_eq!(runtime.catalog.get("1").unwrap()["primaryExtraKey"], trailer);
        assert_eq!(runtime.extras_of("1").len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_start_drops_agent_clips_whose_title_is_gone_and_keeps_a_sources() {
        let (mut runtime, dir) = test_runtime("orphans");
        assert!(runtime.sync_agent_extras("1", &recorded_film_extras()));
        runtime.catalog.add(json!({
            "ratingKey": "998", "key": "/library/metadata/998", "guid": "local://998", "type": "clip",
            "title": "Source Trailer", "index": 0, "extraType": 1, "_parentRatingKey": "1", "_librarySectionID": 1
        }));
        let agent_clip = key_of(runtime.extras_of("1").into_iter().find(|clip| clip.get("_agentExtra").is_some()).unwrap()).unwrap();
        // A delete's path that knows nothing of clips.
        runtime.catalog.remove("1");
        assert!(runtime.catalog.get(&agent_clip).is_some());
        // Listed nowhere until the start that drops it.
        assert!(runtime.section_clips("1").iter().all(|clip| key_of(clip).as_deref() != Some(agent_clip.as_str())));
        assert!(runtime.drop_orphan_agent_clips());
        assert!(runtime.catalog.get(&agent_clip).is_none());
        assert!(runtime.catalog.get("998").is_some());
        assert!(!runtime.drop_orphan_agent_clips());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unchanged_answer_leaves_a_stamped_clip_as_it_is() {
        let (mut runtime, dir) = test_runtime("stamped");
        assert!(runtime.sync_agent_extras("1", &recorded_film_extras()));
        let clip_key = key_of(runtime.extras_of("1")[0]).unwrap();
        // What the artwork pass writes on a clip it has drawn.
        let clip = runtime.catalog.get_mut(&clip_key).unwrap().as_object_mut().unwrap();
        clip.insert("_thumbFor".to_string(), json!("https://metadata-static.plex.tv/x.jpg"));
        clip.insert("_artFor".to_string(), json!("/library/metadata/1/art/1700000000"));
        runtime.dirty = false;
        assert!(!runtime.sync_agent_extras("1", &recorded_film_extras()));
        assert!(!runtime.dirty);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_clip_a_refresh_removes_leaves_the_play_queue_it_was_in() {
        let (mut runtime, dir) = test_runtime("queue");
        runtime.assert_claimed = true;
        assert!(runtime.sync_agent_extras("1", &recorded_film_extras()));
        let clip = key_of(runtime.extras_of("1")[0]).unwrap();
        let request = Request {
            method: "POST".to_string(),
            target: format!("/playQueues?type=video&uri=server://0000000000000000000000000000000000000099/com.plexapp.plugins.library/library/metadata/{clip}"),
            version: "HTTP/1.1".to_string(),
            headers: HashMap::from([("accept".to_string(), "application/json".to_string())]),
            body: Vec::new(),
            body_complete: true,
        };
        assert_eq!(runtime.route(&request).status, 200);
        assert!(runtime.queues.values().any(|queue| queue.items.iter().any(|item| item.rating_key == clip)));
        // The agent no longer lists it.
        assert!(runtime.sync_agent_extras("1", &[]));
        assert!(runtime.catalog.get(&clip).is_none());
        assert!(!runtime.queues.values().any(|queue| queue.items.iter().any(|item| item.rating_key == clip)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hidden_parent_blocks_shared_account_clip_conversion() {
        let agent_extras = recorded_film_extras();

        let (mut runtime, dir) = test_runtime("share-clip");
        runtime.catalog.get_mut("1").unwrap()["contentRating"] = json!("R");
        runtime.catalog.add(json!({
            "ratingKey": "2",
            "key": "/library/metadata/2",
            "guid": "plex://movie/5d7768352e80df001ebde4ca",
            "type": "movie",
            "title": "Family Film",
            "contentRating": "G",
            "librarySectionID": 1,
            "art": "/library/metadata/2/art/1700000000"
        }));
        assert!(runtime.sync_agent_extras("1", &agent_extras));
        assert!(runtime.sync_agent_extras("2", &agent_extras));
        let hidden_clip_key = key_of(runtime.extras_of("1")[0]).unwrap();
        let visible_clip_key = key_of(runtime.extras_of("2")[0]).unwrap();

        runtime.viewer = accounts::Grant {
            id: 42,
            title: "Kid".to_string(),
            thumb: String::new(),
            prefs: None,
            sections: Some(HashSet::from(["1".to_string()])),
            filter_movies: "contentRating=G".to_string(),
            filter_television: String::new(),
            allow_sync: false,
            allow_camera_upload: false,
            allow_channels: false,
            allow_tuners: false,
        };

        assert!(!runtime.visible(runtime.catalog.get(&hidden_clip_key).unwrap()));
        assert!(runtime.visible(runtime.catalog.get(&visible_clip_key).unwrap()));

        let decision_req = |clip_key: &str| Request {
            method: "GET".to_string(),
            target: format!("/video/:/transcode/universal/decision?path=/library/metadata/{clip_key}&directPlay=0"),
            version: "HTTP/1.1".to_string(),
            headers: HashMap::new(),
            body: Vec::new(),
            body_complete: true,
        };
        let refused = runtime.share_refusal(&decision_req(&hidden_clip_key), "/video/:/transcode/universal/decision");
        assert_eq!(refused.map(|r| r.status), Some(404));
        assert!(runtime.share_refusal(&decision_req(&visible_clip_key), "/video/:/transcode/universal/decision").is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
