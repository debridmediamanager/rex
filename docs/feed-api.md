# The feed API: sources push items to rex

rex does not list, scan or query any library. A **source** (rex-stremio, zurg, or anything else
that serves files over HTTP) pushes the items it holds, and rex turns
them into library rows on keys that never change. The feed is rex's own API, not an
emulated Plex route: what was measured on a real PMS is marked where it applies (what a row
does when its file goes away, `tests/fixtures/missing_file_scan_s43.json`; a delete; Versions).

## Sources

A source has a name, a byte base URL and optional credentials for it. The source registers
them itself, over this API, before it pushes (`PUT /rex/sources/{name}`, below), and rex keeps
them in its state file (`rex.db`), so a source's rows keep their bytes across a restart before
it registers again. Nothing about a source is set on rex's side: no file and, at home, no token
([below](#who-may-call-it)).

What rex needs from a byte server is a GET of a file, nothing more, so a source can be
nginx, a NAS, object storage, zurg's WebDAV or `python3 -m http.server`
(`tests/test_sources.py` runs two such sources side by side):

- `Range` is optional. A server that ignores it and answers 200 with the whole file
  still serves seeks: rex skips to the first byte asked for itself (slowly, for a seek
  deep into a large file: every byte before it is read). One thing needs `Range`: before a
  DASH remux of a Matroska file rex reads its keyframe index (Cues, usually at the end of
  the file) to size the segments to the keyframes. Without `Range` it keeps 5 s segments,
  and a file whose keyframes are further apart than that has its video converted instead
  of copied; the start log says so (`video index unavailable: the source answered 200 to a range`).
- Redirects (301/302/303/307/308) are followed. The source's `user`/`password` or
  `bearer` goes only to the source's own origin, never to the host a redirect names,
  so a presigned CDN link works and does not see the credential. Under `--part-mode redirect`
  a client's own byte read stops at the first redirect to another origin and the client is
  sent there, so it downloads from that host itself; a conversion still reads through rex,
  and a source that answers with the bytes is streamed as before (refused under
  `--part-mode redirect-only`, which also converts nothing).
- As many sources as needed, each registered under its own name. Each pushes to
  `/rex/feed/{its name}`, its rows remember it, and the same title from two sources is one
  row with a Media each. An item's `path` decides which library holds it, not its source.

### Who may call it

Any source on your own networks. The feed and the sources API read no token and are not
behind the Plex gate, claimed or not, with or without `--token`, so a source may name rex by
address or host name (`http://rex:32400` from a container, a Tailscale name). They answer
only a peer whose address is this machine (127.0.0.0/8, `::1`), a home network (10/8,
172.16/12, 192.168/16, IPv6 fc00::/7, and the home network's IPv6 /64, below), Tailscale
(100.64/10) or link-local (169.254/16,
fe80::/10), an IPv4-mapped IPv6 address of those included. To any other peer the source
API does not exist: the request takes the ordinary PMS authentication and unknown-route
path, with the same status, headers and body as an unrelated missing PMS path. No token,
including an owner's valid Plex token, opens the source API to a public peer. rex also listens
on IPv6, so a source naming rex by a host name with a global IPv6 reaches it from its own global
IPv6. That counts as home when it is in rex's own /64 and rex reaches the internet from a private
IPv4, as behind a home router. On a VPS (a public IPv4) it does not: some providers give
customers addresses from a shared /64, so there name rex by an address on a private network.

rex reads the connection's own peer address, never `X-Forwarded-For` or `Host`, so a header
cannot open it. A reverse proxy on the same machine therefore reaches it as a local peer:
block `/rex/` there, or set a feed token.

`REX_FEED_TOKEN` in rex's environment makes both APIs want `Authorization: Bearer <it>` as well, and
answer 401 without it. Set it where a private address does not mean one of your own: a host that
puts rex behind a reverse proxy, or Docker Swarm, where visitors from the internet reach rex from a
private address. It adds to the rule above and opens nothing: a public peer is refused with it too.
With it set, a claim by hand (`POST /myplex/claim`) needs it too; `REX_CLAIM`
([setup, Docker](setup.md#docker)) does not. Each source must then send it: zurg's `rex_feed_token`, rex-addons' own `REX_FEED_TOKEN`.

Forwarding rex's port for rex-direct, or letting it in over IPv6 ([setup step 7](setup.md#7-reach-it-from-outside-https-and-the-announce)), puts Plex's API on the
internet, which needs a token once rex is claimed, but not the feed.

## Registering a source

### `PUT /rex/sources/{name}`

```json
{"url": "http://127.0.0.1:8080/files", "user": "dav-user", "password": "dav-password",
 "directories": [{"name": "anime", "shows": "Anime", "movies": "Anime Movies"}, {"name": "wrestling", "shows": "Wrestling"}]}
```

| Field | Meaning |
|---|---|
| `url` | Required, `http` or `https`. A part's bytes are `GET <url>/<path>` with the client's `Range` forwarded; each path segment is percent-encoded. rex fetches from this address itself, so it must be reachable from rex's machine: a source in a container or behind NAT gives an address rex can reach, not its own interface's. No `user:password@` in it: the url is answered back, so credentials go in their own fields |
| `user`, `password` | Basic auth for `url` (optional) |
| `bearer` | `Authorization: Bearer` for `url` instead (optional) |
| `mount` | Optional, a label: the folder Plex apps show its files under in Get Info (`<mount>/<path>`, default `/<path>`) and its libraries under (default rex's own, `/mnt/rex`). Playback of what a source pushes never uses it |
| `directories` | Optional: the directories that get a library of their own ([below](#libraries-a-source-declares)). Each entry is `name`, one directory as the first segment of the source's item paths (non-empty, no `/`), and `shows`, `movies`, `music` and/or `photos`, the title of its show, movie, music and photo library (non-empty strings; at least one). Absent, `null` or `[]` declares nothing. A malformed entry is ignored, never the registration |
| `trash` | Optional: `false` deletes what the source removes (a snapshot leaving it out, or a `DELETE`) instead of keeping it in the trash for its file to come back. For files that never come back, such as live channels that end: the production server's Live Sports library held 2,115 trashed channels beside 853 live ones (2026-11-01). Absent or `true`: the trash, as for a missing file (deleted at once only under `autoEmptyTrash`) |
| `artwork` | Optional: `"source"` makes the artist pictures this source pushes (`display.artist.poster` and `art` on its tracks) its artists' pictures even where Plex's agent named the artist, in place of the agent's. Absent: the agent's pictures for an artist it named. Either way a person's upload or pick stays theirs. Takes effect on the next push of its tracks, changed or not |

`{name}` is letters, digits, `-` and `_`. A registration creates the source or replaces the
one of that name, and the next part read streams from what it names, without a restart.
Sending the same registration again changes nothing, so a source can send it every time it
starts a push session; zurg does. Answers `200` with the source as `GET` shows it, or `400`
`{"error": ...}` for a bad name, a url that is not http(s) or carries credentials, or a body
that is not a JSON object; a refused registration changes nothing. The answer's `features`
lists what this rex takes beyond the items below, so a source can tell before it relies on one:
`probe_digest` ([Probe digests](#probe-digests)). A rex without `features` takes none.
Each registration also opens one TCP connection to the url's host and port (3 s, no request
sent); when that fails the `200` carries `unreachable`, the connection error naming the address
tried, and rex logs `cannot reach` with it, but the source is registered all the same.

When a registration finds another name with the same byte URL and credentials, rex logs the two names
once per run. It compares the full URL as written, ignoring trailing slashes. Both
sources keep their items. If you renamed a source, check which name is still pushing
before using the two-step source deletion below to remove the obsolete registration and its items.

A malformed `directories` entry never refuses the source: one typo in a config would stop its
whole feed. The entry is left out, the rest register, and the `200` answers each one left out
with why, its reason naming the directory it is about; rex logs each reason once since its
start. A `directories` that is no list is left out the same way. `ignored` is absent when
nothing was:

```json
{"name": "myapp", "url": "http://127.0.0.1:8080/files", "auth": "basic", "features": ["probe_digest"],
 "directories": [{"name": "anime", "shows": "Anime"}],
 "ignored": [{"entry": {"name": "kids", "shows": ""}, "reason": "directory \"kids\": shows title is empty"}]}
```

### Libraries a source declares

A directory named in `directories` is a library of its own, made when the source registers:
a movie library titled as the entry's `movies`, a show library as its `shows`, a music library as its `music` and a photo library as its `photos`, whichever it has,
on the folder `<mount>/<name>` (with no `mount`, under the parent of the first library's
folder, `/mnt/rex` for a library rex seeded). rex logs `SECTION create Anime (show) for myapp's anime`, and
Plex clients see it as one added in Add Library. Then:

- **A library of that type already on the folder is used**, whoever made it: one added with
  Add Library, or one made by an earlier registration. Nothing is
  made and nothing is retitled, so a rename in Plex sticks; the folder, not the title, is what
  matches, and two sources declaring `anime` fill one library.
- **An episode** of the directory goes to its show library, **a film** to its movie library, and
  **an unplaced file** (no `kind`) to the first library holding the folder. rex makes the movie
  library first, so when it makes both that is the movie library, as unplaced files go to a movie
  library anywhere else; a directory with only a show library takes its unplaced files there. A type the entry does not title goes to the first library of
  its kind, as an undeclared directory's do. A track goes to its music library and a picture to its photo library ([Tracks](#tracks), [Photos](#photos)).
- **Rows already shown move** to the new library on the source's next push, as they are, on
  their keys: identification, a Fix Match, every account's watch state and a person's edits
  stay. An episode goes under its show there, else under a copy of the show and season it
  leaves, which takes what a person did to them (titles, sort title, summary, labels,
  collections, locks, a picked or uploaded poster or background); a show already there keeps
  each edit of its own and takes the rest. A row holding several releases moves whole when every
  release's folder belongs to the new library; otherwise each release whose folder does leaves
  the row for that library, where it joins the title's row or makes one, and the row keeps its
  key, its watch state and the other releases where it is. A person's Fix Match keeps the row
  whole, logged once (`FEED <key> stays in TV Shows: its releases sit in folders of different
  libraries`). A row placed as something else in the same push is identified again instead.
- **Deleting the library in Plex keeps it deleted.** Its folders and type are kept in the state
  file (`deletedLocations`), a later registration makes nothing there and logs once that it
  stays deleted, and the directory's files go back to the first library of their kind.
- **Add Library brings one back.** Its folder picker lists each directory a source pushed from
  or declared, under the source's mount (`/mnt/myapp/anime`); a library added on a deleted one's
  folder takes the directory's files, and the folder is no longer kept deleted.
- **rex never deletes a library itself.** A directory dropped from the list, or a source that
  stops declaring any, keeps its library.

A directory no entry names, nor any library's folder, goes to the first library of its kind:
TV Shows for an episode, Movies for anything else.

### `GET /rex/sources` and `GET /rex/sources/{name}`

```json
{"size": 1, "sources": [{"name": "myapp", "url": "http://127.0.0.1:8080/files", "auth": "basic", "features": ["probe_digest"]}]}
```

Every source, or one (`404` for a name nothing registered), with its `directories` as
registered when it declared any. A credential is never answered, only its kind: `auth` is
`basic` or `bearer`. As in every JSON answer rex gives, a field
with no value is left out: a source with no credential has no `auth`, and with nothing
registered the listing is `{"size": 0}`.

### `DELETE /rex/sources/{name}` -- two requests

Deleting a source removes it and every item it pushed from rex, so it takes two requests,
and the first removes nothing:

```json
DELETE /rex/sources/myapp                      -> {"confirm": "/rex/sources/myapp/confirm/9f2c...e41a", "items": 1234, "expires_in": 300}
DELETE /rex/sources/myapp/confirm/9f2c...e41a  -> {"deleted": true, "removed": 1234}
```

The first answers how many items the source has here (its rows' releases and its held
items) and the path that confirms the delete: a random 128-bit code, bound to that source,
good for one use within 300 seconds and held in memory only, so a restart forgets it. Asking
again replaces the code. A wrong, expired, used or other source's code is a `404` that
removes nothing; a name nothing registered is a `404` too. The log shows the confirmation
path with the code as `***`.

The confirmation removes the registration, the source's held items, and its releases from
the library: a row whose every release is this source's is deleted for good, as emptying the
trash deletes one, and a row that also holds another source's release keeps that one and
loses only this source's Media. It is a removal from rex alone: no `DELETE` reaches the
source's files (compare a person's delete, below). Registered and pushed again afterwards,
the source starts with nothing, and its items are new rows on new keys.

## Endpoints

Every endpoint is under `/rex/feed/{source}`, for a source registered above. A name nothing registered is a `404`
`{"error": "no such source: PUT /rex/sources/{source} first"}`. Bodies are JSON, at most
16 MiB a request (`400` above that).

A request is applied before it is answered, one feed request at a time per server. New
releases its source placed are identified on the way in by their ids (Plex's matcher, a few lookups
each, cached on disk after the first), so a first fill of a large library is slow: send chunks of a
few hundred items and allow minutes per request.

### `POST /rex/feed/{source}/items` -- upsert

```json
{"items": [ITEM, ...]}
```

Answers `200` with what happened:
`{"created": 1, "updated": 0, "held": 1, "unchanged": 0, "rejected": [{"id": "...", "reason": "..."}]}`,
plus `"wants": [id, ...]` when an item sent by its `probe` alone has to come whole
([Probe digests](#probe-digests)).
The log names each rejected item and why, `FEED {source} rejected {id}: {reason}`.

### `DELETE /rex/feed/{source}/items` -- remove

```json
{"ids": ["movies/Some.Release/file.mkv", ...]}
```

A removed id's row goes to the trash the way a real PMS trashes a missing file
(measured on a writable copy of a real PMS, `tests/fixtures/missing_file_scan_s43.json`): `deletedAt` on the row and its Media,
announced as a `type -1` state 3/5 pair, or deleted at once with one `state 9` frame
when `autoEmptyTrash` is on. The same id pushed again before the trash is emptied
restores the **same** row and key; after `emptyTrash` it is a new row on a new key. A
held id is simply forgotten. An id that is one of several releases on a row (see
**Versions**) drops only its Media, counted as `deleted`; the row stays. Answers
`{"trashed": n, "deleted": n, "released": n, "unknown": n}`.

### `PUT /rex/feed/{source}/snapshot` -- the complete set

```json
{"session": "2026-10-10T12:00:00Z", "part": 0, "complete": false, "items": [ITEM, ...]}
```

Every chunk's items are upserted as they arrive. The chunk with `"complete": true` ends
the session: every id of this source that no chunk of the session named is removed as
`DELETE` removes it. Without `session` a request is a whole, one-chunk snapshot.

- `part` here, at the top of the request, counts the chunks from 0; an item's own `part` is
  something else, which part of its episode the file is ([An item](#an-item)). A chunk with `part > 0` for a session rex does not
  hold (it restarted mid-snapshot, or a chunk was lost) is refused with `409`: start the
  snapshot again from part 0. A new session replaces an unfinished one.
- **An empty snapshot removes nothing**, as an empty or unlistable library folder trashes
  nothing on a real PMS (6b3). Remove everything with `DELETE` instead.
- **A snapshot that would remove more than half of the source's items is refused**
  (`409`, `{"error": ..., "would_remove": n, "of": total}`) unless the final chunk carries
  `"force": true`. The final chunk's own upserts still apply. This is the guard against a
  source that answers with a truncated library while it is still loading.

Answers the upsert counts, plus `"session"` when one was sent, `"seen"` (ids so far in the session) and, on the final
chunk, `"removed": {"trashed": n, "deleted": n, "released": n}`.

### Probe digests

A source may name an item's probe instead of sending it: `probe` is a short string of its own
choosing (at most 128 characters) that changes whenever the probe does, such as a hash of the
`media_info` it would send. Sent beside `media_info`, rex keeps it with that file version. Sent
without `media_info`, the item is applied as it is, every other field included, when rex holds
that version with the same `probe`. Otherwise -- a new item, a changed probe, a version kept
from before digests, or a file that would leave its row (an extra, a version renumbered apart or
placed in a library of the other kind) -- rex changes nothing of the item and answers its id in
`wants`: push it again with its `media_info`. A snapshot counts a wanted item as named, so it is
never removed for it.

A snapshot of a library that rarely changes then sends almost no probes, where it used to send
every one. Only a rex whose registration answers `features: ["probe_digest"]` takes it; a
source sending `probe` alone to an older one gets its items held. An item with no `probe` is
handled as before.

### `GET /rex/feed/{source}/items` and `GET /rex/feed/{source}/held`

What rex holds for the source: the shown items with their ratingKeys
(`{"id", "ratingKey", "file", "deleted"}`), and the held ones (`{"id", "path", "name",
"size", "since"}`). For operators and tests; read-only.

### `GET /rex/feed/{source}/library` -- what the library holds

The films and shows of every library, as the extension API's
[library read](extension-api.md#library-library) answers them (`?section=<id>&after=<ratingKey>`
pages one library; without `section`, the libraries). For a source that builds on the library
rather than its own files, such as one that schedules [channels from the
library](#channels-from-the-library). Read-only, under this API's own gate.

### `GET /rex/feed/{source}/matches` -- what people matched

```json
{"size": 2, "matches": [
  {"release": "movies/Blame.It.On.The.Bellboy.1992.1080p", "ids": {"tmdb": 31639, "imdb": "tt0103827"}, "kind": "movie", "matched_at": 1792996802},
  {"release": "shows/Ben.10.Omniverse.S01.1080p.WEB", "ids": {"tmdb": 46922, "imdb": "tt2293002"}, "kind": "tv", "matched_at": 1792996810}]}
```

rex identifies nothing, so a person's correction in a Plex client belongs to whatever identifies
the source's files. rex keeps it on the row (no push undoes it, [below](#an-item)) and lists it
here for the source to carry back: once the release is identified there, the source pushes it
placed. Read-only; a source reads it whenever it likes.

One entry per release of this source and title a person put it under:

- a film or show they Fix Matched: every release under it, also one pushed after the match;
- a show they Fix Matched to one the library already holds, or merged into another: each release
  of its episodes, whether it moved under that show or onto one of its episodes as another version;
- a film Fix Matched to one the library already holds: both films' releases.

| Field | Meaning |
|---|---|
| `release` | The item's `release` as the source pushed it (its default, the folder above `path`, for a version pushed before rex kept it, until its next push) |
| `ids` | The matched title's, a film's or a show's and never an episode's: `tmdb`, `imdb` and `tvdb`, whichever are known -- the TMDB id the match named and the ids Plex lists for the title. A title with none is left out |
| `kind` | `movie` or `tv` |
| `matched_at` | When the match was made, in Unix seconds; the latest when several rows hold the release. A match from before rex recorded the time answers when its row last changed |

A release under rows matched to different titles is listed once for each. Unmatch takes a
title's releases out of the list, merged ones included. With nothing matched the answer is
`{"size": 0}`: like every JSON answer rex gives, it leaves an empty list out.

## An item

```json
{
  "id": "movies/Blame.It.On.The.Bellboy.1992.1080p/Blame.It.On.The.Bellboy.1992.1080p.mkv",
  "path": "movies/Blame.It.On.The.Bellboy.1992.1080p/Blame.It.On.The.Bellboy.1992.1080p.mkv",
  "kind": "movie",
  "ids": {"tmdb": 31639},
  "media_info": {
    "format": {"format_name": "matroska,webm", "duration": "5032.144000", "bit_rate": "7261654"},
    "streams": [
      {"index": 0, "codec_type": "video", "codec_name": "h264", "width": 1920, "height": 1080},
      {"index": 1, "codec_type": "audio", "codec_name": "ac3", "channels": 6, "tags": {"language": "eng"}}
    ]
  }
}
```

The `media_info` above is cut down to show its shape. Send ffprobe's whole output.

| Field | Required | Meaning |
|---|---|---|
| `id` | yes | The source's stable key for the file. A row's ratingKey belongs to (source, id) for good, so keep it when the file is renamed |
| `path` | yes | Where the bytes are: `<source url>/<path>`. Its first directory also picks the library (below) |
| `media_info` | yes, in practice | ffprobe's `-show_format -show_streams` JSON (go-ffprobe's `ProbeData` is the same shape). Absent, `null` or with no `streams`: the item is **held**, because Plex Web will not play an item without streams (findings, "An item without a probe cannot play"). What each field of it decides in the Plex apps, and what a wrong one breaks: `docs/ffprobe-study.md`. A file keeps the streams of the probe it was first shown with: a later one changes only its `chapters` (an `.m3u8` is the exception, below), so a file whose bytes change is a new `id` |
| `ids` | recommended | `imdb` (`tt…`), `tmdb`, `tvdb`; for a track, its album's `mbid` or `plex` ([Tracks](#tracks)). With `kind`, the title: `imdb` and `tmdb` are the movie's or the **show's** ids, never an episode's, and either one is enough (rex fills in the other from Plex). Without `kind`, only `tmdb` names anything (a TMDB id set by hand at the source): a title of its library's kind, when TMDB has one; `imdb` alone and `tvdb` are kept on the row and name nothing (below) |
| `kind` | no | `movie`, `episode`, `extra`, `track`, `photo` or `unplaced`: what the source knows the file is. `track` is music ([Tracks](#tracks)), `photo` a picture ([Photos](#photos)). `movie` or `episode` **places** the file (below): it picks the movie or show library, and its `ids` are the title. `extra` makes it a clip of its release's title (below). `unplaced`: the source looked and nothing places the file, so a placement it pushed before is taken back (below). Anything else, or absent: nothing places it, and rex does not guess from its name
| `extra_type` | with `kind: extra` | The clip's type: `trailer`, `deleted`, `featurette`, `behindthescenes`, `interview`, `scene`, `short`, `opening`, `ending` or `other` (Plex's local-extras types and creditless openings and endings). Anything else, or absent, is `other` |
| `season`, `episode` | no | With `kind: episode`, the episode on **TMDB's** numbering of the show `ids.tmdb` names (`season` 0 is Specials). The row is placed exactly there. Absent, with no `tmdb_episode` or `part` either: the file is taken as `kind: "unplaced"` is, unmatched in its release's file order (below), never an episode of the show its ids name, nor a version of one; a film row it reaches stays the film |
| `episode_end` | no | The last episode of a file holding several (`E01E02` -> 2). Kept on the row; the file is placed on `episode`, as rex places every multi-episode file on its first |
| `tmdb_episode` | no | With `kind: episode`, TMDB's id of that episode (an integer, `tv/{show}/season/{n}/episode/{n}`'s `id`). The row is Plex's episode whose `Guid` lists `tmdb://<id>`, in whichever of the show's seasons Plex files it, and sits under Plex's season and number for it: Ben 10: Omniverse's `S02E01 - Showdown Part 1`, sent as S2E1 with 1107002, is Plex's S3E1. Without it, Plex's episode at `season`/`episode`. Kept on the row; a show a person Fix Matches re-describes its episodes by it |
| `tvdb_episode`, `imdb_episode` | no | With `kind: episode`, the same episode's TVDB id (an integer) and IMDb id (`tt...`), where the source knows them. The row is Plex's episode whose `Guid` lists any id the file was placed by -- `tmdb_episode`'s, `tvdb_episode`'s or `imdb_episode`'s -- under Plex's season and number for it: Plex's agent lists only IMDb and TVDB ids for some shows' episodes (Animaniacs from S1E2 on), and numbers them otherwise than TMDB, so TMDB's S1E45 Four Score and Seven Migraines Ago, sent with `tvdb_episode` 101963, is Plex's S1E44. Numbers that are not the row's then move nothing. A row that is not the episode its versions were placed on by id (its own `Guid`s list none of them, though they list ids of that kind) is identified again on its key, unless a person locked its index. Kept on the row |
| `part` | no | On an item, not to be confused with a snapshot request's chunk counter of the same name ([the snapshot](#put-rexfeedsourcesnapshot----the-complete-set)). With `kind: episode`, which part of its episode the file is, from 1: for an episode TMDB lists as one that the release splits into files, as TMDB's 85-minute Lost S4E13 is the files `S04E13` and `S04E14`, both sent as S4E13 (and its `tmdb_episode`), parts 1 and 2. Files of one source and one `release` on the same episode with different `part`s are **one row with one Media of several Parts**, in `part` order, whatever their `id`s: the Media's duration is their sum, each Part is its own file with its own streams, size and probe, and clients play the Parts back to back, as a real PMS stacks such files. A row already shown for the first file stays that row, its watch state kept. A row's versions are listed complete first -- a Media of several Parts, a whole file, a lone part 1, then a lone later part -- since clients play the first of versions they rank alike. A Part removed leaves the others; one pushed with another `part`, none, or another placement leaves the Media and is placed again. Absent: the file is the whole episode. Parts of different releases never combine, and files of one release on one episode without `part` stay rows of their own ([Versions](#an-item), below) |
| `name` | no | The release name, shown as it is: an unplaced episode's show is titled with it. Nothing is read out of it -- no id, no title, no season or episode. Default: the folder above the file |
| `release` | no | Groups a release's files, identified together (a season's episodes; a track's album, [Tracks](#tracks)), and names the release in the [matches](#get-rexfeedsourcematches----what-people-matched) listing. Default: the folder above `path` |
| `edition_title` | no | Explicit movie edition label. Different labels stay separate movies; the same label can hold several versions. Omitted preserves the current source label; `""` clears it. A person's locked edition wins. Rejected for episodes or invalid labels; never inferred from a name |
| `size` | no | Bytes. Default: ffprobe's `media_info.format.size` (none for an HLS playlist). Shown as the Part's size and used to answer a client's `Range`; with neither, rex passes the client's `Range` to the source as it is |
| `file` | no | Only the path clients see in Get Info (`<mount>/<directory>/<release>/<file>`). Default `<mount>/<path>`, or `/<path>` without a mount |
| `library` | no | A section key, or `movie`/`show`. Default: the library whose `Location` holds `file`, else one with a folder ending in a directory `path` starts with (`/mnt/myapp/movies` holds `movies/...` whatever prefix `file` has); with a type, that type's library holding `file`, else its first; a folder no library holds goes to the first library of its `kind` (Movies without one). With no `library`, an item placed as an episode that a movie library would take goes to a show library -- one holding its folder ([a declared directory's](#libraries-a-source-declares)), else the one beside it -- and one placed as a movie that a show library would take goes to a movie library, one holding its folder first; a row already shown moves when its library changes |
| `folder` | no | The folder the source lists the file in inside its release (`Smallville/Stagione 6`), `""` at its top level. Kept on the row; nothing reads it as an extra |
| `probe` | no | The probe's digest, kept per Media version; with it `media_info` may be left out ([Probe digests](#probe-digests)) |
| `hash` | no | The release's content/info hash, kept per Media version. A changed hash invalidates that version's measured subtitle reference and generated analysis; it never borrows another version's hash |
| `display` | no | What the title is called and looks like, for what no metadata agent knows: see **Display** below. Shown only while nothing identifies the row |
| `subtitles` | no | The subtitle files beside it at the source, each an external subtitle of this file's Part: see **Subtitles** below. Absent or `null` keeps the row's; `[]` removes them |
| `channel` | no | Only on a live channel: makes it a channel of rex's Live TV, with its number, name and guide. See **Live TV** below |
| `collections` | no | The names of the collections its title is in: a film's own, an episode's show's. Each is a collection of the title's library, made the first time a title names it, as a `Collection` tag a client writes makes one; every file of a title sends the same list, and the last one sent is the title's. Only what changed since the source's last list is applied, so a title a person took out of a collection stays out, and a collection a person added it to stays. Absent or `null` keeps them; `[]` takes the title out of every collection the source named |
| `playlists` | no | The playlists the file is in, by title, and its place in each: `{"My Mix": 3, "Liked music": 120}`, a position from 1. Each title is an ordinary playlist of the server owner's, made the first time an item names it: audio when its first member is a track, video otherwise, and a member of the other kind is left out. Its members are in the order of their positions; a member a person added keeps its place among them. Only what changed since the item's last list is applied, so a member a person took out stays out until the source drops it and names that playlist again, and a person's rename keeps it the source's. Absent or `null` keeps them; `{}` takes the item out of every playlist it named. Each item has its own list, as each source has its own playlists: a film two items or two sources push is one row, in every playlist any of them names, and one item's list never takes it out of another's. An item removed takes its own along. A playlist the source empties is deleted, unless a person's own members are left in it or a person retitled it or gave it a summary or artwork |

Embedded chapters are optional: include ffprobe's `-show_chapters` output in
`media_info.chapters`. rex keeps their timings and titles with that file version and
answers `includeChapters=1` on metadata and play queues with them; with FFmpeg, Analyze
makes a picture for each. A later push updates them on the same key, an absent `chapters`
keeps them and `"chapters": []` clears them, so a source adds chapters to what rex already
holds by sending its probes again, made with `-show_chapters`, in its next snapshot.

What the fields do:

- **Held until probed.** An item without `media_info` is stored but not shown: it is in no
  listing, hub, search or count, and logged `FEED <source> held <id>`. The push that
  brings its `media_info` shows it, stamped as added then, so it arrives in Recently Added
  when it becomes playable. A row already shown never goes back to held. A source must run ffprobe
  and send the container and stream metadata; optional rex analysis does not replace that feed probe:
  Plex Web will not play an item without it (findings, "An item without a probe cannot
  play").
- **Placement.** An item with a `kind` and ids is placed where its source says: the movie or
  show is the one its ids name, kept even when Plex has no record of it, and an episode sits on
  its `season` and `episode`. That holds on every push and restart. A later push placing it
  elsewhere moves it there on the same ratingKey, watch state kept; a version of a row holding
  several releases leaves that row and is placed on its own, whether placed on other numbers or in
  a library of the other kind (a film's file as a numbered episode, or the reverse), on a new
  ratingKey with no watch state unless it folds onto a row that has one. An episode placed on a show
  its source names itself ([Display](#display)) that it is not under is placed elsewhere too, whatever
  its numbers. A push without a placement
  leaves it where the last one put it. A push with `kind: "unplaced"` takes the placement back:
  the file leaves the title it was placed as (its version, where the row holds several releases;
  else the row) and is shown unmatched, as a first push of it would be. zurg sends it when DMM
  turns down the id zurg sent, or when a release taken for one film is a run of episodes: the
  production server held the 1996 film Second Chance eleven times, once per episode of a series
  (2026-11-01). Sent by its digest alone, such an item is asked for whole (`wants`). A person's
  Fix Match still wins over a placement.
- **Identification.** rex identifies a file only by its source's placement or by a TMDB id set
  by hand (`ids.tmdb` with no `kind`: a title of its library's kind), trusted as pushed and
  checked against nothing, and never by its name (`identify.rs`). How the source decides is its
  own: zurg, for one, asks DMM. Plex's matcher is asked for its guid by the title's external ids, and its answer
  -- and, for an episode, its season's and its own row -- is everything the row shows: title,
  summary, artwork, genres, people. rex reads no TMDB. Identification searches nothing (Fix Match,
  a person's, is the only search, through Plex's matcher). An IMDb id with no `kind` names
  nothing: the source places it first, as zurg has DMM place a hand-set IMDb id. An identification that names nothing never
  takes away a title a row already has; a title Plex does not know keeps the name it was pushed
  with.
- **Unplaced.** An item nothing identifies is shown unmatched, for Fix Match: a film titled as
  its file (the file name without its extension), an episode in a show titled with its release's
  `name`, season 1, numbered 1..n in the release's file order (its paths sorted; a file arriving
  after its release's others is numbered after them). Nothing is read off either name. The
  numbers stay file order until the source places the files; a placement then moves each row on
  its ratingKey.
- **Corrected names.** A normal same-`id` push or snapshot refreshes a source-owned release
  title when the source corrects `name`; local show grouping and file-order numbering follow
  the correction on the existing show, season and episode keys. No title is identified by
  that name. A metadata-derived title is never handed back to the source, even when it
  equals the previous source name. A person's locked title, persisted title edit (including
  an unlocked edit), or Fix Match wins. Only the same `release` renames: an episode its source
  places on a show it names itself under another `release`, or one a show's ids named before,
  moves to the show of its new name instead ([Display](#display)).
- **Late ids.** A push whose placement or hand-set TMDB id names what the row was not identified
  as re-identifies it on the same ratingKey, keeping its watch state (an episode moves to the
  show its new identity names, on the numbers it was placed on, else the ones it had). So does
  any push of a row whose ids named nothing when they came. Every id a push brings is compared,
  not its IMDb id alone: a push naming a film by its IMDb id alone, then its placement by IMDb
  and TMDB, re-identifies it on the second. A film re-identified as a title another row already
  is joins that row as a version. A version of a row of several that its source now places as
  another title -- a film as another film, an episode under another show -- leaves the row for
  that title, as an episode's version placed on other numbers does, when none of the ids it is
  placed by is one the row's title is known by (the Guids Plex's agent lists for the film or the
  episode's show, and the ids the row was identified by): a title several TMDB entries name stays.
  Pushed by its digest alone, such a version is asked for whole. A person's Fix Match keeps the row
  as they matched it. A
  season takes the identity its episodes bring -- its guid and ids, summary and poster, the
  show's poster -- whatever its first episode lacked, unless a
  person locked the field; seasons left without one are given theirs when the server starts.
- **Retried.** A row on the blank tile -- a film with no poster, an episode whose show has
  none -- or an episode named as a film is identified again when the server starts and every ten minutes after, up to 50
  films or shows a pass, as its source pushed it -- when it came with a placement. A row without
  one is left as it is. One still unnamed waits an hour, then twice as long each time,
  to about five days. A Plex answer that found nothing is asked again after a day. No other pass at start touches a
  row by its name: none renumbers, unfolds, moves or re-identifies one.
- **A person's match wins.** A Fix Match is recorded on the row: no push and no retry
  identifies it, or the episodes of a show a person matched, again. Unmatch hands it back to
  its source's ids. The source reads what was matched from
  [`GET .../matches`](#get-rexfeedsourcematches----what-people-matched).
- **Versions.** A release of a title already here -- a film with the same agent guid in the
  same section and with the same explicit edition label, an episode on the same season and index,
  whatever guid identification gave it -- is no new row: it joins that row as another Media,
  as a real PMS offers several files of
  one movie as versions. Other
  files of the same release stay rows of their own: a collection that numbers several shows'
  episodes alike, a batch's specials on one number -- unless their source numbers them as `part`s of
  the episode, which are one Media of several Parts. Episodes kept apart that way, by the row that
  survives holding another file of their release, still fold into one another when their agent guid
  is the same: two releases' files of one episode stay one row beside it. The row someone watched survives, else one
  not in the trash, else the oldest. For equally complete versions of an episode, rex
  lists the longest first. This also sets the duration clients use for progress reports.
  Ties, partial episodes and movie versions keep their relative order within each class.
  A row in the trash folds into the one that is there and
  brings no Media, its files being gone; when it is the one someone watched, it takes the
  other release's files and leaves the trash, as a real PMS's item takes a new file of its
  episode. An unmatched film (`local://`) and a row awaiting a probe never fold. Each id stays
  addressable: the listing names every id on the row's key, a push updates its own Part, a
  part read streams from its own source and path. A row of several releases is not re-identified by one of them.
  The row that survives takes the others' places in playlists and collections, each playlist entry
  on its position and `playlistItemID`; a list holding both keeps the survivor's entry. So does the show an emptied
  show's last episode moved to. A collection Plex's agent made is left to the agent, and a
  merge a person makes in Plex still drops the absorbed row's entry, as a real PMS does.
  It takes each account's watch state too: the later viewing's resume point (counted from the first Part's start), the
  highest play count, the later rating, and the history.
- **Only video, or a track.** An item whose file is not a video (by extension) or is a sample is rejected,
  as Plex's scanners skip them. The videos are the extensions a real PMS makes a playable Part of
  (findings, "Which files are videos"): `3g2 3gp asf avc avi avs bivx divx dv dvr-ms evo fli flv
  m2t m2ts m2v m4v mkv mov mp4 mpeg mpg mts nsv nuv ogm ogv pva qt rm rmvb svq3 tp ts ty vdr vob vp3
  webm wmv wtv xvid`, and `mk3d`; never a playlist, a DVD's `.ifo`/`.bup` or an `.iso`. An `.m3u8` file is a video when its `media_info` is an HLS
  probe (`format_name` `hls`), or when it is sent by its [probe's digest](#probe-digests) alone: a source that serves a playlist (a YouTube relay) names it
  so. Such a Part is never direct played; a client's read of it is sent to a conversion.
  One whose probe has no duration is a live channel (a Stremio addon's TV): its conversion's
  playlist grows as the broadcast goes on, with no end, and the row keeps no resume point
  and is never marked watched. A later push of an `.m3u8` id whose probe has its streams at
  other indexes or of other codecs (the channel from another mirror), or of another picture size, replaces the
  row's streams. So does a push of any id with another `path` whose probe differs in these or in its container
  (a video now played from a 360p MP4).
  With a [`channel`](#live-tv) it is also a channel of Live TV's guide.
  A recording's master playlist of several variants is described and converted by its best
  (the most pixels, then the highest `variant_bitrate`). A live channel's conversion maps its
  streams by kind, FFmpeg's first video and audio, as the probe of a channel can be a day old:
  so a live channel's playlist names **one** variant. A master handed over whole plays its first
  (ARD's 360p), or nothing where that one has no picture size (HR's, 2026-12-06).
  An audio file is taken only as a `kind: "track"` ([Tracks](#tracks)), and a track must be one; a
  picture only as a `kind: "photo"` ([Photos](#photos)).
- **One file, one id.** A new `id` whose `file` another id of the same source already has, in
  rex or earlier in the same push, is rejected as `<file> is already <id>'s file`. To change
  an item's id, push it with a file of its own, or remove the old id first.
- **Extras are the source's to name.** A file pushed with `kind: extra` is a clip of the title
  its release's other files are (the film, or the episodes' show; unmatched or not) with its
  `extra_type`, in that title's `Extras` and `extras/all` and in no listing, axis or count. One
  whose release has no title here yet waits for a later push. A file pushed without it is no
  clip, whatever folder it sits in or its name says.

## Tracks

Music is pushed as tracks: `"kind": "track"`, an audio file (`flac`, `mp3`, `m4a`, `m4b`, `aac`, `ogg`,
`oga`, `opus`, `wav`, `alac`, `aif`, `aiff`, `wma`, `ape`, `wv`, `dsf`, `dsd`, `mka`, `ac3`, `dts`,
`mp2`, `mpa`, `mpc`, `mp+`, `mpp`, `rm`, `rma`, `shn`: every extension plexav's PMS 1.43.4 made a
track of, one small file each, 2026-11-04; it made none of a `.tak`) and its ffprobe JSON in
`media_info`, as for a video. rex places it in a music library (one of type `artist`) as a real
PMS shows one: artist, album, track (Plex's types 8, 9 and 10), measured on plexav, a PMS 1.43.4
with a four-album library, through Plex Web, Plex for Android and Plexamp
(`tests/fixtures/music/`).

```json
{"id": "music/Radiohead/In Rainbows (2007)/01 - 15 Step.flac",
 "path": "music/Radiohead/In Rainbows (2007)/01 - 15 Step.flac",
 "kind": "track", "ids": {"mbid": "3b408cb5-7d51-4188-b07c-fabcf308cda3"}, "disc": 1, "track": 1,
 "media_info": {"format": {"format_name": "flac", "duration": "45.000000", "size": "565825", "bit_rate": "100591"},
                "streams": [{"index": 0, "codec_type": "audio", "codec_name": "flac", "channels": 2,
                             "channel_layout": "stereo", "sample_rate": "44100", "bits_per_raw_sample": "16"}]}}
```

| Field | Meaning |
|---|---|
| `ids.mbid` | MusicBrainz's **release** id of the track's album. rex asks Plex's agent for the album it names (`GET /library/metadata/matches?guid=mbid://<id>&type=9`, as a real PMS asks), and the album's tracks, its artist and everything shown come from the agent |
| `ids.plex` | Or Plex's album guid itself, `plex://album/<id>` |
| `ids.artist_mbid` | MusicBrainz's **artist** id. Asked only when nothing names the album (no `ids.mbid` or `ids.plex`, or Plex's agent names nothing for them): rex asks the agent for the artist it names (`GET /library/metadata/matches?guid=mbid://<id>&type=8`) and puts the album, titled as `display.album`, under that artist, beside the artist's named albums. Without it, such an album goes under an artist of `display.artist`'s name |
| `disc`, `track` | The track's disc (default 1) and number on that album: the album's track at those numbers at Plex's agent is the track |
| `release` | Which copy of the album the track is, as for any item: default the folder above its path. Each release is an album of its own (below), so a release whose files sit in disc folders (`CD1/`, `CD2/`) sends one `release` for all of them |
| `display` | For a track nothing names: its `title`, `summary` and `date`, its `artist` (`title`, `summary`, `poster`, `art`) and its `album` (`title`, `summary`, `poster`, `date`), as an episode's `show` and `season` ([Display](#display)). An artist or album shown by its `display` takes a later push's `poster` (and the artist's `art`) too, not only the one it was made with; an artist Plex's agent named takes them only when its source registered `artwork: "source"`. A person's upload or pick is never replaced |
| `lyrics` | The lyrics files beside it at the source: `[{"path": "music/.../01 - Song.lrc", "size": 147}]`, an `.lrc` (timed) or `.txt` each, read as a Part's bytes are and only when its path or `size` is new. Each is the track's lyrics stream as a real PMS makes one of a sidecar file (`LRC`, served as its `Lyrics` document or the file itself). Absent or `null` keeps them, `[]` removes them; another extension is left out |
| `loudness` | What a loudness analysis of the file found, in PMS's names: `gain`, `albumGain`, `peak`, `albumPeak`, `albumRange`, `loudness`, `lra` (numbers), `startRamp` and `endRamp` (PMS's `"<dB> <seconds>;..."` strings) and `levels`, the loudness every 100 ms in dB. Shown on the track's audio stream, its ramps on a play queue asked with `includeLoudnessRamps=1`, its levels at `/library/streams/{id}/levels`; without it, that answers 404 as an unanalysed PMS does. rex never reads a file to work it out |
| `library` | A music library's key; default the music library whose folder holds the file, else one whose folder ends in the item's first directory, else the first music library |

- **rex reads no tag and no name.** The album is the one its ids name and the track the one on its
  numbers; titles, artwork, genres, moods, styles, similar artists, reviews and listener counts are
  Plex's agent's. A track whose ids name nothing Plex knows, or that has none, is shown by its
  `display`, grouped under an artist and an album of those names; with no `display` it is titled
  as its file under `[Unknown Artist]` and `[Unknown Album]`. One with no `track` number is
  numbered after the album's last.
- **Each release is an album.** Tracks of the same source and `release` are one album; another
  release of that album -- another folder, another format, or the same files pushed by another
  source -- is an album row of its own with the same guid and its own tracks, as a real PMS lists
  them (plexav, 2026-11-01: In Rainbows as FLAC and as AAC in two folders, one artist and two album
  rows of `plex://album/5d07c2b1403c6402908fddb6`, ten tracks each;
  `tests/fixtures/music/album-releases.json`). Unlike films and episodes, releases are not folded
  into one row of several Media. An album made before rex kept them apart, holding two releases,
  stays the release its first track came with, on its key, and the next push moves the other's
  tracks, on their keys and with their plays, to an album of their own.
  Not yet as PMS: its plays are kept per guid, so both its In Rainbows showed the same play and
  skip counts; rex counts each row's own.
- **A music library is needed.** rex makes none on a push, as it makes no film or show library:
  add one in Plex (Add Library, Music) on any folder, or declare one for the source's directory
  (`directories: [{"name": "music", "music": "Music"}]`, [above](#libraries-a-source-declares)). A
  track no music library takes is rejected, `no music library holds <file>`.
- **Its bitrate is PMS's.** A stream's own `bit_rate` when ffprobe names one; for a FLAC, its audio
  frames over its length, which needs the first packet's position: probe with `-show_packets
  -read_intervals %+#1` beside `-show_format -show_streams` (without it the file's bitrate is shown,
  a kbit/s or two above PMS's); an Opus file's Media none.
- **Held, moved and removed as any item.** Without `media_info` it is held; a push placing it on
  another album or number moves it there on its key; a removal trashes it; an album or artist left
  with nothing goes with its last track.
- **Played direct, converted when asked.** Every codec plays as its file, as PMS answered its
  clients for FLAC, MP3, Opus, Vorbis, ALAC and PCM; a client that turns direct play off (a music
  quality below original) gets a conversion through rex's FFmpeg, as PMS converts: AAC in MP4 over
  DASH (Plex Web), MP3 over HLS (Plex for Android, in Matroska segments), at 95% of the asked
  bitrate, one-second segments. Without an FFmpeg that request is refused.
- **Audiobooks are albums.** Plex has no audiobook library: audiobook players (Chronicle, Plexamp)
  read a music library whose albums are books, a chaptered `.m4b` a track of its own or a book in
  one file per chapter. Send an `.m4b`'s chapters as a video's, in `media_info.chapters` (ffprobe's
  `-show_chapters`): they are its `Chapter`s, plexav's titles, indexes and millisecond offsets,
  where a client asks with `includeChapters=1` (`tests/fixtures/music/chronicle.jsonl`). A track
  keeps a resume point only in a library whose "Store track progress" (`enableTrackOffsets`, an
  advanced setting of the library, off by default) is on, as PMS keeps one; an album's scrobble
  marks each of its tracks played.
- **What rex does not do.** No sonic analysis (no Stations, radio, mixes or sonically similar
  tracks), and no analysis of its own of any file: loudness and lyrics are what the source pushes.

## Photos

Pictures are pushed as photos: `"kind": "photo"`, an image file (`jpg`, `jpeg`, `png`, `gif`, `webp`).
rex places it in a photo library (one of type `photo`) as a real PMS shows a folder of pictures:
each folder an album, each picture a photo, measured on plexscratch (PMS 1.43.4) through Plex Web's
own Add Library and its walk of the library, viewer and slideshow (`tests/fixtures/photos/`).

```json
{"id": "comics/Witch Hat Atelier (Digital)/Witch Hat Atelier v01 (2019).cbz/003.jpg",
 "path": "comics/Witch Hat Atelier (Digital)/Witch Hat Atelier v01 (2019).cbz/003.jpg",
 "kind": "photo", "size": 412345,
 "media_info": {"format": {"format_name": "image2"}, "streams": [{"index": 0, "codec_type": "video", "codec_name": "mjpeg", "width": 1200, "height": 1660}]}}
```

| Field | Meaning |
|---|---|
| `path` | Where the bytes are, as for any item. Its folders below its first directory are its albums, outermost first, each titled exactly as the folder is named, extension and all: a real PMS shows a folder `Witch Test v01 (2019) (Digital).cbz` as an album of that title. A picture directly in the first directory is at the library's top |
| `media_info` | Optional: ffprobe's JSON of the picture. Its stream's `width` and `height` are the photo's size (`aspectRatio` PMS's bucket of them); without it the photo has no size. A photo is never held for a probe |
| `display` | Optional: its `title` (default the file name without its extension, as PMS titles a picture) and `date` (`YYYY-MM-DD`, the date taken; default the day it arrived) |
| `library` | A photo library's key; default the photo library whose folder holds the file, else one whose folder ends in the item's first directory, else the first photo library |

- **rex reads no picture.** No EXIF, no size of its own: titles, albums and dates are the source's,
  as above. An album's cover, background and composite are its first picture (rex draws no mosaic).
- **Titles are in natural order.** An album lists its albums and pictures by title, digits by their
  value (`page 2` before `page 10`), as PMS listed `page 1`, `page 2`, `page 10`; a slideshow of an
  album or of the library plays every picture below it in that order.
- **Pictures are served as they are.** A client's `/photo/:/transcode` of a photo and its thumb
  answer the picture itself, streamed from the source as its Part is: a PMS answers it resized,
  which rex does for artwork (with an FFmpeg) but not for a photo, never held whole.
- **A photo library is needed.** rex makes none on a push: add one in Plex (Add Library, Photos) or
  declare one (`directories: [{"name": "comics", "photos": "Comics"}]`). A picture no photo library
  takes is rejected, `no photo library holds <file>`.
- **Moved and removed as any item.** A push with other folders moves the picture to those albums on
  its key; an album left with nothing goes.
- **Which clients show it.** Plex Web browses, views and plays a slideshow. Plex for Android
  2026.21.0 lists no photo library at all, on a real PMS either: it sends people to the separate
  Plex Photos app (plexscratch, 2026-11-04).

## Display

A source that pushes things no metadata agent knows -- a YouTube channel, home video -- names
them itself with `display`:

```json
"display": {
  "title": "Clean Up Song for Kids", "summary": "...", "date": "2019-03-01",
  "thumb": "https://i.ytimg.com/vi/1mjMdudwtRc/maxresdefault.jpg",
  "art": "https://...",
  "show": {"title": "Ms Rachel", "summary": "...", "poster": "https://...", "art": "https://..."},
  "season": {"summary": "...", "poster": "https://..."}
}
```

| Field | On | Meaning |
|---|---|---|
| `title`, `summary` | the title | Shown as sent |
| `date` | the title | `YYYY-MM-DD`: `originallyAvailableAt`, and `year` from it. Or `YYYY` alone, for a title known only by its year (an old film): its `year`, no release day |
| `thumb` | the title | A film's poster, an episode's still |
| `art` | a film | Its background |
| `show.title`, `show.summary`, `show.poster`, `show.art` | an episode's show | Its title, summary, poster and background |
| `season.summary`, `season.poster` | an episode's season | Its summary and poster (the show's poster when absent) |
| `artist.title`, `artist.summary`, `artist.poster`, `artist.art` | a track's artist ([Tracks](#tracks)) | Its name, summary, poster and background |
| `album.title`, `album.summary`, `album.poster`, `album.date` | a track's album | Its title, review, cover and release date |

Artwork is an `http`/`https` URL rex fetches as it fetches Plex's agent artwork: from public
hosts only, never this machine's own networks. The one exception is a picture under the
source's own registered `url`: rex fetches that from the source, with the source's login, as it
fetches its bytes, so an addon can serve its own pictures (a home video's frame) from the same
machine. rex keeps it as `source://<name>/<path>`, and a client naming the same URL through
`/photo/:/transcode` is still refused. Every field is optional and an empty one says
nothing; a field of the wrong type, artwork that is no http(s) URL or a date of another shape
rejects the item, naming the field.

- **Only what nothing identifies.** `display` is shown on a row its `kind` and ids, or a
  TMDB id set by hand, did not name: one Plex's agent describes shows what Plex says. rex
  still identifies nothing; the source says what the title is called, as it says what it is.
- **A person's edit wins.** A later push writes each field again unless a person locked it
  (Plex's edit dialog locks each field it saves); an uploaded poster stays theirs.
- **Later pushes update.** A changed `display` changes the row, its show and its season on
  the same keys; new artwork gets new paths, so clients drop what they cached. An episode's
  show is titled when it is made (the show's title on a later push changes nothing).
- **Placement is separate.** `display` names nothing and numbers nothing: an episode is placed
  by `kind`, `season` and `episode`, and unplaced ones are numbered in file order as before.
- **A show the source names itself.** An episode pushed with `kind: "episode"`, its `season` and
  `episode` and no ids is on the show titled with its `name`, one show for every file of that name
  (rex-youtube sends a channel so; zurg sends One Pace, a fan re-edit of One Piece, so since
  2026-11-09, `release` `onepace`). A file shown under another show -- one its ids named, as zurg
  placed One Pace's files under One Piece before, or one of another name and `release` -- moves to
  it on its ratingKey, with its watch state and every field a person locked, as any placement moves
  a row; the show it leaves keeps its title and identification, and goes with its season once it
  holds nothing, as a real PMS's goes once its last episode is deleted. A person's Fix Match keeps the row where they matched it.

## Collections from separate sources

A source registered with `"curation": true` can send its complete set of collections through
`PUT /rex/feed/{source}/collections`. Each entry has a `title` and an `items` array of
`{"kind":"movie"|"show","ids":{"imdb":...,"tmdb":...,"tvdb":...}}` entries, in order.
Rex matches those IDs to titles already present and applies changes to membership by source.
An empty list clears that source's membership. Existing manual membership stays.

- **Titles that arrive later join.** rex keeps each curating source's last lists: a film or show
  another source pushes afterwards joins the collections they name it in with that push, not at
  the curating source's next sync.
- **A collection a curation made goes when it empties**, because its sources stopped naming
  anything in it or were removed, as a list manager deletes the collections it emptied. One a
  person made, or edited since (its title, summary, sort or other fields), stays.
- **A deleted collection stays deleted.** A person deleting a curated collection in Plex stops
  each source curating it from making it again while the source still sends that name. Making
  a collection of that name again (Plex's Add to Collection, or tagging a title with it) restores
  it: the sources fill it at their next sync. A source that stops sending the name and sends it
  again later makes it again too.
- **No curation, no membership.** A source that registers again without `curation` (an addon
  updated without `collections()`) loses the membership it curated then, as a deleted source does.

Sources can attach a video with `kind: "extra"` to an existing title from another source by supplying
`extra_for` with the same `kind` and `ids` fields. The extra keeps its own source and byte path, and
joins the title's library whatever its own path is, a rex with show libraries alone included.
While no title has those ids the extra is **held** (counted in `held`, listed by
`GET /rex/feed/{source}/held`) and attached as soon as the title arrives, without the source
pushing it again; a later push that still finds no title keeps it held.

## Subtitles

A source can register `subtitles: {url, search, translate}`. The URL must be on the source's own
origin. Search providers supplement the candidates in the Plex subtitle picker. Translation
providers can translate an existing external SRT track for the selected version of a title into
another language (never into the track's own). Every request below carries the source's
registered credentials (`user`/`password` or `bearer`), as its Part reads do. rex-addons answers
them; any source may.

| Request | Answer |
|---|---|
| `GET {url}/search?type=movie\|episode&imdb=&tmdb=&season=&episode=&lang=&filename=&hash=&size=` | `200 {"candidates": [{"id", "lang", "release", "provider", "format", "hi"}]}`, at most 200 read, within 15 s. `filename` is the Part's file name cut to 255 bytes; `lang` a code such as `en` or `pt-BR` |
| `GET {url}/file/{id}?lang=&season=&episode=` | `200` with the subtitle's text and its format in `X-Subtitle-Format` (`srt`, `ass`, `ssa`, `vtt`, `sub`), within 150 s, at most 16 MiB. WebVTT and MicroDVD (`sub`) are kept as SubRip, the format a real PMS's provider answers |
| `POST {url}/translate` `{"from", "to", "lines": [{"id", "text"}]}` | `200` with the finished job, or `202 {"job"}` (32 hex digits). `from` and `to` are codes such as `en` |
| `GET {url}/translate/{job}` | `{"state": "queued"\|"running"\|"done", "lines": [{"id", "text"}]}`, asked every 2 s for up to an hour; the same lines asked again answer the job the service kept, so applying the translation again picks up a longer one |

A search that Plex's provider refuses (its 400) stays a refusal when no source found anything
either, so it is not asked again; a source's candidates are offered beside it as usual.

A subtitle file beside the video at the source, such as a subtitle tool's `Movie (2010).en.srt`
next to `Movie (2010).mkv`, is pushed with the item it belongs to:

```json
"subtitles": [
  {"path": "movies/Sintel (2010)/Sintel (2010).en.srt", "language": "en", "size": 50},
  {"path": "movies/Sintel (2010)/Sintel (2010).de.forced.srt", "language": "ger", "forced": true, "size": 1834},
  {"path": "movies/Sintel (2010)/Subs/sintel.idx", "size": 1245, "sub": "movies/Sintel (2010)/Subs/sintel.sub", "sub_size": 28672}
]
```

| Field | Required | Meaning |
|---|---|---|
| `path` | yes | Where its text is: `<source url>/<path>`, read as a Part's bytes are (the source's credentials, its redirects). Its extension, lower-cased, is its format: `srt`, `ass`, `ssa`, `smi`, `txt` or `psb`, what an upload takes, or `idx`, a VobSub's index (with `sub`) |
| `sub` | with an `.idx` | A VobSub's `.sub`, the bitmaps its `.idx` indexes: where they are under the source's url, read as `path` is. An `.idx` without one is left out |
| `sub_size` | recommended with `sub` | The `.sub`'s bytes |
| `language` | no | ISO 639-1 (`en`) or 639-2 (`eng`, `ger` or `deu`), as the source read it. rex reads nothing off the file's name: without one the subtitle has no language, as an upload has none. A VobSub is the language its `.idx` names (`id: de`), the last when it names several, and this only when it names none |
| `forced`, `hearing_impaired` | no | `true` flags it as the same flags on an embedded track do (`English Forced`, `English SDH`); a forced one is passed over when tracks are picked by language |
| `size` | recommended | Bytes. The text is read when the path is new to the Part or its `size` changed, never otherwise; without a `size`, once |

Each becomes an external subtitle of the item's own Part (its own version's, on a row holding
several), in the shape a real PMS gives a subtitle file beside the video: `English`, `English
(SRT External)`, a `/library/streams/{id}` key serving its text as UTF-8 (measured on a real
1.43 library, `tests/fixtures/decisions/rows.json`). Clients list, pick, download and burn it in
as they do an upload, and it is selected only where the account's track settings would select
an embedded track. The key with its format's extension (`.srt`, `.ass`) is the same; with any
other it is the 404 a real PMS answers.

A VobSub pair is one subtitle whatever its `.idx` holds, as a real 1.42.2 lists one once it has
analysed the file (`tests/fixtures/subtitles/vobsub_s1422.json`): codec and format `idx`,
`Deutsch (VOBSUB External)`. Its `.idx` is read at the push, as a text is (4 MiB at most); its
`.sub` (64 MiB at most) only when a client asks for it. The key and its `.idx` serve the `.idx`,
its `.sub` the bitmaps as the source has them (with `encoding=`, every byte over 0x7f dropped, as
a real PMS answers Plezy's `.sub?encoding=utf-8`). A conversion burns its first track into the
picture, or muxes it as `dvd_subtitle` into the Matroska segments of a client whose target lists
`vobsub` (Plex for Android, Plex for iOS), as the reference does.

- **Absent keeps, `[]` removes.** A push without `subtitles`, or with `null`, leaves the row's
  as they are, as an absent `chapters` does; `[]` removes this item's. A source with none sends
  `[]` (a Go nil slice marshals to `null`, and `omitempty` drops the field). Only what a source
  gave is removed: an upload or a subtitle found by Search Subtitles stays.
- **One path, one subtitle.** It keeps its stream id across pushes, a new probe and restarts;
  its language and flags follow each push.
- **Read off the lock.** The texts are read once the push is applied, without holding a Plex
  request, at most 4 MiB each.
- **Nothing costs the item.** An entry with another extension, an `.idx` without its `.sub`, a
  field of the wrong type, a path with an empty, `.` or `..` segment, or text over 4 MiB is left
  out and logged once with
  why (`FEED myapp <id>: subtitle <path>: <why>; left out`); the item is taken. A text the source
  does not serve yet (`subtitle <path> not read: the source answered 404`) arrives with a later
  push, and one that fails to read again keeps the text it had.
- **The source's, not a person's.** A client deleting one gets the 403 an embedded track's
  delete gets, since the next push would bring it back. That answer is reasoned, not measured.

## Live TV

A live channel (an `.m3u8` whose probe has no duration, above) pushed with a `channel` is also a
channel of rex's Live TV: the Plex apps show a **Live TV & DVR** source with a guide, What's On
and search, as they do for a PMS with a tuner and an XMLTV guide, and watching a channel there
plays the item's own live conversion. Any source can send it; rex reads no guide format itself,
so a source that has XMLTV, an M3U's EPG or an addon's schedule turns it into this:

```json
"channel": {
  "number": "2.1", "title": "Rex News", "call_sign": "Rex News",
  "guide": [
    {"start": "2026-10-31T13:30:00Z", "end": "2026-10-31T14:00:00Z", "title": "Episode 3",
     "summary": "Episode 3.", "type": "episode", "show": "Firefly", "season": 1, "episode": 3,
     "categories": ["Series", "Drama"], "previously_shown": true},
    {"start": 1793455200, "end": 1793457000, "title": "Rex Evening News",
     "summary": "The day's headlines.", "categories": ["News"]}
  ]
}
```

| Field | Required | Meaning |
|---|---|---|
| `number` | yes | The channel's number in the guide and its key (`2.1`, `704`): letters, digits, `.`, `-` and `_`. The lineup is ordered by it, part by part (`2.1` before `10.1`). Two items naming one number: the one pushed first keeps it |
| `title` | no | Its name (`2.1 Rex News` in the guide). Default: the item's `display` title, else its row's title |
| `call_sign` | no | Its call sign. Default: `title` |
| `guide` | no | Its programmes, below. Absent or `[]`: the channel is listed with nothing in the guide |

Each programme:

| Field | Required | Meaning |
|---|---|---|
| `start`, `end` | yes | Epoch seconds, or ISO 8601 with `Z` or an offset (`2026-10-31T14:30:00+01:00`); without either, UTC. `end` after `start` |
| `title` | yes | A film's or a programme's title; an episode's own title |
| `summary` | no | Its description |
| `type` | no | `episode`, with `show`, `season` and `episode` (numbers from 0): an episode of that show, which the guide groups under it. Anything else, or absent, is a programme of its own, as a real PMS files an XMLTV programme with no episode number (the news, a match, a film) |
| `show`, `season`, `episode` | with `type: episode` | The show's title and the episode's numbers |
| `categories` | no | Its categories (XMLTV's `<category>`): a film's genres, an episode's show's. An episode in `sports` or `news` is on What's On's Sports and News shelves |
| `thumb` | no | An `http(s)` URL of its picture |
| `previously_shown` | no | `true` for a repeat (XMLTV's `<previously-shown />`): every other airing of an episode is a premiere, as a real PMS shows them, `<new />` or not; a film never is |

- **The guide is what the source pushed.** rex keeps every programme of the last push and lists
  an airing until three hours after it ends, as a real PMS stops listing its guide's past airings
  then; so a source sends from some hours back and as far ahead as it knows (a week, as XMLTV
  guides do), and pushes again as its schedule moves. A push of the item with a `channel` replaces the channel
  and its guide whole; one without `channel` keeps them; `"channel": null` ends the channel.
- **What clients see** was measured on a PMS with an HDHomeRun and an XMLTV guide (findings,
  "Live TV"): the guide per channel and day, What's On (on now, tonight's new episodes, later,
  films and sports later), a film's and a show's page with every airing, and Live TV in search.
  A programme's guid is built from these fields as a real PMS builds an XMLTV programme's
  (`tv.plex.xmltv://movie/<title>`, `tv.plex.xmltv://episode/<show>/<season>/<episode>`).
- **Watching** a channel from the guide tunes it as a real PMS does and plays the item's own
  live conversion: nothing new runs at the source. Like any live channel it keeps no resume
  point and is never marked watched.
- **Favourites** (the guide's heart and its Favorites tab) are kept per Plex account on plex.tv,
  naming the channel by its `number`: a channel keeps them while its source keeps its number.
- **No recording.** rex records nothing, so the source carries no Record (as a PMS whose owner
  has no Plex Pass answers it), and Plex apps offer none.
- **The channel stays a row** of its library, playable there as before.
- A `channel` on anything but a live channel, a `number` with other characters, or a programme
  with a bad time, no `title`, or `type: episode` without its numbers is rejected with the item,
  its reason naming the field (`channel.guide[3]: end must be after start`).

### Channels from the library

A channel can also play the library instead of a stream of its own: each programme of its guide
names the rows it plays, and rex makes the channel's live stream from them, one after another,
from the point the clock is at. The source decides what airs when, as it would for any guide;
rex only plays it. The item is a channel like the one above, with a `.m3u8` `path` and no
`media_info`: there is nothing at the source to read or probe.

```json
{"id": "channels/5", "path": "channels/5.m3u8", "display": {"title": "Cartoons"},
 "channel": {"number": "5", "title": "Cartoons", "guide": [
   {"start": 1797368400, "end": 1797370200, "title": "Sintel", "type": "movie", "item": "100231"},
   {"start": 1797370200, "end": 1797372000, "title": "The Train Job", "type": "episode", "show": "Firefly",
    "season": 1, "episode": 2,
    "play": [{"item": "100412"}, {"item": "100907"}, {"item": "100911", "duration": 30}]}
 ]}}
```

| Field | Meaning |
|---|---|
| `item` | The ratingKey of the film, episode or extra the programme plays, from its start |
| `play` | Instead of `item`: up to 200 rows played one after another in the programme's slot, each `{"item", "offset"?, "duration"?}` (seconds: where in the row to start, how much of it to play). The programme first, then anything that fills its slot: trailers, adverts, bumpers |

- **Every programme names what it plays**, or none does: a guide mixing the two is rejected.
- **What plays is what the clock says.** A tune starts the programme on air at the moment it is
  on, and the stream goes on to the next at its time, as broadcast television does. A row that
  ends before its slot does is followed by black and silence until the next programme; one that
  runs past its slot is cut at its end. Each change is on a 2-second boundary, so up to 2 seconds
  of a programme's start or end can be lost to it: a source that puts filler between programmes
  loses filler, not programme.
- **One picture and one sound for every programme.** Whatever each file is, rex converts it to
  1280x720 H.264 at 29.97 frames a second with stereo AAC, letterboxed or pillarboxed to keep its
  shape, so a player never sees the stream change. That needs an FFmpeg (`REX_TRANSCODER`, or one
  rex finds): without one such a channel is not offered in Live TV at all. Hardware encoding is
  used where the transcoder has it; files are decoded on the CPU.
- **A row rex cannot play is black and silence** for its time: one deleted, not a film, episode
  or extra, with no video, at a source not registered, whose file its source no longer serves, or
  in a library or past a filter of a share that the account watching may not see. The guide still
  names it, and the channel goes on to the next programme.
- **The guide shows each programme as the source wrote it**: its `title`, `type` and the rest
  above, not the row's. A shared user who may watch Live TV sees every channel's guide, as on a
  real PMS, but only the programmes their share includes play.
- A tune plays what the guide held when it was tuned, up to 48 hours ahead: push the guide again
  as the schedule moves (`ratingKey`s are read when a session starts, so a row deleted later is
  black from the next tune).
- ratingKeys come from rex: `GET /rex/feed/{source}/items` for a source's own items, or
  [`GET /rex/feed/{source}/library`](#get-rexfeedsourcelibrary----what-the-library-holds) for the
  whole library.

## What rex sends back: a delete

A person deleting a row in a client deletes its files at the source, as a real PMS deletes
the files on its disk (measured on plexscratch 1.43.4, `tests/fixtures/media_delete_s43.json`).
For every Part of the row and the rows beneath it, rex sends the source a WebDAV
`DELETE {url}/{path}` with the source's credentials -- what a media server reading the source
through an rclone WebDAV mount sends -- and removes the rows only when every file is gone (a 2xx, or the
source's 404). The source must then stop pushing the file, or its next snapshot brings it
back (zurg keeps it deleted across restarts). A source that refuses (zurg answers 403 for a
file an *arr placed under `__magic__`) or cannot be reached leaves the rows
as they were and the client gets the reference's 400; with `allowMediaDeletion` off the
delete is the reference's 403 and the source is not asked. Without this a deleted row came
back with the source's next snapshot.

A library refresh (`/library/sections/{id}/refresh`) succeeds and changes nothing: rex has no folder to scan.

## Optional playback annotations

After a movie or episode has been added, the owner can [attach timed observations](timed-segments.md) to one Part and audio track. The feed format stays the same.
