//! Merge, split and match, ported from `library.py`'s `merge`/`split`/`apply_match`
//! and `server.py`'s `item_action`.

use super::*;

fn key_base(kind: &str) -> i64 {
    match kind {
        "show" => 20000,
        "season" => 30000,
        _ => 1000,
    }
}

fn unplayed(views: &Map<String, Value>) -> bool {
    ["lastViewedAt", "viewCount", "viewOffset"].iter().all(|name| views.get(*name).is_none())
}

/// One account's `rows` (key and view fields) merged into `survivor`'s `views`, and its Continue
/// Watching hide: the last viewing's row was hidden or not, and an unplayed episode, offered next, can
/// have been hidden too, which no play since undoes.
fn merge_account(views: &mut Map<String, Value>, rows: Vec<(&String, Map<String, Value>)>, hidden: &mut HashSet<String>, survivor: &String) {
    let mut last = hidden.remove(survivor);
    let mut next = last && unplayed(views);
    for (key, theirs) in rows {
        let was = hidden.remove(key);
        next |= was && unplayed(&theirs);
        if merge_views(views, &theirs) {
            last = was;
        }
    }
    if last || next {
        hidden.insert(survivor.clone());
    }
}

/// One account's view fields of two rows that are one title, `theirs` into `own`. The resume point
/// is the later viewing's, its absence included: a title finished since has none. The highest count,
/// not the sum: rows of one guid each hold the same plays, and two parts watched are one viewing. The
/// rating is the later one. Answers whether the last viewing is now `theirs`.
fn merge_views(own: &mut Map<String, Value>, theirs: &Map<String, Value>) -> bool {
    let number = |views: &Map<String, Value>, name: &str| views.get(name).and_then(Value::as_i64).unwrap_or(0);
    // An imported resume point can have no time.
    let later = number(theirs, "lastViewedAt") > number(own, "lastViewedAt") || (unplayed(own) && !unplayed(theirs));
    if later {
        match theirs.get("viewOffset") {
            Some(offset) => own.insert("viewOffset".to_string(), offset.clone()),
            None => own.shift_remove("viewOffset"),
        };
    }
    // A rating taken back leaves `lastRatedAt` without one: later, it stands too.
    let unrated = own.get("userRating").is_none() && own.get("lastRatedAt").is_none();
    if unrated || number(theirs, "lastRatedAt") > number(own, "lastRatedAt") {
        for name in ["userRating", "lastRatedAt"] {
            match theirs.get(name) {
                Some(value) => own.insert(name.to_string(), value.clone()),
                None => own.shift_remove(name),
            };
        }
    }
    for name in ["viewCount", "lastViewedAt", "lastSkippedAt", "_viewUpdatedAt"] {
        if number(theirs, name) > number(own, name) {
            own.insert(name.to_string(), theirs[name].clone());
        }
    }
    later
}

impl Runtime {
    /// A split's new row takes a key NEVER used before (measured: 67 after 57), not
    /// the one a merge just freed: the highest used or retired key in the type's
    /// range, plus one.
    fn next_row_key(&self, kind: &str) -> i64 {
        let base = key_base(kind);
        let in_range = |key: i64| (base..base + 10000).contains(&key);
        self.catalog
            .hot()
            .lazy()
            .filter_map(|row| key_of(&row).and_then(|key| key.parse::<i64>().ok()))
            .chain(self.retired_keys.iter().copied())
            .filter(|key| in_range(*key))
            .max()
            .map_or(base + 1, |key| key + 1)
    }

    /// Remove a row and everything beneath it, retiring every key.
    pub(super) fn retire_row(&mut self, key: &str) {
        let children = self
            .children(key)
            .iter()
            .filter_map(key_of)
            .collect::<Vec<_>>();
        for child in children {
            self.retire_row(&child);
        }
        self.remove_clips(key, false);
        self.catalog.remove(key);
        self.forget_row(key);
    }

    /// What retiring a row leaves behind besides the row itself: its key retired, and its
    /// playlist entries and collection memberships gone.
    pub(super) fn forget_row(&mut self, key: &str) {
        self.forget_keys(&HashSet::from([key.to_string()]));
    }

    /// `forget_row` and `forget_history` for every key at once, one pass over each table: a
    /// library delete retires thousands of rows.
    pub(super) fn forget_rows(&mut self, keys: &HashSet<String>) {
        self.forget_keys(keys);
        for entry in self.history.iter_mut() {
            if entry.get("ratingKey").map(string_value).is_some_and(|key| keys.contains(&key)) {
                if let Some(object) = entry.as_object_mut() {
                    object.shift_remove("ratingKey");
                    object.shift_remove("key");
                }
            }
        }
    }

    fn forget_keys(&mut self, keys: &HashSet<String>) {
        for key in keys {
            if let Ok(number) = key.parse::<i64>() {
                self.retired_keys.push(number);
            }
            self.deleted.insert(key);
        }
        // Cycle 87, plexscratch (1.43.4, `tests/fixtures/merge_playlist_s43.json`): the
        // absorbed row's playlist ENTRY goes with it -- its playlistItemID is a 404 to a
        // DELETE and a move, and a `move?after=` it goes to the front like any unknown
        // `after`. We hid the entry at render and kept its slot addressable.
        for playlist in self.playlists.values_mut().chain(self.hidden_playlists.values_mut()) {
            let kept = playlist.items.iter().map(|item| !keys.contains(item)).collect::<Vec<_>>();
            let mut index = 0;
            playlist.items.retain(|_| {
                index += 1;
                kept[index - 1]
            });
            let mut index = 0;
            playlist.item_ids.retain(|_| {
                index += 1;
                kept.get(index - 1).copied().unwrap_or(true)
            });
        }
        for collection in self.collections.values_mut() {
            collection.items.retain(|item| !keys.contains(item));
        }
    }

    /// The playlist entries and collection memberships of rows a source's push merged into others
    /// (`folded`: absorbed key to survivor; an episode or film made a version of another, a show
    /// whose last episode moved to another show), handed to the survivor before they are
    /// retired. Nobody asked for that merge: a source's corrected placement showed two rows to be
    /// one title, so a person's list keeps the title, where a merge a person makes drops the entry
    /// as a real PMS does (`forget_keys`). A rex user's two-part My Name Is Earl S3E6 was two rows,
    /// and its correction would have taken the second out of every list (2027-01-01).
    ///
    /// An entry keeps its place and its `playlistItemID`, which a client may hold; a list holding
    /// the survivor already keeps that one entry. A collection is one library's, and one Plex's agent
    /// made holds what the agent files there (`group_auto_collections` adds that itself): a film
    /// wrongly placed as The Matrix does not bring its collection to the film it really is. What a
    /// source named (`_feedPlaylists`, `_feedCollections`, `_curation`) goes along, so it can still
    /// take the title out again, but never a member a person put there.
    pub(super) fn carry_lists(&mut self, folded: &HashMap<String, String>) {
        // Each list's members after the fold, with the places in the old list they come from. `first`:
        // of two that are one now the earlier stays, whichever it was.
        let carried = |items: &[String], first: bool, stays: &dyn Fn(&str) -> bool| -> Option<Vec<(usize, String)>> {
            if !items.iter().any(|item| folded.contains_key(item)) {
                return None;
            }
            let mut held: HashSet<&String> = items.iter().filter(|item| !first && !folded.contains_key(*item)).collect();
            Some(
                items
                    .iter()
                    .enumerate()
                    .filter_map(|(at, item)| match folded.get(item) {
                        Some(survivor) => (stays(survivor) && held.insert(survivor)).then(|| (at, survivor.clone())),
                        None => (!first || held.insert(item)).then(|| (at, item.clone())),
                    })
                    .collect(),
            )
        };
        // The source playlists a survivor was in already: (survivor, source, the title it gave).
        let mut listed: HashSet<(String, String, String)> = HashSet::new();
        // What each row's sources named, read before the lists change.
        let mut named: HashMap<&String, playlists::FeedPlaylists> = folded.iter().flat_map(|(key, survivor)| [key, survivor])
            .filter_map(|key| Some((key, self.feed_playlist_records(self.catalog.get(key)?)))).collect();
        let survivors: HashSet<&String> = folded.values().collect();
        for playlist in self.playlists.values_mut().chain(self.hidden_playlists.values_mut()) {
            // A source's is in the order of its positions, where the title is at the first it has now.
            let sourced = self.edits.get(&playlist.id).filter(|columns| columns.contains_key("_feedTitle"));
            if let Some(columns) = sourced {
                let of = |name: &str| columns.get(name).map(string_value).unwrap_or_default();
                let (source, title) = (of("_feedSource"), of("_feedTitle"));
                listed.extend(playlist.items.iter().filter(|item| survivors.contains(item)).map(|item| (item.clone(), source.clone(), title.clone())));
            }
            if let Some(kept) = carried(&playlist.items, sourced.is_some(), &|_| true) {
                playlist.item_ids = kept.iter().filter_map(|(at, _)| playlist.item_ids.get(*at).copied()).collect();
                playlist.items = kept.into_iter().map(|(_, item)| item).collect();
            }
        }
        let mut tags = Vec::new();
        for collection in self.collections.values_mut().filter(|collection| !collection.smart) {
            let agents = collection.extra.get("guid").and_then(Value::as_str).is_some_and(|guid| guid.starts_with("plex://"));
            let stays = |survivor: &str| {
                !agents && self.catalog.get(survivor).and_then(|row| row.get("librarySectionID")).map(string_value).as_deref() == Some(collection.section.as_str())
            };
            let Some(kept) = carried(&collection.items, false, &stays) else { continue };
            let name = collection.tag_name();
            tags.extend(kept.iter().filter(|(at, _)| folded.contains_key(&collection.items[*at])).map(|(_, survivor)| (survivor.clone(), name.clone())));
            collection.items = kept.into_iter().map(|(_, item)| item).collect();
            collection.extra.shift_remove("_frozenCounts");
        }
        let tagged = |row: &Value| -> HashSet<String> {
            row.get("Collection").and_then(Value::as_array).into_iter().flatten()
                .filter_map(|tag| tag.get("tag").map(string_value)).map(|tag| tag.to_lowercase()).collect()
        };
        // The collections each survivor was in before: a person's, unless its own record says not.
        let before: HashMap<String, HashSet<String>> =
            folded.values().filter_map(|survivor| Some((survivor.clone(), tagged(self.catalog.get(survivor)?)))).collect();
        for (survivor, name) in tags {
            self.tag_collection_member(&survivor, &name);
        }
        let mut pairs: Vec<(&String, &String)> = folded.iter().collect();
        pairs.sort();
        for (key, survivor) in pairs {
            let (Some(old), Some(new)) = (self.catalog.get(key), self.catalog.get(survivor)) else { continue };
            if ["_feedPlaylists", "_feedCollections", "_curation"].iter().all(|field| old.get(*field).is_none() && new.get(*field).is_none()) {
                continue;
            }
            let (old, mut row) = (old.clone(), new.clone());
            let Some(object) = row.as_object_mut() else { continue };
            if let Some(theirs) = named.remove(key).filter(|named| !named.is_empty()) {
                let own = named.entry(survivor).or_default();
                for (source, items) in &theirs {
                    let held = own.get(source).map(playlists::all_named).unwrap_or_default();
                    for (id, titles) in items {
                        // A person's own entry, where the survivor was in it unnamed, stays theirs.
                        for (title, place) in titles.iter().filter(|(title, _)| {
                            held.contains_key(*title) || !listed.contains(&(survivor.clone(), source.clone(), title.to_string()))
                        }) {
                            own.entry(source.clone()).or_default().entry(id.clone()).or_default().entry(title.clone()).or_insert(*place);
                        }
                    }
                }
                if !own.is_empty() {
                    object.insert("_feedPlaylists".to_string(), json!(own));
                }
            }
            if old.get("librarySectionID").map(string_value) == new.get("librarySectionID").map(string_value) {
                let (was, now, gone) = (&before[survivor], tagged(new), tagged(&old));
                let fed = |row: &Value, name: &str| {
                    row.get("_feedCollections").and_then(Value::as_array).into_iter().flatten().any(|held| string_value(held).to_lowercase() == name)
                };
                let persons = |name: &str| was.contains(name) && !fed(new, name) && new["_curation"][name]["managed"] != json!(true);
                // A record goes along where the membership did, and where a person had taken the
                // title out (named, not a member), which the source's next list must not undo.
                let goes = |name: &str| now.contains(name) || !gone.contains(name);
                for name in old.get("_feedCollections").and_then(Value::as_array).into_iter().flatten() {
                    let lower = string_value(name).to_lowercase();
                    if goes(&lower) && !persons(&lower) && !fed(&Value::Object(object.clone()), &lower) {
                        if let Some(own) = object.entry("_feedCollections").or_insert_with(|| json!([])).as_array_mut() {
                            own.push(name.clone());
                        }
                    }
                }
                let theirs = old.get("_curation").and_then(Value::as_object).cloned().unwrap_or_default();
                let mut own = object.get("_curation").and_then(Value::as_object).cloned().unwrap_or_default();
                // `managed`: the curator's to take out. Not once either row was a member otherwise.
                for (lower, entry) in own.iter_mut() {
                    if gone.contains(lower) && theirs.get(lower).is_none_or(|other| other["managed"] != json!(true)) && !fed(&old, lower) {
                        entry["managed"] = json!(false);
                    }
                }
                for (lower, mut entry) in theirs {
                    if let Some(held) = own.get_mut(&lower) {
                        for owner in entry["owners"].as_array().into_iter().flatten() {
                            if let Some(owners) = held["owners"].as_array_mut().filter(|owners| !owners.contains(owner)) {
                                owners.push(owner.clone());
                            }
                        }
                    } else if goes(&lower) {
                        if persons(&lower) {
                            entry["managed"] = json!(false);
                        }
                        own.insert(lower, entry);
                    }
                }
                if !own.is_empty() {
                    object.insert("_curation".to_string(), Value::Object(own));
                }
            }
            if &row != new {
                if let Some(slot) = self.catalog.get_mut(survivor) {
                    *slot = row;
                }
            }
        }
    }

    /// What each account did on rows a source's push merged into others (`folded`, as in
    /// `carry_lists`), handed to the survivor before they are retired: the owner's view fields, every
    /// other account's, the Continue Watching hides, the history and its counts. The fold kept the row
    /// the owner had watched and dropped the rest, so a shared user's watch, rating and resume point
    /// went with the absorbed row (2027-01-01). rex writes one guid's view state to all its rows
    /// (`update_view`); these are one title too. What a real PMS does when a file's match moves it
    /// onto another item is unmeasured.
    ///
    /// `parts` is the rows whose files became Parts of one Media with others', each with where its own
    /// Parts started and where they start now (`feed::part_starts`): a resume point moves along. None
    /// where a Part ahead has no length, and the point, which would land elsewhere, is left behind.
    pub(super) fn carry_views(&mut self, folded: &HashMap<String, String>, parts: &HashMap<String, Vec<(i64, Option<i64>)>>) {
        let mut groups: BTreeMap<&String, Vec<&String>> = BTreeMap::new();
        for (key, survivor) in folded {
            groups.entry(survivor).or_default().push(key);
        }
        groups.values_mut().for_each(|keys| keys.sort());
        let moved = |key: &str, mut views: Map<String, Value>| {
            let offset = views.get("viewOffset").and_then(Value::as_i64);
            if let (Some(starts), Some(offset)) = (parts.get(key), offset) {
                match starts.iter().rev().find(|(was, _)| *was <= offset).and_then(|(was, now)| Some(offset - was + (*now)?)) {
                    Some(offset) => views["viewOffset"] = json!(offset),
                    None => {
                        views.shift_remove("viewOffset");
                    }
                }
            }
            views
        };
        let fields = |row: &Value| -> Map<String, Value> {
            accounts::VIEW_FIELDS.iter().filter_map(|name| Some((name.to_string(), row.get(*name)?.clone()))).collect()
        };
        for (survivor, keys) in &groups {
            let Some(row) = self.catalog.get(survivor) else { continue };
            let held = fields(row);
            let mut views = moved(survivor, held.clone());
            let rows = keys.iter().filter_map(|key| Some((*key, moved(key, fields(self.catalog.get(key)?))))).collect();
            merge_account(&mut views, rows, &mut self.hidden_continue, survivor);
            if views == held {
                continue;
            }
            if let Some(object) = self.catalog.get_mut(survivor).and_then(Value::as_object_mut) {
                for name in accounts::VIEW_FIELDS {
                    match views.get(name) {
                        Some(value) => {
                            object.insert(name.to_string(), value.clone());
                        }
                        None => {
                            object.shift_remove(name);
                        }
                    }
                }
            }
        }
        for (account, state) in self.account_states.iter_mut() {
            for (survivor, keys) in &groups {
                let held = state.views.get(*survivor).and_then(Value::as_object).cloned().unwrap_or_default();
                let mut views = moved(survivor, held.clone());
                let mut rows = Vec::new();
                for key in keys {
                    let theirs = state.views.remove(*key);
                    if theirs.is_some() {
                        self.account_views_changed.insert(format!("{account}/{key}"));
                    }
                    rows.push((*key, moved(key, theirs.as_ref().and_then(Value::as_object).cloned().unwrap_or_default())));
                }
                merge_account(&mut views, rows, &mut state.hidden_continue, survivor);
                if views != held {
                    self.account_views_changed.insert(format!("{account}/{survivor}"));
                    state.views.insert(survivor.to_string(), Value::Object(views));
                }
            }
        }
        for viewed in std::iter::once(&mut self.viewed_in_session).chain(self.account_states.values_mut().map(|state| &mut state.viewed_in_session)) {
            for (key, survivor) in folded {
                if viewed.remove(key) {
                    viewed.insert(survivor.clone());
                }
            }
        }
        for entry in self.history.iter_mut().filter_map(Value::as_object_mut) {
            for (name, path) in [("ratingKey", false), ("key", true), ("parentKey", true), ("grandparentKey", true)] {
                let Some(held) = entry.get(name).map(string_value) else { continue };
                let key = if path { held.strip_prefix("/library/metadata/").unwrap_or_default() } else { held.as_str() };
                if let Some(survivor) = folded.get(key) {
                    entry.insert(name.to_string(), if path { json!(format!("/library/metadata/{survivor}")) } else { json!(survivor) });
                }
            }
        }
        let counts = self.view_counts.get_mut();
        for (key, survivor) in folded {
            if let Some(count) = counts.remove(key) {
                *counts.entry(survivor.clone()).or_insert(0) += count;
            }
        }
    }

    /// `library._forget_item`, which the oracle runs for every row a DELETE or a show merge
    /// removes (never a plain merge): measured on the reference, a removed row's history
    /// SURVIVES as `{historyKey, title, viewedAt, ...}` with its `ratingKey` and `key`
    /// stripped. Keeping them made the History page link a 404.
    pub(super) fn forget_history(&mut self, key: &str) {
        for entry in self.history.iter_mut() {
            if entry.get("ratingKey").map(string_value).as_deref() == Some(key) {
                if let Some(object) = entry.as_object_mut() {
                    object.shift_remove("ratingKey");
                    object.shift_remove("key");
                }
            }
        }
    }

    /// A row split off `key`, holding some of its releases: what they named in playlists goes along.
    pub(super) fn add_split(&mut self, key: &str, split: &mut Value) {
        if let Some(object) = split.as_object_mut() {
            object.shift_remove("_feedPlaylists");
        }
        self.catalog.add(split.clone());
        let to = key_of(split).unwrap_or_default();
        for (source, sid, ..) in crate::catalog::releases(split) {
            self.move_playlists(&source, &sid, key, &to);
        }
    }

    /// `PUT /library/metadata/{id}/split`: one row per Media again, each new row on a
    /// fresh key carrying the source's metadata, its guid and locks included.
    pub(super) fn route_split(&mut self, key: &str) -> Response {
        let Some(original) = self.catalog.get(key).cloned() else {
            return Response::error(404, "rex: not found");
        };
        let media = original
            .get("Media")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut created = Vec::new();
        if media.len() >= 2 {
            // Measured on plexscratch (1.43.4, `tests/fixtures/split_collection_s43.json`): a
            // split-off row is a member of every collection its source is, listed after it in
            // `/children` and found by the tag filter, while the collection keeps the
            // `childCount` it had, as after a merge. rex copied the tag and listed only the source.
            self.freeze_merged_collections(key);
            self.settle_playlists(key);
            let kind = original
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("movie")
                .to_string();
            if let Some(object) = self.catalog.get_mut(key).and_then(Value::as_object_mut) {
                // Neither the merge nor the split moved the source's `updatedAt` (or its
                // artwork version) on the reference.
                object.insert("Media".to_string(), json!([media[0].clone()]));
            }
            for (offset, source) in media[1..].iter().enumerate() {
                let new_key = self.next_row_key(&kind).to_string();
                let mut clone = original.clone();
                if let Some(object) = clone.as_object_mut() {
                    object.insert("Media".to_string(), json!([source.clone()]));
                    object.insert("ratingKey".to_string(), json!(new_key));
                    object.insert(
                        "key".to_string(),
                        json!(format!("/library/metadata/{new_key}")),
                    );
                    // Cycle 83, measured on plexscratch (merge 3 into 17, split 17): the
                    // new row is 17 in every field but `ratingKey`, `key` and the artwork
                    // URLs built from them -- the first item's title, `plex://` guid,
                    // whole `Guid` list and `Field` locks included -- holding the absorbed
                    // Media. A minted `local://<new key>` lost its identity in every
                    // `includeGuids` listing.
                }
                super::agent_extras::forget_extras(&mut clone);
                self.add_split(key, &mut clone);
                self.deleted.remove(&new_key);
                for collection in self.collections.values_mut() {
                    if !collection.smart {
                        if let Some(position) = collection.items.iter().position(|item| item == key) {
                            collection.items.insert(position + offset + 1, new_key.clone());
                        }
                    }
                }
                created.push(clone);
            }
        }
        // Measured: each new row is created -- state 0 untitled, state 0 titled, state
        // 1 -- and the source then refreshed, state 3 then 5, with no metadataState.
        for clone in &created {
            let mut untitled = clone.clone();
            if let Some(object) = untitled.as_object_mut() {
                object.insert("title".to_string(), json!(""));
                object.shift_remove("year");
            }
            self.push_timeline_entry(&untitled, 0, Some("created"), None, None, None);
            self.push_timeline_entry(clone, 0, Some("created"), None, None, None);
            self.push_timeline_entry(clone, 1, Some("created"), None, None, None);
        }
        if !created.is_empty() {
            if let Some(source) = self.catalog.get(key).cloned() {
                self.push_timeline_entry(&source, 3, None, None, None, None);
                self.push_timeline_entry(&source, 5, None, None, None, None);
            }
        }
        self.dirty = true;
        self.save_if_dirty();
        info!("SPLIT {key} -> {} new row(s)", created.len());
        Response::empty(200)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Films 1 (kept) and 2 (absorbed) in library 1, film 3 in library 2.
    fn films(edit: impl FnOnce(&mut Runtime)) -> Runtime {
        let film = |key: &str, section: i64| json!({"ratingKey": key, "type": "movie", "title": key, "librarySectionID": section});
        let catalog = std::env::temp_dir().join(format!("rex-carry-{}.json", plextv::uuid4()));
        std::fs::write(&catalog, json!({"machineIdentifier": "00000000000000000000000000000000000000fa", "friendlyName": "t",
            "sections": [{"key": "1", "type": "movie", "title": "A"}, {"key": "2", "type": "movie", "title": "B"}],
            "items": [film("1", 1), film("2", 1), film("3", 2)]}).to_string()).unwrap();
        let mut runtime = Runtime::load(RuntimeOptions { catalog: catalog.clone(), state: Some(PathBuf::new()), assert_claimed: true, ..RuntimeOptions::default() }).unwrap();
        let _ = std::fs::remove_file(catalog);
        edit(&mut runtime);
        runtime
    }

    fn join(runtime: &mut Runtime, key: &str, name: &str) {
        let row = runtime.catalog.get(key).unwrap().clone();
        let section = string_value(&row["librarySectionID"]);
        runtime.tag_collection_member(key, name);
        runtime.join_tag_collection(key, &row, &section, name);
    }

    fn set(runtime: &mut Runtime, key: &str, field: &str, value: Value) {
        runtime.catalog.get_mut(key).unwrap()[field] = value;
    }

    fn held(runtime: &Runtime, name: &str) -> Vec<String> {
        runtime.collections.values().filter(|collection| collection.title == name).flat_map(|collection| collection.items.iter().cloned()).collect()
    }

    fn carry(runtime: &mut Runtime, from: &str, to: &str) {
        runtime.carry_lists(&HashMap::from([(from.to_string(), to.to_string())]));
    }

    #[test]
    fn an_agents_collection_never_follows_even_a_film_a_person_collected_elsewhere() {
        // Adding the film to any collection locks its whole `collection` field.
        let mut runtime = films(|runtime| {
            join(runtime, "2", "The Matrix Collection");
            join(runtime, "2", "Mine");
            let made = runtime.collections.values_mut().find(|collection| collection.title == "The Matrix Collection").unwrap();
            made.extra.insert("guid".into(), json!("plex://collection/5ec2fd508509540041a16274"));
        });
        carry(&mut runtime, "2", "1");
        assert_eq!(held(&runtime, "Mine"), ["1"]);
        assert!(held(&runtime, "The Matrix Collection").is_empty());
    }

    #[test]
    fn a_curator_takes_out_what_it_put_in_and_never_a_persons_member() {
        let curated = |owner: &str| json!({"list": {"name": "List", "owners": [owner], "managed": true}});
        // A person had the survivor in the collection, a curator the absorbed row; and the reverse.
        for (person, curator) in [("1", "2"), ("2", "1")] {
            let mut runtime = films(|runtime| {
                join(runtime, "1", "List");
                join(runtime, "2", "List");
                set(runtime, curator, "_curation", curated("lists"));
            });
            carry(&mut runtime, "2", "1");
            let entry = &runtime.catalog.get("1").unwrap()["_curation"]["list"];
            assert_eq!((&entry["managed"], &entry["owners"]), (&json!(false), &json!(["lists"])), "a person's was {person}");
        }
        // A curator's on the survivor, a media source's on the absorbed row: the source still names it.
        let mut runtime = films(|runtime| {
            join(runtime, "1", "List");
            join(runtime, "2", "List");
            set(runtime, "1", "_curation", curated("lists"));
            set(runtime, "2", "_feedCollections", json!(["List"]));
        });
        carry(&mut runtime, "2", "1");
        let row = runtime.catalog.get("1").unwrap();
        assert_eq!((&row["_feedCollections"], &row["_curation"]["list"]["managed"]), (&json!(["List"]), &json!(true)));
        // Two curators: both own it, and the last to let go takes it out.
        let mut runtime = films(|runtime| {
            for (key, owner) in [("1", "a"), ("2", "b")] {
                join(runtime, key, "List");
                set(runtime, key, "_curation", curated(owner));
            }
        });
        carry(&mut runtime, "2", "1");
        assert_eq!(runtime.catalog.get("1").unwrap()["_curation"]["list"], json!({"name": "List", "owners": ["a", "b"], "managed": true}));
        // Only the absorbed row was in it: the curator's still.
        let mut runtime = films(|runtime| {
            join(runtime, "2", "List");
            set(runtime, "2", "_curation", curated("lists"));
        });
        carry(&mut runtime, "2", "1");
        assert_eq!(held(&runtime, "List"), ["1"]);
        assert_eq!(runtime.catalog.get("1").unwrap()["_curation"], curated("lists"));
    }

    #[test]
    fn a_sources_collection_record_stays_with_its_library_and_a_persons_removal_holds() {
        // Into another library the collection stays behind, so the source's next list makes it there.
        let mut runtime = films(|runtime| {
            join(runtime, "2", "Favorites");
            set(runtime, "2", "_feedCollections", json!(["Favorites"]));
        });
        carry(&mut runtime, "2", "3");
        assert!(held(&runtime, "Favorites").is_empty());
        assert!(runtime.catalog.get("3").unwrap().get("_feedCollections").is_none());
        // Named by the source and taken out by a person: known, and still out.
        let mut runtime = films(|runtime| set(runtime, "2", "_feedCollections", json!(["Favorites"])));
        carry(&mut runtime, "2", "1");
        let row = runtime.catalog.get("1").unwrap();
        assert_eq!((row.get("_feedCollections"), row.get("Collection")), (Some(&json!(["Favorites"])), None));
    }

    #[test]
    fn a_source_emptying_its_playlist_leaves_the_entry_a_person_added() {
        let list = |places: &[(&str, i64)]| places.iter().map(|(title, place)| (title.to_string(), *place)).collect();
        let named = |key: &str, id: &str, places| vec![(key.to_string(), id.to_string(), places)];
        for added in [true, false] {
            let mut runtime = films(|_| {});
            runtime.put_playlists("s", &named("2", "two", list(&[("Mix", 1)])));
            if added {
                let playlist = runtime.playlists.values_mut().next().unwrap();
                playlist.items.push("1".into());
                playlist.item_ids.push(99);
            }
            carry(&mut runtime, "2", "1");
            assert_eq!(runtime.playlists.values().next().unwrap().items, ["1"]);
            runtime.put_playlists("s", &named("1", "two", list(&[])));
            assert_eq!(runtime.playlists.len(), usize::from(added), "a person's stays, the source's own goes");
        }
    }

    #[test]
    fn two_sources_playlists_of_one_title_each_keep_their_own() {
        let list = |places: &[(&str, i64)]| places.iter().map(|(title, place)| (title.to_string(), *place)).collect();
        let named = |key: &str, id: &str, places| vec![(key.to_string(), id.to_string(), places)];
        let mut runtime = films(|_| {});
        runtime.put_playlists("a", &named("3", "three", list(&[("Mix", 1)])));
        let playlist = runtime.playlists.values_mut().next().unwrap();
        playlist.items.push("1".into());
        playlist.item_ids.push(99);
        runtime.put_playlists("b", &named("2", "two", list(&[("Mix", 1)])));
        carry(&mut runtime, "2", "1");
        runtime.put_playlists("b", &named("1", "two", list(&[])));
        let left: Vec<Vec<String>> = runtime.playlists.values().map(|playlist| playlist.items.iter().cloned().collect()).collect();
        assert_eq!(left, [["3", "1"]], "b's goes, a's keeps the film a person added");
    }

    #[test]
    fn a_list_kept_before_each_item_had_its_own_is_its_playlists_sources() {
        let list = |places: &[(&str, i64)]| places.iter().map(|(title, place)| (title.to_string(), *place)).collect();
        let held = |runtime: &Runtime| -> Vec<(String, usize)> {
            let mut all: Vec<_> = runtime.playlists.values().map(|playlist| (string_value(&runtime.edits[&playlist.id]["_feedSource"]), playlist.items.len())).collect();
            all.sort();
            all
        };
        let media = json!([{"_source": "a", "_sid": "x", "Part": []}, {"_source": "b", "_sid": "y", "Part": []}]);
        let old = |runtime: &mut Runtime| {
            set(runtime, "1", "Media", media.clone());
            runtime.put_playlists("a", &[("1".into(), "x".into(), list(&[("Mix", 1)]))]);
            set(runtime, "1", "_feedPlaylists", json!({"Mix": 1}));
        };
        // a's own list again changes nothing, and it can still take the film out.
        let mut runtime = films(old);
        assert!(runtime.put_playlists("a", &[("1".into(), "x".into(), list(&[("Mix", 1)]))]).is_empty());
        runtime.put_playlists("a", &[("1".into(), "x".into(), list(&[]))]);
        assert!(runtime.playlists.is_empty());
        // b's list leaves a's alone, and a title of its own is its own playlist.
        let mut runtime = films(old);
        runtime.put_playlists("b", &[("1".into(), "y".into(), list(&[("Mix", 1)]))]);
        assert_eq!(held(&runtime), [("a".to_string(), 1), ("b".to_string(), 1)]);
        assert_eq!(runtime.catalog.get("1").unwrap()["_feedPlaylists"], json!({"a": {"": {"Mix": 1}}, "b": {"y": {"Mix": 1}}}));
        runtime.put_playlists("a", &[("1".into(), "x".into(), list(&[]))]);
        assert_eq!(held(&runtime), [("b".to_string(), 1)]);
        // A playlist a person deleted stays deleted, whichever source had named it.
        let mut runtime = films(old);
        runtime.playlists.clear();
        for (source, id) in [("b", "y"), ("a", "x")] {
            runtime.put_playlists(source, &[("1".into(), id.into(), list(&[("Mix", 1)]))]);
        }
        assert!(runtime.playlists.is_empty());
    }

    #[test]
    fn a_release_split_off_takes_its_own_playlist_along_and_nothing_a_person_took_out() {
        let list = |titles: &[&str]| titles.iter().map(|title| (title.to_string(), 1)).collect();
        let media = json!([{"_source": "a", "_sid": "x", "Part": []}, {"_source": "a", "_sid": "y", "Part": []}]);
        let mut runtime = films(|runtime| set(runtime, "1", "Media", media));
        runtime.put_playlists("a", &[("1".into(), "x".into(), list(&["Both", "X"])), ("1".into(), "y".into(), list(&["Both", "Out", "Y"]))]);
        let of = |runtime: &Runtime, title: &str| runtime.playlists.values().find(|playlist| playlist.title == title).map(|playlist| (playlist.items.clone(), playlist.item_ids.clone()));
        let out = runtime.playlists.values_mut().find(|playlist| playlist.title == "Out").unwrap();
        out.items.clear();
        out.item_ids.clear();
        let before = of(&runtime, "Y").unwrap();
        runtime.route_split("1");
        let split = runtime.catalog.hot().lazy().filter_map(|row| key_of(&row)).find(|key| !["1", "2", "3"].contains(&key.as_str())).unwrap();
        let titles = |title: &str| of(&runtime, title).unwrap().0;
        assert_eq!(titles("X"), ["1"]);
        assert_eq!(of(&runtime, "Y").unwrap(), (vec![split.clone()], before.1), "on its playlistItemID");
        assert_eq!(titles("Both"), ["1".to_string(), split.clone()]);
        assert!(titles("Out").is_empty());
        // Pushed again on the row it has now, nothing changes, and it is the one to take itself out.
        assert!(runtime.put_playlists("a", &[(split.clone(), "y".into(), list(&["Both", "Out", "Y"]))]).is_empty());
        runtime.put_playlists("a", &[(split, "y".into(), list(&[]))]);
        assert_eq!((of(&runtime, "Y"), of(&runtime, "Both").unwrap().0), (None, vec!["1".to_string()]));
    }

    #[test]
    fn a_fold_keeps_a_sources_order_and_a_replaced_releases_list_goes() {
        let at = |place: i64| BTreeMap::from([("Mix".to_string(), place)]);
        let order = |runtime: &Runtime| runtime.playlists.values().flat_map(|playlist| playlist.items.clone()).collect::<Vec<_>>();
        let mut runtime = films(|_| {});
        runtime.put_playlists("a", &[("2".into(), "two".into(), at(1)), ("3".into(), "three".into(), at(2)), ("1".into(), "one".into(), at(3))]);
        carry(&mut runtime, "2", "1");
        assert_eq!(order(&runtime), ["1", "3"]);
        // The absorbed row was in the trash: its file is not on the survivor, whose own names nothing.
        set(&mut runtime, "1", "Media", json!([{"_source": "a", "_sid": "new", "Part": []}]));
        runtime.put_playlists("a", &[("1".into(), "new".into(), BTreeMap::new())]);
        assert_eq!(order(&runtime), ["3"]);
    }

    #[test]
    fn two_releases_split_each_take_their_own_place_and_an_old_list_follows_its_source() {
        let at = |place: i64| BTreeMap::from([("Mix".to_string(), place)]);
        let order = |runtime: &Runtime| runtime.playlists.values().flat_map(|playlist| playlist.items.clone()).collect::<Vec<_>>();
        let media = |sources: [&str; 2]| json!([{"_source": sources[0], "_sid": "x", "Part": []}, {"_source": sources[1], "_sid": "y", "Part": []}]);
        for (x, y, first) in [(1, 3, true), (3, 1, false)] {
            let mut runtime = films(|runtime| set(runtime, "1", "Media", media(["a", "a"])));
            runtime.put_playlists("a", &[("1".into(), "x".into(), at(x)), ("2".into(), "two".into(), at(2)), ("1".into(), "y".into(), at(y))]);
            runtime.route_split("1");
            let split = order(&runtime).into_iter().find(|key| key != "1" && key != "2").unwrap();
            assert_eq!(order(&runtime), if first { ["1", "2", &split] } else { [split.as_str(), "2", "1"] });
        }
        // Named by b, by a list kept for the whole row; b's release leaves it, or is split off.
        for split in [false, true] {
            let mut runtime = films(|runtime| set(runtime, "1", "Media", media(["a", "b"])));
            runtime.put_playlists("b", &[("1".into(), "y".into(), at(1))]);
            set(&mut runtime, "1", "_feedPlaylists", json!({"Mix": 1}));
            if split {
                runtime.route_split("1");
                assert!(order(&runtime).len() == 1 && order(&runtime) != ["1"], "{:?}", order(&runtime));
            } else {
                assert!(runtime.drop_version("1", "b", "y"));
                runtime.withdraw_playlists("b", vec![("1".into(), "y".into())]);
                assert!(runtime.playlists.is_empty());
            }
        }
    }

    fn views(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn the_later_viewing_decides_the_resume_point() {
        let finished = json!({"viewCount": 1, "lastViewedAt": 200});
        let halfway = json!({"viewOffset": 90000, "lastViewedAt": 100});
        for (own, theirs, want) in [
            (&finished, &halfway, json!({"viewCount": 1, "lastViewedAt": 200})),
            (&halfway, &finished, json!({"viewCount": 1, "lastViewedAt": 200})),
            // Started again after it was finished.
            (&json!({"viewCount": 2, "lastViewedAt": 50}), &halfway, json!({"viewCount": 2, "lastViewedAt": 100, "viewOffset": 90000})),
            (&json!({}), &halfway, halfway.clone()),
            // The same plays on two rows of one guid are not counted twice.
            (&finished, &finished, finished.clone()),
            (&json!({"userRating": 6.0, "lastRatedAt": 10}), &json!({"userRating": 8.0, "lastRatedAt": 20}), json!({"userRating": 8.0, "lastRatedAt": 20})),
            (&json!({"userRating": 6.0, "lastRatedAt": 30}), &json!({"userRating": 8.0, "lastRatedAt": 20}), json!({"userRating": 6.0, "lastRatedAt": 30})),
            // Taken back since.
            (&json!({"userRating": 6.0, "lastRatedAt": 30}), &json!({"lastRatedAt": 40}), json!({"lastRatedAt": 40})),
            (&json!({"lastRatedAt": 40}), &json!({"userRating": 6.0, "lastRatedAt": 30}), json!({"lastRatedAt": 40})),
        ] {
            let mut got = views(own.clone());
            merge_views(&mut got, &views(theirs.clone()));
            assert_eq!(Value::Object(got), want, "{own} + {theirs}");
        }
    }

    #[test]
    fn a_parts_resume_point_moves_with_the_part() {
        // The second row held a file's Part, or Parts 1 and 3 that a Part 2 came between.
        for (starts, offset, want) in [
            (vec![(0, Some(600_000))], 90_000, json!(690_000)),
            (vec![(0, None)], 90_000, Value::Null),
            (vec![(0, Some(0)), (600_000, Some(1_200_000))], 720_000, json!(1_320_000)),
            (vec![(0, Some(0)), (600_000, Some(1_200_000))], 500_000, json!(500_000)),
        ] {
            let mut runtime = films(|_| {});
            runtime.account_states.entry(7).or_default().views.insert("2".into(), json!({"viewOffset": offset, "lastViewedAt": 5}));
            runtime.carry_views(&HashMap::from([("2".to_string(), "1".to_string())]), &HashMap::from([("2".to_string(), starts)]));
            let state = &runtime.account_states[&7];
            assert_eq!(state.views["1"].get("viewOffset").cloned().unwrap_or_default(), want);
            assert!(!state.views.contains_key("2"));
            assert!(runtime.account_views_changed.contains("7/1") && runtime.account_views_changed.contains("7/2"));
        }
    }

    #[test]
    fn a_hidden_unplayed_row_hides_the_title_in_whatever_order_rows_fold() {
        let (two, three) = ("2".to_string(), "3".to_string());
        for (hidden, unhidden) in [(&two, &three), (&three, &two)] {
            let mut rows = vec![(hidden, Map::new()), (unhidden, views(json!({"viewOffset": 90_000, "lastViewedAt": 9})))];
            rows.sort_by_key(|(key, _)| key.to_string());
            let mut own = views(json!({"lastViewedAt": 5, "viewCount": 1}));
            let mut hides = HashSet::from([hidden.clone()]);
            merge_account(&mut own, rows, &mut hides, &"1".to_string());
            assert_eq!(hides, HashSet::from(["1".to_string()]));
            assert_eq!(own["viewOffset"], 90_000);
        }
    }

    #[test]
    fn a_hide_follows_the_resume_point_it_was_made_on() {
        // (the hidden row, when each was last watched, whether the survivor is hidden)
        for (hidden, own, theirs, want) in [("2", 0, 5, true), ("2", 9, 5, false), ("1", 9, 5, true), ("1", 1, 5, false), ("1", 0, 0, true), ("2", 0, 0, true), ("2", 9, 0, true), ("1", 0, 5, true)] {
            let mut runtime = films(|_| {});
            let state = runtime.account_states.entry(7).or_default();
            state.hidden_continue.insert(hidden.into());
            for (key, at) in [("1", own), ("2", theirs)] {
                if at > 0 {
                    state.views.insert(key.into(), json!({"viewOffset": 90_000, "lastViewedAt": at}));
                }
            }
            if (hidden, own, theirs) == ("2", 0, 5) {
                runtime.account_states.get_mut(&7).unwrap().views.insert("2".into(), json!({"viewOffset": 90_000}));
            }
            runtime.carry_views(&HashMap::from([("2".to_string(), "1".to_string())]), &HashMap::new());
            let state = &runtime.account_states[&7];
            assert_eq!(state.hidden_continue, if want { HashSet::from(["1".to_string()]) } else { HashSet::new() }, "{hidden} {own} {theirs}");
        }
    }
}
