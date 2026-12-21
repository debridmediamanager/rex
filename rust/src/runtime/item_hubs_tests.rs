use super::*;

fn movie_row(
    key: &str,
    section: i64,
    title: &str,
    year: i64,
    directors: &[&str],
    roles: &[&str],
    genres: &[&str],
) -> Value {
    let mut row = json!({
        "ratingKey": key,
        "key": format!("/library/metadata/{key}"),
        "type": "movie",
        "title": title,
        "year": year,
        "originallyAvailableAt": format!("{year}-01-01"),
        "guid": format!("plex://movie/{key}"),
        "librarySectionID": section,
        "Media": [{"id": key, "Part": [{"id": key, "file": format!("/m/{key}.mkv"),
            "key": format!("/library/parts/{key}/0/file.mkv"), "container": "mkv"}]}],
    });
    if !directors.is_empty() {
        row["Director"] = Value::Array(directors.iter().map(|d| json!({"tag": d})).collect());
    }
    if !roles.is_empty() {
        row["Role"] = Value::Array(roles.iter().map(|r| json!({"tag": r})).collect());
    }
    if !genres.is_empty() {
        row["Genre"] = Value::Array(genres.iter().map(|g| json!({"tag": g})).collect());
    }
    row
}

fn show_row(
    key: &str,
    section: i64,
    title: &str,
    year: i64,
    studio: &str,
    roles: &[&str],
    genres: &[&str],
) -> Value {
    let mut row = json!({
        "ratingKey": key,
        "key": format!("/library/metadata/{key}/children"),
        "type": "show",
        "title": title,
        "year": year,
        "originallyAvailableAt": format!("{year}-01-01"),
        "guid": format!("plex://show/{key}"),
        "librarySectionID": section,
    });
    if !studio.is_empty() {
        row["studio"] = json!(studio);
    }
    if !roles.is_empty() {
        row["Role"] = Value::Array(roles.iter().map(|r| json!({"tag": r})).collect());
    }
    if !genres.is_empty() {
        row["Genre"] = Value::Array(genres.iter().map(|g| json!({"tag": g})).collect());
    }
    row
}

fn load_runtime(sections: Value, items: Vec<Value>) -> (Runtime, PathBuf) {
    // A counter as well: two tests starting in the same clock tick (macOS counts microseconds)
    // shared one directory and read each other's catalog.
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "rex-item-hubs-{}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),

        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    let catalog = dir.join("catalog.json");
    fs::write(
        &catalog,
        json!({
            "machineIdentifier": "item-hubs-test",
            "sections": sections,
            "items": items,
        })
        .to_string(),
    )
    .unwrap();
    let runtime = Runtime::load(RuntimeOptions {
        catalog,
        assert_claimed: true,
        ..RuntimeOptions::default()
    })
    .unwrap();
    (runtime, dir)
}

fn get_json(runtime: &mut Runtime, target: &str, lang: Option<&str>) -> Value {
    let mut headers = HashMap::from_iter([("accept".to_string(), "application/json".to_string())]);
    if let Some(lang) = lang {
        headers.insert("x-plex-language".to_string(), lang.to_string());
    }
    let request = Request {
        method: "GET".to_string(),
        target: target.to_string(),
        version: "HTTP/1.1".to_string(),
        headers,
        body: Vec::new(),
        body_complete: true,
    };
    let response = runtime.route(&request);
    assert_eq!(response.status, 200, "GET {target} failed: {}", String::from_utf8_lossy(&response.body));
    response
        .doc
        .map(|doc| *doc)
        .unwrap_or_else(|| serde_json::from_slice(&response.body).unwrap())
}

fn hubs_of(doc: &Value) -> Vec<Value> {
    doc.pointer("/MediaContainer/Hub")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn item_keys(hub: &Value) -> Vec<String> {
    hub.get("Metadata")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(key_of)
        .collect()
}

#[test]
fn movie_director_and_actor_shelves_follow_measured_thresholds_slots_sort_and_postplay_rules() {
    let mut items = vec![
        movie_row(
            "1",
            1,
            "Target Film",
            2020,
            &["Brad Bird"],
            &["Four Film Actor", "Sam Rockwell", "Third Slot Star"],
            &["Action", "Sci-Fi"],
        ),
        // Director[0] has 0 other films while Director[1] has 7; PMS checks Director[0] only.
        movie_row(
            "2",
            1,
            "Co-Directed Film",
            2021,
            &["Newcomer Director", "Brad Bird"],
            &["Third Slot Star"],
            &["Action", "Sci-Fi"],
        ),
    ];
    let bird_titles = [
        ("10", "Zeta"),
        ("11", "Alpha"),
        ("12", "Gamma"),
        ("13", "Beta"),
        ("14", "Epsilon"),
        ("15", "Delta"),
        ("16", "Eta"),
    ];
    for (idx, (rk, title)) in bird_titles.iter().enumerate() {
        let mut roles = vec!["Third Slot Star"];
        if idx < 4 {
            roles.push("Four Film Actor");
        }
        if idx < 5 {
            roles.push("Sam Rockwell");
        }
        items.push(movie_row(
            rk,
            1,
            title,
            2000 + idx as i64,
            &["Brad Bird"],
            &roles,
            &["Action", "Sci-Fi"],
        ));
    }

    let (mut runtime, dir) = load_runtime(
        json!([{"key": "1", "type": "movie", "title": "Movies", "uuid": "m-1"}]),
        items,
    );

    for path in ["/library/metadata/1/related", "/hubs/metadata/1/related"] {
        let doc = get_json(&mut runtime, path, None);
        let hubs = hubs_of(&doc);
        let ids = hubs
            .iter()
            .filter_map(|h| h.get("hubIdentifier").and_then(Value::as_str))
            .collect::<Vec<_>>();
        assert_eq!(ids, vec!["movie.similar", "movie.same.director", "movie.same.actor.1"], "path={path}");

        let dir_hub = &hubs[1];
        assert_eq!(dir_hub["title"], "More by Brad Bird");
        assert_eq!(dir_hub["context"], "hub.movie.same.director");
        assert_eq!(dir_hub["style"], "shelf");
        assert_eq!(dir_hub["size"], 6);
        assert_eq!(dir_hub["more"], true);
        assert_eq!(item_keys(dir_hub), vec!["11", "13", "2", "15", "14", "16"]);
        assert!(!item_keys(dir_hub).contains(&"1".to_string()));
        let dir_key = dir_hub["key"].as_str().unwrap();
        let dir_all = get_json(&mut runtime, dir_key, None);
        let all_keys = dir_all["MediaContainer"]["Metadata"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(key_of)
            .collect::<Vec<_>>();
        assert_eq!(&all_keys[..6], &item_keys(dir_hub)[..]);
        assert_eq!(all_keys.len(), 8);

        let act_hub = &hubs[2];
        assert_eq!(act_hub["title"], "More with Sam Rockwell");
        assert_eq!(act_hub["context"], "hub.movie.same.actor");
        assert_eq!(act_hub["size"], 5);
        assert_eq!(act_hub["more"], false);
        assert_eq!(item_keys(act_hub), vec!["11", "13", "14", "12", "10"]);
        let act_key = act_hub["key"].as_str().unwrap();
        let act_all = get_json(&mut runtime, act_key, None);
        let act_all_keys = act_all["MediaContainer"]["Metadata"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(key_of)
            .collect::<Vec<_>>();
        assert_eq!(act_all_keys, item_keys(act_hub));
    }

    let co_doc = get_json(&mut runtime, "/library/metadata/2/related", None);
    let co_ids = hubs_of(&co_doc)
        .iter()
        .filter_map(|h| h.get("hubIdentifier").and_then(Value::as_str).map(str::to_string))
        .collect::<Vec<_>>();
    assert!(!co_ids.contains(&"movie.same.director".to_string()));

    let pp_doc = get_json(&mut runtime, "/hubs/metadata/1/postplay", None);
    let pp_ids = hubs_of(&pp_doc)
        .iter()
        .filter_map(|h| h.get("hubIdentifier").and_then(Value::as_str).map(str::to_string))
        .collect::<Vec<_>>();
    assert_eq!(pp_ids, vec!["movie.similar"]);

    let inc_default = get_json(&mut runtime, "/library/metadata/1?includeRelated=1", None);
    let inc_hubs = inc_default["MediaContainer"]["Metadata"][0]["Related"]["Hub"]
        .as_array()
        .unwrap();
    assert_eq!(inc_hubs[1]["size"], 5);
    assert_eq!(inc_hubs[1]["more"], true);

    let inc_15 = get_json(
        &mut runtime,
        "/library/metadata/1?includeRelated=1&includeRelatedCount=15",
        None,
    );
    let inc_15_hubs = inc_15["MediaContainer"]["Metadata"][0]["Related"]["Hub"]
        .as_array()
        .unwrap();
    assert_eq!(inc_15_hubs[1]["size"], 8);
    assert_eq!(inc_15_hubs[1]["more"], false);

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn show_network_actor_and_similar_shelves_follow_measured_rules() {
    let items = vec![
        show_row(
            "100",
            2,
            "Target Show",
            2024,
            "J.C.STAFF",
            &[
                "Two Show Actor",
                "Unused 1",
                "Unused 2",
                "Unused 3",
                "Unused 4",
                "Sixth Slot Actor",
                "Seventh Slot Actor",
            ],
            &["Anime", "Fantasy"],
        ),
        show_row(
            "101",
            2,
            "Zero Show",
            2021,
            "J.C.STAFF",
            &["Two Show Actor", "Sixth Slot Actor", "Seventh Slot Actor"],
            &["Anime", "Fantasy"],
        ),
        show_row(
            "102",
            2,
            "Alpha Show",
            2022,
            "J.C.STAFF",
            &["Two Show Actor", "Sixth Slot Actor", "Seventh Slot Actor"],
            &["Anime", "Fantasy"],
        ),
        show_row(
            "103",
            2,
            "Middle Show",
            2023,
            "Other Studio",
            &["Sixth Slot Actor", "Seventh Slot Actor"],
            &["Anime", "Fantasy"],
        ),
        show_row(
            "104",
            2,
            "Extra Show",
            2020,
            "Other Studio",
            &["Seventh Slot Actor"],
            &["Drama"],
        ),
        show_row("105", 2, "Solo Net A", 2020, "Rare Net", &[], &["Drama"]),
        show_row("106", 2, "Solo Net B", 2021, "Rare Net", &[], &["Drama"]),
    ];

    let (mut runtime, dir) = load_runtime(
        json!([{"key": "2", "type": "show", "title": "TV Shows", "uuid": "s-2"}]),
        items,
    );

    let doc = get_json(&mut runtime, "/library/metadata/100/related", None);
    let hubs = hubs_of(&doc);
    let ids = hubs
        .iter()
        .filter_map(|h| h.get("hubIdentifier").and_then(Value::as_str))
        .collect::<Vec<_>>();
    assert_eq!(ids, vec!["tv.similar", "tv.morefromnetwork", "tv.same.actor.5"]);
    assert_eq!(hubs[0]["context"], "hub.tv.similar");
    assert_eq!(hubs[0]["title"], "Related Shows");

    assert_eq!(hubs[1]["title"], "More from J.C.STAFF");
    assert_eq!(hubs[1]["context"], "hub.tv.morefromnetwork");
    assert_eq!(
        hubs[1]["key"],
        "/library/sections/2/all?type=2&studio=J%2EC%2ESTAFF&id!=100"
    );
    assert_eq!(item_keys(&hubs[1]), vec!["102", "101"]);
    let net_all = get_json(&mut runtime, hubs[1]["key"].as_str().unwrap(), None);
    let net_keys = net_all["MediaContainer"]["Metadata"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(key_of)
        .collect::<Vec<_>>();
    assert_eq!(net_keys, vec!["102", "101"]);

    assert_eq!(hubs[2]["title"], "More with Sixth Slot Actor");
    assert_eq!(hubs[2]["context"], "hub.tv.same.actor");
    assert_eq!(item_keys(&hubs[2]), vec!["102", "103", "101"]);

    let solo_doc = get_json(&mut runtime, "/library/metadata/105/related", None);
    assert!(hubs_of(&solo_doc).is_empty());

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cross_library_collection_shelves_preserve_person_shelves_and_localise_specifically() {
    let mut items = vec![
        movie_row("1", 1, "Movie One", 2020, &["Brad Bird"], &["Sam Rockwell"], &["Action", "Sci-Fi"]),
        movie_row("2", 1, "Movie Two", 2021, &["Brad Bird"], &["Sam Rockwell"], &["Action", "Sci-Fi"]),
    ];
    for i in 3..=7 {
        items.push(movie_row(
            &i.to_string(),
            1,
            &format!("Bird {i}"),
            2000 + i,
            &["Brad Bird"],
            &["Sam Rockwell"],
            &["Action", "Sci-Fi"],
        ));
    }
    items.push(show_row("201", 2, "Zeta Show", 2022, "The Criterion Collection", &[], &["Drama"]));
    items.push(show_row("202", 2, "Alpha Show", 2023, "The Criterion Collection", &[], &["Drama"]));
    items.push(show_row("203", 2, "Beta Show", 2024, "The Criterion Collection", &[], &["Drama"]));
    items.push(show_row("204", 2, "Dune", 1984, "", &[], &["Sci-Fi"]));
    items.push(show_row("205", 2, "Dune", 2021, "", &[], &["Sci-Fi"]));

    let (mut runtime, dir) = load_runtime(
        json!([
            {"key": "1", "type": "movie", "title": "Movies", "uuid": "m-1"},
            {"key": "2", "type": "show", "title": "TV Shows", "uuid": "s-2"},
        ]),
        items,
    );
    let mut movie_prefs = HashMap::new();
    movie_prefs.insert("collectionSort".to_string(), "2".to_string());
    runtime.collections.insert(
        "900".to_string(),
        Collection {
            id: "900".to_string(),
            section: "1".to_string(),
            title: "IMDb Popular".to_string(),
            tag: "IMDb Popular".to_string(),
            subtype: "movie".to_string(),
            smart: false,
            uri: String::new(),
            items: vec!["2".to_string(), "1".to_string()].into(),
            prefs: movie_prefs,
            extra: Map::from_iter([("guid".to_string(), json!("collection://900"))]),
        },
    );
    let mut show_prefs = HashMap::new();
    show_prefs.insert("collectionSort".to_string(), "1".to_string());
    runtime.collections.insert(
        "901".to_string(),
        Collection {
            id: "901".to_string(),
            section: "2".to_string(),
            title: "IMDb Popular".to_string(),
            tag: "IMDb Popular".to_string(),
            subtype: "show".to_string(),
            smart: false,
            uri: String::new(),
            items: vec![
                "201".to_string(),
                "205".to_string(),
                "204".to_string(),
                "202".to_string(),
            ]
            .into(),
            prefs: show_prefs,
            extra: Map::from_iter([("guid".to_string(), json!("collection://901"))]),
        },
    );
    runtime.collections.insert(
        "902".to_string(),
        Collection {
            id: "902".to_string(),
            section: "1".to_string(),
            title: "Smart Only".to_string(),
            tag: "Smart Only".to_string(),
            subtype: "movie".to_string(),
            smart: true,
            uri: "server://item-hubs-test/com.plexapp.plugins.library/library/sections/1/all?type=1".to_string(),
            items: Vec::new().into(),
            prefs: HashMap::new(),
            extra: Map::new(),
        },
    );

    for key in ["1", "2", "201", "202", "204", "205"] {
        runtime.tag_collection_member(key, "IMDb Popular");
    }

    let mdoc = get_json(&mut runtime, "/library/metadata/1/related", None);
    let mhubs = hubs_of(&mdoc);
    let mids = mhubs
        .iter()
        .map(|h| (h["hubIdentifier"].as_str().unwrap(), h["title"].as_str().unwrap()))
        .collect::<Vec<_>>();
    assert_eq!(
        mids,
        vec![
            ("collection.related.1.1", "IMDb Popular Collection"),
            ("collection.related.2.2", "TV Shows in IMDb Popular Collection"),
            ("movie.same.director", "More by Brad Bird"),
            ("movie.same.actor.0", "More with Sam Rockwell"),
        ]
    );
    assert_eq!(item_keys(&mhubs[0]), vec!["2", "1"]);
    assert!(mhubs[0]["key"]
        .as_str()
        .unwrap()
        .ends_with("&sort=taggingIndex:nullsLast,titleSort"));
    let custom_key = mhubs[0]["key"].as_str().unwrap();
    let custom_all = get_json(&mut runtime, custom_key, None);
    let custom_keys = custom_all["MediaContainer"]["Metadata"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(key_of)
        .collect::<Vec<_>>();
    assert_eq!(custom_keys, vec!["2", "1"]);
    let padded_key = custom_key
        .replace("&tagId=", "&tagId=%20")
        .replace("&sort=", "%20&sort=");
    let padded_all = get_json(&mut runtime, &padded_key, None);
    let padded_keys = padded_all["MediaContainer"]["Metadata"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(key_of)
        .collect::<Vec<_>>();
    assert_eq!(padded_keys, vec!["2", "1"]);
    let untagged_all = get_json(
        &mut runtime,
        "/library/sections/1/all?type=1&sort=taggingIndex:nullsLast,titleSort",
        None,
    );
    let untagged_keys = untagged_all["MediaContainer"]["Metadata"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(key_of)
        .collect::<Vec<_>>();
    assert_eq!(untagged_keys.len(), 7);
    assert_eq!(untagged_keys[0], "3");

    let sdoc = get_json(&mut runtime, "/library/metadata/201/related", None);
    let shubs = hubs_of(&sdoc);
    let sids = shubs
        .iter()
        .map(|h| (h["hubIdentifier"].as_str().unwrap(), h["title"].as_str().unwrap()))
        .collect::<Vec<_>>();
    assert_eq!(
        sids,
        vec![
            ("collection.related.1.1", "Movies in IMDb Popular Collection"),
            ("collection.related.2.2", "IMDb Popular Collection"),
            ("tv.morefromnetwork", "More from The Criterion Collection"),
        ]
    );
    assert_eq!(item_keys(&shubs[1]), vec!["202", "205", "204", "201"]);
    assert!(shubs[1]["key"].as_str().unwrap().ends_with("&sort=titleSort"));
    let sdoc_partial = get_json(&mut runtime, "/library/metadata/201/related?count=3", None);
    assert_eq!(item_keys(&hubs_of(&sdoc_partial)[1]), vec!["202", "205", "204"]);
    let alpha_all = get_json(&mut runtime, shubs[1]["key"].as_str().unwrap(), None);
    let alpha_keys = alpha_all["MediaContainer"]["Metadata"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(key_of)
        .collect::<Vec<_>>();
    assert_eq!(alpha_keys.len(), 4);
    assert_eq!(alpha_keys[0], "202");
    assert_eq!(alpha_keys[3], "201");

    for (id, name) in [
        ("903", "More with Ada"),
        ("904", "Movies in Ada"),
        ("905", "TV Shows in Space"),
    ] {
        runtime.collections.insert(
            id.to_string(),
            Collection {
                id: id.to_string(),
                section: "1".to_string(),
                title: name.to_string(),
                tag: name.to_string(),
                subtype: "movie".to_string(),
                smart: false,
                uri: String::new(),
                items: vec!["1".to_string(), "2".to_string()].into(),
                prefs: HashMap::new(),
                extra: Map::new(),
            },
        );
    }

    let mdoc_nb = get_json(&mut runtime, "/library/metadata/1/related", Some("nb"));
    let mtitles_nb = hubs_of(&mdoc_nb)
        .iter()
        .map(|h| h["title"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        mtitles_nb,
        vec![
            "IMDb Popular-samling",
            "TV-serier i IMDb Popular-samlingen",
            "More with Ada-samling",
            "Movies in Ada-samling",
            "TV Shows in Space-samling",
            "Mer av Brad Bird",
            "Mer med Sam Rockwell",
        ]
    );
    let wire_json = String::from_utf8(crate::xmlout::write_ordered_json(&mdoc_nb, None).unwrap()).unwrap();
    assert!(!wire_json.contains("_titleTemplate"));
    let sdoc_nb = get_json(&mut runtime, "/library/metadata/201/related", Some("nb"));
    let stitles_nb = hubs_of(&sdoc_nb)
        .iter()
        .map(|h| h["title"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        stitles_nb,
        vec![
            "Filmer i IMDb Popular-samlingen",
            "IMDb Popular-samling",
            "Mer fra The Criterion Collection",
        ]
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn shared_user_without_cross_library_access_keeps_related_movies() {
    let items = vec![
        movie_row("1", 1, "Movie One", 2020, &[], &[], &["Action", "Sci-Fi"]),
        movie_row("2", 1, "Movie Two", 2021, &[], &[], &["Action", "Sci-Fi"]),
        show_row("201", 2, "Show One", 2022, "", &[], &["Action", "Sci-Fi"]),
    ];
    let (mut runtime, dir) = load_runtime(
        json!([
            {"key": "1", "type": "movie", "title": "Movies", "uuid": "m-1"},
            {"key": "2", "type": "show", "title": "TV Shows", "uuid": "s-2"},
            {"key": "3", "type": "movie", "title": "Private Movies", "uuid": "m-3"},
        ]),
        items,
    );
    runtime.collections.insert(
        "900".to_string(),
        Collection {
            id: "900".to_string(),
            section: "1".to_string(),
            title: "Franchise".to_string(),
            tag: "Franchise".to_string(),
            subtype: "movie".to_string(),
            smart: false,
            uri: String::new(),
            items: vec!["1".to_string()].into(),
            prefs: HashMap::new(),
            extra: Map::new(),
        },
    );
    runtime.collections.insert(
        "901".to_string(),
        Collection {
            id: "901".to_string(),
            section: "2".to_string(),
            title: "Franchise".to_string(),
            tag: "Franchise".to_string(),
            subtype: "show".to_string(),
            smart: false,
            uri: String::new(),
            items: vec!["201".to_string()].into(),
            prefs: HashMap::new(),
            extra: Map::new(),
        },
    );

    let row = runtime.catalog.get("1").unwrap().clone();
    let owner_ids = runtime
        .related_hubs(&row, &HashMap::new(), true)
        .iter()
        .filter_map(|h| h["hubIdentifier"].as_str().map(str::to_string))
        .collect::<Vec<_>>();
    assert_eq!(owner_ids, vec!["collection.related.2.2"]);

    runtime.collections.get_mut("901").unwrap().items.push("2".to_string());
    runtime.viewer = accounts::Grant {
        id: 2,
        sections: Some(HashSet::from(["1".to_string()])),
        ..accounts::Grant::owner()
    };
    let share_ids = runtime
        .related_hubs(&row, &HashMap::new(), true)
        .iter()
        .filter_map(|h| h["hubIdentifier"].as_str().map(str::to_string))
        .collect::<Vec<_>>();
    assert_eq!(share_ids, vec!["movie.similar"]);

    runtime.collections.remove("900");
    runtime.collections.insert(
        "902".to_string(),
        Collection {
            id: "902".to_string(),
            section: "3".to_string(),
            title: "Franchise".to_string(),
            tag: "Franchise".to_string(),
            subtype: "movie".to_string(),
            smart: false,
            uri: String::new(),
            items: vec!["1".to_string()].into(),
            prefs: HashMap::new(),
            extra: Map::new(),
        },
    );
    runtime.viewer = accounts::Grant {
        id: 2,
        sections: Some(HashSet::from(["1".to_string(), "2".to_string()])),
        ..accounts::Grant::owner()
    };
    let seeded_ids = runtime
        .related_hubs(&row, &HashMap::new(), true)
        .iter()
        .filter_map(|h| h["hubIdentifier"].as_str().map(str::to_string))
        .collect::<Vec<_>>();
    assert_eq!(seeded_ids, vec!["movie.similar"]);

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_pinned_collection_named_like_a_related_shelf_keeps_its_name() {
    let templates = serde_json::from_slice::<Value>(&super::sidecar_bytes("title_templates.json").unwrap()).unwrap();
    let strings = json!({});
    let language_enum = |_: &str| None;
    let localiser = super::i18n::Localiser {
        strings: &strings,
        templates: templates.get("templates"),
        enum_leads: templates.get("enum_leads"),
        language: "nb",
        language_enum: &language_enum,
    };
    let mut doc = json!({"Hub": [
        {"hubIdentifier": "custom.collection.1.903", "title": "More with Ada"},
        {"hubIdentifier": "movie.same.actor.0", "title": "More with Ada"},
    ]});
    localiser.walk(&mut doc, None, false);
    assert_eq!(doc["Hub"][0]["title"], "More with Ada");
    assert_ne!(doc["Hub"][1]["title"], "More with Ada");
}

#[test]
fn an_episodes_collection_gets_no_other_librarys_shelf_a_shows_does() {
    let items = vec![
        movie_row("1", 1, "Movie One", 2020, &[], &[], &["Action"]),
        show_row("201", 2, "Show One", 2022, "", &[], &["Action"]),
    ];
    let (mut runtime, dir) = load_runtime(
        json!([
            {"key": "1", "type": "movie", "title": "Movies", "uuid": "m-1"},
            {"key": "2", "type": "show", "title": "TV Shows", "uuid": "s-2"},
        ]),
        items,
    );
    let collection = |id: &str, section: &str, subtype: &str, items: &[&str]| Collection {
        id: id.to_string(),
        section: section.to_string(),
        title: "Franchise".to_string(),
        tag: "Franchise".to_string(),
        subtype: subtype.to_string(),
        smart: false,
        uri: String::new(),
        items: items.iter().map(|key| key.to_string()).collect::<Vec<_>>().into(),
        prefs: HashMap::new(),
        extra: Map::new(),
    };
    runtime.collections.insert("900".to_string(), collection("900", "1", "movie", &["1"]));
    runtime.collections.insert("901".to_string(), collection("901", "2", "show", &["201", "301"]));
    let ids = |runtime: &Runtime, row: &Value| {
        runtime
            .related_hubs(row, &HashMap::new(), true)
            .iter()
            .filter_map(|hub| hub["hubIdentifier"].as_str().map(str::to_string))
            .collect::<Vec<_>>()
    };
    let show = runtime.catalog.get("201").unwrap().clone();
    assert!(ids(&runtime, &show).contains(&"collection.related.1.1".to_string()));
    let episode = json!({"ratingKey": "301", "key": "/library/metadata/301", "type": "episode", "title": "Pilot",
                         "librarySectionID": 2, "grandparentRatingKey": "201"});
    assert!(!ids(&runtime, &episode).iter().any(|id| id == "collection.related.1.1"));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_random_sort_with_any_other_modifier_is_still_seeded_by_it() {
    let items = (1..=12).map(|n| movie_row(&n.to_string(), 1, &format!("Movie {n}"), 2000 + n, &[], &[], &[])).collect();
    let (runtime, dir) = load_runtime(json!([{"key": "1", "type": "movie", "title": "Movies", "uuid": "m-1"}]), items);
    let order = || {
        runtime
            .sort_rows(runtime.section_rows("1"), Some("random:nullsLast"))
            .unwrap()
            .iter()
            .filter_map(key_of)
            .collect::<Vec<_>>()
    };
    let first = order();
    for _ in 0..5 {
        assert_eq!(order(), first);
    }
    let _ = fs::remove_dir_all(dir);
}
