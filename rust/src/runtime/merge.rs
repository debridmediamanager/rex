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
        // Each list's members after the fold, with the places in the old list they come from.
        let carried = |items: &[String], stays: &dyn Fn(&str) -> bool| -> Option<Vec<(usize, String)>> {
            if !items.iter().any(|item| folded.contains_key(item)) {
                return None;
            }
            let mut held: HashSet<&String> = items.iter().filter(|item| !folded.contains_key(*item)).collect();
            Some(
                items
                    .iter()
                    .enumerate()
                    .filter_map(|(at, item)| match folded.get(item) {
                        Some(survivor) => (stays(survivor) && held.insert(survivor)).then(|| (at, survivor.clone())),
                        None => Some((at, item.clone())),
                    })
                    .collect(),
            )
        };
        // The source playlists a survivor was in already, by the title the source gave them, but
        // not where the absorbed row brings it into another source's of that title.
        let mut listed: HashSet<(String, String)> = HashSet::new();
        let mut joined: HashSet<(String, String)> = HashSet::new();
        let survivors: HashSet<&String> = folded.values().collect();
        for playlist in self.playlists.values_mut().chain(self.hidden_playlists.values_mut()) {
            if let Some(title) = self.edits.get(&playlist.id).and_then(|columns| columns.get("_feedTitle")).map(string_value) {
                listed.extend(playlist.items.iter().filter(|item| survivors.contains(item)).map(|item| (item.clone(), title.clone())));
                joined.extend(playlist.items.iter().filter_map(|item| folded.get(item)).filter(|to| !playlist.items.contains(*to)).map(|to| (to.clone(), title.clone())));
            }
            if let Some(kept) = carried(&playlist.items, &|_| true) {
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
            let Some(kept) = carried(&collection.items, &stays) else { continue };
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
            if let Some(theirs) = old.get("_feedPlaylists").and_then(Value::as_object) {
                if let Some(own) = object.entry("_feedPlaylists").or_insert_with(|| json!({})).as_object_mut() {
                    // A person's own entry, where the survivor was in it unnamed, stays theirs.
                    for (title, place) in theirs.iter().filter(|(title, _)| {
                        let list = (survivor.clone(), title.to_string());
                        !listed.contains(&list) || joined.contains(&list)
                    }) {
                        own.entry(title.clone()).or_insert_with(|| place.clone());
                    }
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
                self.catalog.add(clone.clone());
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
        let named = |key: &str, places| vec![(key.to_string(), key.to_string(), places)];
        for added in [true, false] {
            let mut runtime = films(|_| {});
            runtime.put_playlists("s", &named("2", list(&[("Mix", 1)])));
            if added {
                let playlist = runtime.playlists.values_mut().next().unwrap();
                playlist.items.push("1".into());
                playlist.item_ids.push(99);
            }
            carry(&mut runtime, "2", "1");
            assert_eq!(runtime.playlists.values().next().unwrap().items, ["1"]);
            runtime.put_playlists("s", &named("1", list(&[])));
            assert_eq!(runtime.playlists.len(), usize::from(added), "a person's stays, the source's own goes");
        }
    }

    #[test]
    fn two_sources_playlists_of_one_title_each_keep_their_own() {
        let list = |places: &[(&str, i64)]| places.iter().map(|(title, place)| (title.to_string(), *place)).collect();
        let named = |key: &str, places| vec![(key.to_string(), key.to_string(), places)];
        let mut runtime = films(|_| {});
        runtime.put_playlists("a", &named("3", list(&[("Mix", 1)])));
        let playlist = runtime.playlists.values_mut().next().unwrap();
        playlist.items.push("1".into());
        playlist.item_ids.push(99);
        runtime.put_playlists("b", &named("2", list(&[("Mix", 1)])));
        carry(&mut runtime, "2", "1");
        runtime.put_playlists("b", &named("1", list(&[])));
        let left: Vec<Vec<String>> = runtime.playlists.values().map(|playlist| playlist.items.iter().cloned().collect()).collect();
        assert_eq!(left, [["3", "1"]], "b's goes, a's keeps the film a person added");
    }
}
