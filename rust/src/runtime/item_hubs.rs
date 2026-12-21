//! An item's related shelves and `/hubs/metadata/{id}/{related,postplay}`, ported
//! from `server.py`'s `similar_rows`, `collection_related_hub`, `related_hubs` and
//! `item_hubs`.

use super::*;

/// Cycle 55: the Related list is capped at 200 rows.
const SIMILAR_CAP: usize = 200;
/// Measured on PMS 1.43.6: thresholds and inspected Role slots for person/network shelves.
const MOVIE_SAME_DIRECTOR_MIN: usize = 5;
const MOVIE_SAME_ACTOR_MIN: usize = 5;
const MOVIE_SAME_ACTOR_SLOTS: usize = 2;
const TV_MORE_FROM_NETWORK_MIN: usize = 2;
const TV_SAME_ACTOR_MIN: usize = 3;
const TV_SAME_ACTOR_SLOTS: usize = 6;

fn tag_names(tags: Option<&Value>, limit: Option<usize>) -> HashSet<String> {
    tags.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(limit.unwrap_or(usize::MAX))
        .filter_map(|tag| tag.get("tag").map(string_value))
        .filter(|name| !name.is_empty())
        .map(|name| name.to_lowercase())
        .collect()
}

/// PMS 1.43.6 percent-encodes punctuation including `.` and `+` in `tv.morefromnetwork` keys.
fn encode_studio_param(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn title_text<'a>(row: &'a RowRef<'_>) -> std::borrow::Cow<'a, str> {
    let field = row
        .get("titleSort")
        .filter(|value| truthy(value))
        .or_else(|| row.get("title"));
    match field {
        Some(Field::Str(text)) => std::borrow::Cow::Borrowed(text),
        Some(other) => std::borrow::Cow::Owned(string_value(other)),
        None => std::borrow::Cow::Borrowed(""),
    }
}

fn cmp_title_sort(left: &RowRef<'_>, right: &RowRef<'_>) -> std::cmp::Ordering {
    let (a, b) = (title_text(left), title_text(right));
    if a.is_ascii() && b.is_ascii() {
        a.bytes()
            .map(|byte| byte.to_ascii_lowercase())
            .cmp(b.bytes().map(|byte| byte.to_ascii_lowercase()))
    } else {
        a.to_lowercase().cmp(&b.to_lowercase())
    }
}

/// Non-negative shelf limit from `count=`, or `None` when negative (full sort needed).
fn shelf_limit(count: Option<&String>) -> Option<usize> {
    let Some(raw) = count.filter(|value| super::resume::int_param(value, Some(32))) else {
        return Some(super::resume::SHELF_COUNT as usize);
    };
    let parsed = raw
        .trim_start_matches('+')
        .parse::<i64>()
        .unwrap_or(super::resume::SHELF_COUNT);
    (parsed >= 0).then_some(parsed as usize)
}

/// Put the first `limit` rows in ascending `titleSort` order without sorting the tail,
/// preserving input order on equal titles (catalog order for section walks, member order
/// for collections).
fn sort_top_by_title(rows: &mut Vec<RowRef<'_>>, count: Option<&String>) {
    match shelf_limit(count) {
        Some(0) => {}
        Some(limit) if rows.len() > limit => {
            let mut indexed = std::mem::take(rows)
                .into_iter()
                .enumerate()
                .collect::<Vec<_>>();
            let cmp = |(li, lr): &(usize, RowRef<'_>), (ri, rr): &(usize, RowRef<'_>)| {
                cmp_title_sort(lr, rr).then_with(|| li.cmp(ri))
            };
            indexed.select_nth_unstable_by(limit, cmp);
            indexed[..limit].sort_by(cmp);
            *rows = indexed.into_iter().map(|(_, row)| row).collect();
        }
        _ => rows.sort_by(cmp_title_sort),
    }
}

fn tag_entry_id(tag: &Value, field: &str, name: &str) -> String {
    tag.get("id")
        .map(string_value)
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| tag_id(field, name).to_string())
}

impl Runtime {
    /// Rows a client should offer as "Related".  Cycle 55 REFUTED "the reference
    /// fills this from its metadata agent": the binary counts the item's FIRST THREE
    /// genres and FIRST FOUR roles against each candidate's tags, a candidate needs AT
    /// LEAST TWO in common, and the list is shared-count descending then release date
    /// descending, capped at 200 -- which reproduces the 1.42.2 reference's movie 19770
    /// exactly.
    pub(super) fn similar_rows(&self, row: &Value) -> Vec<Value> {
        self.similar_rows_refs(row, SIMILAR_CAP)
            .into_iter()
            .map(|row| row.body().clone())
            .collect()
    }

    /// Borrowed `RowRef` form of [`Self::similar_rows`], capped at `cap` so `related_hubs`
    /// neither clones 200 rows nor sorts the tail past the shelf page.
    fn similar_rows_refs(&self, row: &Value, cap: usize) -> Vec<RowRef<'_>> {
        let genres = tag_names(row.get("Genre"), Some(3));
        let roles = tag_names(row.get("Role"), Some(4));
        if genres.is_empty() && roles.is_empty() || cap == 0 {
            return Vec::new();
        }
        let key = key_of(row).unwrap_or_default();
        let section = string_value(row.get("librarySectionID").unwrap_or(&Value::Null));
        // Top-level rows only (`section_items`), so seasons and episodes have no Related shelf.
        let candidates = self.section_row_refs(&section);
        let hot = self.catalog.hot();
        let (entries, _) = hot.corpus();
        let wanted = |names: &HashSet<String>| names.iter().filter_map(|name| hot.lower_tag(name)).collect::<HashSet<u32>>();
        let (genre_ids, role_ids) = (wanted(&genres), wanted(&roles));
        let shared = |ids: &HashSet<u32>, held: &[u32]| if ids.is_empty() { 0 } else { held.iter().filter(|id| ids.contains(id)).count() };
        let mut scored = candidates
            .iter()
            .filter(|other| {
                other.get("type") == row.get("type").map(Field::from) && key_of(other).unwrap_or_default() != key
            })
            .filter_map(|other| {
                let related = entries.get(other.hot.position).and_then(|entry| entry.related.as_deref())?;
                let shared = shared(&genre_ids, &related[0]) + shared(&role_ids, &related[1]);
                (shared >= 2).then(|| {
                    let released = other
                        .get("originallyAvailableAt")
                        .map(string_value)
                        .unwrap_or_default();
                    (shared, released, *other)
                })
            })
            .collect::<Vec<_>>();
        let cmp = |left: &(usize, String, RowRef<'_>), right: &(usize, String, RowRef<'_>)| {
            right
                .0
                .cmp(&left.0)
                .then_with(|| left.1.is_empty().cmp(&right.1.is_empty()))
                .then_with(|| right.1.cmp(&left.1))
                .then_with(|| left.2.hot.position.cmp(&right.2.hot.position))
        };
        let cap = cap.min(SIMILAR_CAP);
        if scored.len() > cap {
            scored.select_nth_unstable_by(cap, cmp);
            scored.truncate(cap);
        }
        scored.sort_by(cmp);
        scored.into_iter().map(|(_, _, row)| row).collect()
    }

    /// Cycle 57 + PMS 1.43.6: `collection.related.{section}.{type}` shelves for plain
    /// collections in the item's own section (>= 2 members) and matching tags in other
    /// sections (`Movies in ...` / `TV Shows in ...`), ordered by section id. Replaces
    /// `movie.similar`/`tv.similar` only. Deliberate deviation from PMS: emits every
    /// collection in creation order (max 10), not only the earliest (findings).
    fn collection_related_hubs(
        &self,
        row: &Value,
        query: &HashMap<String, String>,
    ) -> Vec<Value> {
        let Some(key) = key_of(row) else {
            return Vec::new();
        };
        let row_section = string_value(row.get("librarySectionID").unwrap_or(&Value::Null));
        let mut own_collections = self
            .collections
            .values()
            .filter(|collection| {
                !collection.smart
                    && collection.items.contains(&key)
                    && self.section(&collection.section).is_some()
            })
            .collect::<Vec<_>>();
        if own_collections.is_empty() {
            return Vec::new();
        }
        own_collections.sort_by_key(|collection| collection.id.parse::<i64>().unwrap_or(i64::MAX));
        let mut hubs = Vec::new();
        let mut seen_ids = HashSet::new();
        let mut per_section: HashMap<&str, usize> = HashMap::new();
        for own in own_collections {
            let own_tag = own.tag_name();
            let mut matched = self
                .collections
                .values()
                .filter(|candidate| {
                    !candidate.smart
                        && self.section(&candidate.section).is_some()
                        && self.section_granted(&candidate.section)
                        && candidate.tag_name().eq_ignore_ascii_case(&own_tag)
                        && (candidate.id == own.id || candidate.section != row_section)
                })
                .collect::<Vec<_>>();
            matched.sort_by_key(|candidate| {
                (
                    candidate.section.parse::<i64>().unwrap_or(i64::MAX),
                    candidate.id.parse::<i64>().unwrap_or(i64::MAX),
                )
            });
            for collection in matched {
                if !seen_ids.insert(collection.id.as_str()) {
                    continue;
                }
                let min_members = if collection.section == row_section { 2 } else { 1 };
                if collection.items.len() < min_members {
                    continue;
                }
                let mut rows = collection
                    .items
                    .iter()
                    .filter_map(|member| self.catalog.lazy_get(member))
                    .filter(|member| self.visible(member))
                    .collect::<Vec<_>>();
                if rows.len() < min_members {
                    continue;
                }
                let sort_param = match collections::collection_order(&collection.prefs) {
                    collections::CollectionOrder::Custom => "taggingIndex:nullsLast,titleSort",
                    collections::CollectionOrder::Alphabetical => {
                        sort_top_by_title(&mut rows, query.get("count"));
                        "titleSort"
                    }
                    collections::CollectionOrder::Release => {
                        // Release date, then year with nulls last (3, 1, 4 for 2006, 2008, 2010).
                        rows.sort_by_cached_key(|row| {
                            let released = row
                                .get("originallyAvailableAt")
                                .map(string_value)
                                .unwrap_or_default();
                            let year = row.get("year").and_then(Field::as_i64);
                            (
                                !released.is_empty(),
                                released,
                                year.is_none(),
                                year.unwrap_or(0),
                                title_text(row).to_lowercase(),
                            )
                        });
                        "originallyAvailableAt,year:nullsLast"
                    }
                };
                let kind = if collection.subtype.is_empty() {
                    "movie"
                } else {
                    collection.subtype.as_str()
                };
                let type_number: usize = match kind {
                    "show" => 2,
                    "season" => 3,
                    "episode" => 4,
                    _ => 1,
                };
                let tag = self.collection_tag_id(collection);
                let section = collection.section.as_str();
                let emitted = per_section.entry(section).or_insert(0);
                let suffix = type_number + *emitted;
                *emitted += 1;
                let (title_template, title) = if section == row_section {
                    ("%s Collection", format!("{} Collection", collection.title))
                } else if kind == "show" {
                    (
                        "TV Shows in %s Collection",
                        format!("TV Shows in {} Collection", collection.title),
                    )
                } else {
                    (
                        "Movies in %s Collection",
                        format!("Movies in {} Collection", collection.title),
                    )
                };
                let mut built = self.hub(
                    &format!("collection.related.{section}.{suffix}"),
                    &title,
                    &rows,
                    query.get("count"),
                    kind,
                    false,
                    vec![
                        (
                            "key",
                            json!(format!(
                                "/library/sections/{section}/all?type={type_number}&tagId={tag}&sort={sort_param}"
                            )),
                        ),
                        ("context", json!("hub.collection.related")),
                        ("style", json!("shelf")),
                        ("_titleTemplate", json!(title_template)),
                    ],
                );
                set_hub_key(&mut built);
                hubs.push(Value::Object(built));
                if hubs.len() == 10 {
                    return hubs;
                }
            }
        }
        hubs
    }

    /// Measured on PMS 1.43.6: director/network/actor shelves that follow collection/similar
    /// on `/related` and `includeRelated=1` (never `postplay`), excluding the item itself.
    fn person_and_network_hubs(
        &self,
        row: &Value,
        query: &HashMap<String, String>,
    ) -> Vec<Value> {
        let kind = match row.get("type").and_then(Value::as_str) {
            Some("movie") => "movie",
            Some("show") => "show",
            _ => return Vec::new(),
        };
        let Some(key) = key_of(row) else {
            return Vec::new();
        };
        let section = string_value(row.get("librarySectionID").unwrap_or(&Value::Null));
        if section.is_empty() {
            return Vec::new();
        }
        // PMS inspects Director[0] only (co-directed films never fall back to Director[1]).
        let director_target = (kind == "movie").then(|| {
            row.get("Director")
                .and_then(Value::as_array)
                .and_then(|list| list.first())
                .and_then(|tag| {
                    let name = tag.get("tag").map(string_value).filter(|n| !n.is_empty())?;
                    Some((tag_entry_id(tag, "Director", &name), name))
                })
        }).flatten();
        let studio_target = (kind == "show").then(|| {
            row.get("studio")
                .map(string_value)
                .filter(|studio| !studio.is_empty())
        }).flatten();
        let actor_slots = if kind == "movie" {
            MOVIE_SAME_ACTOR_SLOTS
        } else {
            TV_SAME_ACTOR_SLOTS
        };
        let actor_targets = row
            .get("Role")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .enumerate()
            .take(actor_slots)
            .filter_map(|(index, tag)| {
                let name = tag.get("tag").map(string_value).filter(|n| !n.is_empty())?;
                Some((index, tag_entry_id(tag, "Role", &name), name))
            })
            .collect::<Vec<_>>();
        if director_target.is_none() && studio_target.is_none() && actor_targets.is_empty() {
            return Vec::new();
        }

        let hot = self.catalog.hot();
        let (entries, names) = hot.corpus();
        let director_id = director_target
            .as_ref()
            .and_then(|(_, name)| hot.raw_tag(name));
        let actor_ids = actor_targets
            .iter()
            .map(|(_, _, name)| hot.raw_tag(name))
            .collect::<Vec<_>>();

        let mut director_rows = Vec::new();
        let mut studio_rows = Vec::new();
        let mut actor_rows: Vec<Vec<RowRef<'_>>> = vec![Vec::new(); actor_targets.len()];
        for candidate in self.section_row_refs(&section) {
            if candidate.get("type").and_then(Field::as_str) != Some(kind)
                || key_of(&candidate).as_deref() == Some(key.as_str())
            {
                continue;
            }
            if let Some(studio) = &studio_target {
                if candidate.get("studio").and_then(Field::as_str) == Some(studio.as_str()) {
                    studio_rows.push(candidate);
                }
            }
            let Some(entry) = entries.get(candidate.hot.position) else {
                continue;
            };
            if let Some(target) = director_id {
                if names.tags(entry, 1).iter().any(|(_, id)| *id == target) {
                    director_rows.push(candidate);
                }
            }
            if !actor_ids.is_empty() {
                let roles = names.tags(entry, 0);
                for (slot, target) in actor_ids.iter().enumerate() {
                    if let Some(target) = *target {
                        if roles.iter().any(|(_, id)| *id == target) {
                            actor_rows[slot].push(candidate);
                        }
                    }
                }
            }
        }

        let count = query.get("count");
        let mut hubs = Vec::new();
        let mut push_shelf = |identifier: &str,
                              title: &str,
                              mut rows: Vec<RowRef<'_>>,
                              min: usize,
                              key_url: String,
                              context: &str| {
            if rows.len() < min {
                return;
            }
            sort_top_by_title(&mut rows, count);
            let mut built = self.hub(
                identifier,
                title,
                &rows,
                count,
                kind,
                false,
                vec![
                    ("key", json!(key_url)),
                    ("context", json!(context)),
                    ("style", json!("shelf")),
                ],
            );
            set_hub_key(&mut built);
            hubs.push(Value::Object(built));
        };

        if let Some((id, name)) = director_target {
            push_shelf(
                "movie.same.director",
                &format!("More by {name}"),
                director_rows,
                MOVIE_SAME_DIRECTOR_MIN,
                format!("/library/sections/{section}/all?director={id}&id!={key}"),
                "hub.movie.same.director",
            );
        }
        if let Some(studio) = studio_target {
            push_shelf(
                "tv.morefromnetwork",
                &format!("More from {studio}"),
                studio_rows,
                TV_MORE_FROM_NETWORK_MIN,
                format!(
                    "/library/sections/{section}/all?type=2&studio={}&id!={key}",
                    encode_studio_param(&studio)
                ),
                "hub.tv.morefromnetwork",
            );
        }
        let (prefix, actor_min) = if kind == "movie" {
            ("movie", MOVIE_SAME_ACTOR_MIN)
        } else {
            ("tv", TV_SAME_ACTOR_MIN)
        };
        for ((index, id, name), rows) in actor_targets.into_iter().zip(actor_rows) {
            push_shelf(
                &format!("{prefix}.same.actor.{index}"),
                &format!("More with {name}"),
                rows,
                actor_min,
                format!("/library/sections/{section}/all?actor={id}&id!={key}"),
                &format!("hub.{prefix}.same.actor"),
            );
        }
        hubs
    }

    /// An item's related shelves: collection shelves when present else FULL-row
    /// `movie.similar`/`tv.similar`, followed by person/network shelves when `collections`
    /// is true (`/related` and `includeRelated=1`, never `postplay`).
    pub(super) fn related_hubs(
        &self,
        row: &Value,
        query: &HashMap<String, String>,
        collections: bool,
    ) -> Vec<Value> {
        if let Some(hubs) = self.music_related(row) {
            return hubs;
        }
        let mut hubs = if collections {
            self.collection_related_hubs(row, query)
        } else {
            Vec::new()
        };
        if hubs.is_empty() {
            // Keep one row past the page so `hub()` still sets `more: true` accurately.
            let cap = shelf_limit(query.get("count"))
                .map(|limit| limit.saturating_add(1))
                .unwrap_or(SIMILAR_CAP);
            let rows = self.similar_rows_refs(row, cap);
            if !rows.is_empty() {
                let kind = match row.get("type").and_then(Value::as_str) {
                    Some("show") => "show",
                    _ => "movie",
                };
                let key = key_of(row).unwrap_or_default();
                let identifier = if kind == "show" {
                    "tv.similar"
                } else {
                    "movie.similar"
                };
                let mut built = self.hub(
                    identifier,
                    if kind == "show" {
                        "Related Shows"
                    } else {
                        "Related Movies"
                    },
                    &rows,
                    query.get("count"),
                    kind,
                    true,
                    vec![
                        ("key", json!(format!("/library/metadata/{key}/similar"))),
                        ("context", json!(format!("hub.{identifier}"))),
                        ("style", json!("shelf")),
                    ],
                );
                set_hub_key(&mut built);
                hubs.push(Value::Object(built));
            }
        }
        if collections {
            hubs.extend(self.person_and_network_hubs(row, query));
        }
        hubs
    }

    /// `/hubs/metadata/{id}/{related,postplay}` -- the preplay page's shelves.
    pub(super) fn route_item_hubs(
        &self,
        rating_key: &str,
        leaf: &str,
        query: &HashMap<String, String>,
    ) -> Response {
        if leaf != "related" && leaf != "postplay" {
            return Response::error(404, "rex: not found");
        }
        let row = if !rating_key.is_empty() && rating_key.bytes().all(|b| b.is_ascii_digit()) {
            let trimmed = rating_key.trim_start_matches('0');
            self.catalog
                .get(if trimmed.is_empty() { "0" } else { trimmed })
        } else {
            None
        };
        let Some(row) = row else {
            // Cycle 36, measured on plexlab and the 1.42.2 reference: the `related` leaf
            // never resolves the row -- an unknown id is an empty hub container -- where
            // `postplay` on the same id is a 404.
            if leaf == "related" {
                return Response::json(200, self.hub_container(Map::new()));
            }
            return Response::error(404, "rex: no such item");
        };
        let mut hubs = self.related_hubs(row, query, leaf == "related");
        if leaf == "related" {
            for hub in hubs.iter_mut() {
                if let Some(rows) = hub.get_mut("Metadata").and_then(Value::as_array_mut) {
                    self.expand_full_rows(rows, query);
                }
            }
        }
        if leaf == "postplay" {
            // Cycle 70, measured on plexscratch42 and plexscratch: an EPISODE's
            // post-play carries a `tv.upnext` hub holding its show's On Deck row
            // whenever that row comes from view state and is not the episode itself.
            if row.get("type").and_then(Value::as_str) == Some("episode") {
                let show = row.get("grandparentRatingKey").map(string_value);
                let pick = self.continue_watching(false).into_iter().find(|candidate| {
                    candidate.get("type").and_then(Value::as_str) == Some("episode")
                        && candidate.get("grandparentRatingKey").map(string_value) == show
                });
                if let Some(pick) = pick.filter(|pick| key_of(pick) != key_of(row)) {
                    let pick_key = key_of(&pick).unwrap_or_default();
                    hubs.insert(
                        0,
                        json!({
                            "hubKey": format!("/library/metadata/{pick_key}"),
                            "upNext": true,
                            "title": "Up Next",
                            "type": "episode",
                            "hubIdentifier": "tv.upnext",
                            "context": "hub.tv.upnext",
                            "size": 1,
                            "more": false,
                            "Metadata": [self.detail_row(&pick)],
                        }),
                    );
                }
            }
            // Cycle 14: postplay's container says `allowSync` FALSE.
            return Response::json(
                200,
                self.hub_container(Map::from_iter([
                    ("Hub".to_string(), Value::Array(hubs)),
                    ("allowSync".to_string(), json!(false)),
                ])),
            );
        }
        let section_key = string_value(row.get("librarySectionID").unwrap_or(&Value::Null));
        let section = self.section(&section_key);
        let mut fields = Map::from_iter([("Hub".to_string(), Value::Array(hubs))]);
        for (name, value) in [
            ("librarySectionID", row.get("librarySectionID").cloned()),
            (
                "librarySectionTitle",
                section.and_then(|s| s.get("title")).cloned(),
            ),
            (
                "librarySectionUUID",
                section.and_then(|s| s.get("uuid")).cloned(),
            ),
        ] {
            if let Some(value) = value.filter(|value| !value.is_null()) {
                fields.insert(name.to_string(), value);
            }
        }
        Response::json(200, self.hub_container(fields))
    }

    /// The inline `includeRelated` block: the item's related hubs as `{"Hub": [...]}`,
    /// an empty OBJECT for an item with none.  Cycle 15: it caps at FIVE rows per hub
    /// and says `more`; `includeRelatedCount=N` sets that cap and (cycle 22) `=0`
    /// EMPTIES the hub.
    pub(super) fn related_block(&self, row: &Value, query: &HashMap<String, String>) -> Value {
        let cap = query
            .get("includeRelatedCount")
            .filter(|value| !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(5);
        let mut hub_query = query.clone();
        hub_query.insert("count".to_string(), cap.to_string());
        let trimmed = self
            .related_hubs(row, &hub_query, true)
            .into_iter()
            .map(|mut hub| {
                let mut more = hub.get("more").and_then(Value::as_bool) == Some(true);
                let len = if let Some(rows) = hub.get_mut("Metadata").and_then(Value::as_array_mut) {
                    if rows.len() > cap {
                        rows.truncate(cap);
                        more = true;
                    }
                    rows.len()
                } else {
                    0
                };
                hub["size"] = json!(len);
                hub["more"] = json!(more);
                hub
            })
            .collect::<Vec<_>>();
        if trimmed.is_empty() {
            json!({})
        } else {
            json!({"Hub": trimmed})
        }
    }

    /// Cycle 55, measured on the 1.42.2 reference and plexlab: the `include*` blocks
    /// reach the FULL rows of every hub and related list -- `/similar?includeExtras=1`
    /// carries `Extras` on each row and `/related?includeRelated=1` a `Related` block
    /// inside its hub.  The options are handed on one at a time, so a nested Related
    /// block is not expanded again (the oracle's `expand_full_rows`).
    pub(super) fn expand_full_rows(&self, rows: &mut [Value], query: &HashMap<String, String>) {
        // The oracle's `_include_int`: an optional `+`, digits, and the value ONE --
        // plexlab draws no block for `-1` or `2` (cycle 83), only for `1`, `01`, `+1`.
        let include_int = |name: &str| {
            query.get(name).is_some_and(|value| {
                let digits = value.strip_prefix('+').unwrap_or(value);
                !digits.is_empty()
                    && digits.bytes().all(|byte| byte.is_ascii_digit())
                    && digits.trim_start_matches('0') == "1"
            })
        };
        let related = include_int("includeRelated");
        let children = include_int("includeChildren");
        let mut blocks = HashMap::new();
        if include_int("includeExtras") {
            blocks.insert("includeExtras".to_string(), "1".to_string());
        }
        if include_int("includeOnDeck") {
            blocks.insert("includeOnDeck".to_string(), "1".to_string());
        }
        if query.get("includePreferences").map(String::as_str) == Some("1") {
            blocks.insert("includePreferences".to_string(), "1".to_string());
        }
        if !(related || children || !blocks.is_empty()) {
            return;
        }
        let mut related_query = HashMap::new();
        if let Some(count) = query.get("includeRelatedCount") {
            related_query.insert("includeRelatedCount".to_string(), count.clone());
        }
        for projected in rows.iter_mut() {
            let Some(key) = key_of(projected) else {
                continue;
            };
            let Some(stored) = self.catalog.get(&key).cloned() else {
                continue;
            };
            if !blocks.is_empty() {
                // `apply_detail_blocks` is the DETAIL read's, which also fills a show's
                // absent `index`/`duration`/`originallyAvailableAt`/`Guid`; a projected
                // row takes only the blocks (cycle 83: the Common row gained a
                // `duration` the oracle's `expand_full_rows` never adds).
                let before = projected
                    .as_object()
                    .map(|object| object.keys().cloned().collect::<HashSet<_>>())
                    .unwrap_or_default();
                self.apply_detail_blocks(&stored, projected, &blocks);
                if let Some(object) = projected.as_object_mut() {
                    object.retain(|name, _| {
                        before.contains(name)
                            || matches!(name.as_str(), "Extras" | "OnDeck" | "Preferences")
                    });
                }
            }
            if children {
                let inlined = self
                    .children(&key)
                    .iter()
                    .map(|child| {
                        let mut shown = self.detail_row(child);
                        if let Some(object) = shown.as_object_mut() {
                            object.retain(|name, _| !name.starts_with("librarySection"));
                        }
                        shown
                    })
                    .collect::<Vec<_>>();
                if !inlined.is_empty() {
                    projected["Children"] = json!({"size": inlined.len(), "Metadata": inlined});
                }
            }
            if related {
                projected["Related"] = self.related_block(&stored, &related_query);
            }
        }
    }
}
